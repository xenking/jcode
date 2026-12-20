//! A granted budget extension must start the worker's next turn by itself.

use super::*;
use crate::server::comm_session::worker_budget_control::Delivery;
use jcode_session_types::budget::{BudgetAction, BudgetDecision, BudgetDelta};
use jcode_session_types::{SpawnGrant, SpawnLimits};

const COORDINATOR: &str = "coordinator-session";

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "serializes process-wide JCODE_HOME state"
)]
async fn exhausted_worker_notifies_spawner_without_asking() -> Result<()> {
    use jcode_base::worker_budget::{admit_tool, extend_worker_budget, register_spawn};
    let _guard = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _env = configure_test_env(&temp);
    let provider = provider_answering("noted first limit");
    provider.queue_response(vec![
        StreamEvent::TextDelta("noted second limit".into()),
        StreamEvent::MessageEnd { stop_reason: None },
    ]);
    let agent = test_agent(provider).await;
    let (parent, queue) = {
        let guard = agent.lock().await;
        (guard.session_id().to_string(), guard.soft_interrupt_queue())
    };
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(parent.clone(), agent.clone())]),
    ));
    let queues: SessionInterruptQueues = Arc::new(RwLock::new(HashMap::new()));
    crate::server::register_session_interrupt_queue(&queues, &parent, queue).await;
    let worker = "session_bear_budget_test";
    register_spawn(
        worker,
        Some(&SpawnGrant {
            limits: SpawnLimits {
                tool_calls: Some(1),
                ..Default::default()
            },
            ..Default::default()
        }),
    )?;
    let (tx, _rx) = mpsc::unbounded_channel();
    let coordinator = attached_swarm_member(&parent, tx.clone());
    let mut child = attached_swarm_member(worker, tx);
    child.report_back_to_session_id = Some(parent.clone());
    let members = Arc::new(RwLock::new(HashMap::from([
        (parent.clone(), coordinator),
        (worker.to_owned(), child),
    ])));
    let (swarms, history, counter, events) = empty_swarm_status_state();
    let stop = tokio_util::sync::CancellationToken::new();
    let _cancel = stop.clone().drop_guard();
    let delivery = Delivery::new(
        &sessions,
        crate::server::live_turn::LiveTurnSwarmContext::new(
            &members, &swarms, &history, &counter, &events,
        ),
        &queues,
        &Arc::new(RwLock::new(HashMap::new())),
    );
    let stopped = crate::turn_activity::global().stop(&parent)?;
    admit_tool(worker, false)?;
    assert!(delivery.deliver_limits().await?);
    assert!(
        !agent
            .lock()
            .await
            .iter_messages()
            .any(|m| m.content_preview().contains(worker))
    );
    drop(stopped);
    crate::turn_activity::global().resume(&parent)?;
    delivery.start(events.subscribe(), stop);
    for cap in 1..=2 {
        if cap == 2 {
            let mut saved = crate::session::Session::create_with_id(
                worker.to_owned(),
                Some(parent.clone()),
                None,
            );
            saved.mark_swarm_worker();
            saved.save()?;
            members.write().await.remove(worker);
            extend_worker_budget(
                worker,
                BudgetDelta {
                    tool_calls: 1,
                    ..Default::default()
                },
            )?;
            admit_tool(worker, false)?;
        }
        let expected = format!("tool_calls {cap}/{cap}");
        timeout(Duration::from_secs(4), async {
            loop {
                if agent.lock().await.iter_messages().any(|m| {
                    let text = m.content_preview();
                    text.contains(worker) && text.contains(&expected)
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("spawner never received the limit without a request_budget call");
        assert!(admit_tool(worker, false).is_err());
        assert!(admit_tool(worker, false).is_err());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            agent
                .lock()
                .await
                .iter_messages()
                .filter(|m| m.content_preview().contains(&expected))
                .count(),
            1
        );
    }
    Ok(())
}

struct Fixture {
    agent: Arc<Mutex<Agent>>,
    worker: String,
    delivery: Delivery,
    members: Arc<RwLock<HashMap<String, SwarmMember>>>,
}

async fn fixture(provider: Arc<StreamingMockProvider>) -> Fixture {
    let agent = test_agent(provider).await;
    let (worker, queue) = {
        let guard = agent.lock().await;
        (guard.session_id().to_string(), guard.soft_interrupt_queue())
    };
    // The worker spent its whole runtime allowance, as a worker at its cap has.
    jcode_base::worker_budget::register_spawn(
        &worker,
        Some(&SpawnGrant {
            limits: SpawnLimits {
                requests: Some(8),
                runtime_secs: Some(0),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .expect("register worker budget");
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(worker.clone(), agent.clone())]),
    ));
    let queues: SessionInterruptQueues = Arc::new(RwLock::new(HashMap::new()));
    crate::server::register_session_interrupt_queue(&queues, &worker, queue).await;
    let (worker_tx, _worker_rx) = mpsc::unbounded_channel();
    let mut member = attached_swarm_member(&worker, worker_tx);
    member.is_headless = true;
    member.swarm_id = Some("budget-swarm".into());
    member.report_back_to_session_id = Some(COORDINATOR.into());
    let (coordinator_tx, _coordinator_rx) = mpsc::unbounded_channel();
    let mut coordinator = attached_swarm_member(COORDINATOR, coordinator_tx);
    coordinator.swarm_id = Some("budget-swarm".into());
    coordinator.role = "coordinator".into();
    let members = Arc::new(RwLock::new(HashMap::from([
        (worker.clone(), member),
        (COORDINATOR.to_string(), coordinator),
    ])));
    let (swarms_by_id, history, counter, events) = empty_swarm_status_state();
    swarms_by_id.write().await.insert(
        "budget-swarm".into(),
        std::collections::HashSet::from([worker.clone(), COORDINATOR.to_string()]),
    );
    let delivery = Delivery::new(
        &sessions,
        crate::server::live_turn::LiveTurnSwarmContext::new(
            &members,
            &swarms_by_id,
            &history,
            &counter,
            &events,
        ),
        &queues,
        &Arc::new(RwLock::new(HashMap::new())),
    );
    Fixture {
        agent,
        worker,
        delivery,
        members,
    }
}

async fn reply_data(delivery: &Delivery, session: &str, action: BudgetAction) -> serde_json::Value {
    let (tx, mut rx) = mpsc::unbounded_channel();
    delivery.handle(1, session, action, &tx).await;
    match rx.recv().await.expect("budget reply") {
        ServerEvent::RuntimeCommandResult { data, .. } => data,
        other => panic!("unexpected budget reply: {other:?}"),
    }
}

/// The worker asks for more runtime and ends its turn, then the coordinator
/// grants. Returns the grant's reply.
async fn request_and_grant(fixture: &Fixture) -> serde_json::Value {
    let extra = BudgetDelta {
        runtime_secs: 600,
        ..Default::default()
    };
    let request = reply_data(
        &fixture.delivery,
        &fixture.worker,
        BudgetAction::Request {
            extra,
            reason: "runtime cap reached".into(),
            remaining_work: "finish the migration".into(),
        },
    )
    .await;
    let request_id = request["request"]["id"]
        .as_str()
        .expect("request id")
        .to_string();
    reply_data(
        &fixture.delivery,
        COORDINATOR,
        BudgetAction::Decide {
            worker: fixture.worker.clone(),
            request_id,
            decision: BudgetDecision::Grant { extra },
        },
    )
    .await
}

async fn assert_turn_starts(fixture: &Fixture, text: &str) {
    timeout(Duration::from_secs(5), async {
        loop {
            if fixture.agent.lock().await.iter_messages().any(|message| {
                message.role == Role::Assistant && message.content_preview().contains(text)
            }) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("a granted extension must start the worker's next turn without another message");
    let status = fixture.members.read().await[&fixture.worker].status.clone();
    assert_ne!(status, "stopped");
}

fn provider_answering(text: &str) -> Arc<StreamingMockProvider> {
    let provider = Arc::new(StreamingMockProvider::default());
    provider.queue_response(vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::MessageEnd { stop_reason: None },
    ]);
    provider
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "serializes process-wide JCODE_HOME state"
)]
async fn grant_resumes_a_worker_that_ended_its_turn_on_the_request() -> Result<()> {
    let _storage_guard = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _env = configure_test_env(&temp);
    let fixture = fixture(provider_answering("continued after the grant")).await;

    let reply = request_and_grant(&fixture).await;

    assert_eq!(reply["wake_delivered"], true);
    assert_turn_starts(&fixture, "continued after the grant").await;
    Ok(())
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "serializes process-wide JCODE_HOME state"
)]
async fn local_worker_request_stays_on_the_local_ledger() -> Result<()> {
    let _storage_guard = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _env = configure_test_env(&temp);
    let fixture = fixture(provider_answering("local worker")).await;

    let reply = reply_data(
        &fixture.delivery,
        &fixture.worker,
        BudgetAction::Request {
            extra: BudgetDelta {
                runtime_secs: 30,
                ..Default::default()
            },
            reason: "still working".into(),
            remaining_work: "finish the local task".into(),
        },
    )
    .await;

    assert_eq!(reply["status"], "pending");
    let pending = jcode_base::worker_budget::pending_requests()?;
    assert!(
        pending
            .iter()
            .any(|pending| pending.request.worker == fixture.worker),
        "the local request is stored in the worker ledger"
    );
    assert!(
        !temp
            .path()
            .join("federation")
            .join("budgets.sqlite3")
            .exists(),
        "the local path writes no federated extension store"
    );
    Ok(())
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "serializes process-wide JCODE_HOME state"
)]
async fn reopened_worker_can_request_budget_from_its_persisted_parent() -> Result<()> {
    let _storage_guard = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _env = configure_test_env(&temp);
    let fixture = fixture(provider_answering("worker ready")).await;
    let mut saved = crate::session::Session::create_with_id(
        fixture.worker.clone(),
        Some(COORDINATOR.into()),
        None,
    );
    saved.mark_swarm_worker();
    saved.save()?;
    fixture
        .members
        .write()
        .await
        .get_mut(&fixture.worker)
        .unwrap()
        .report_back_to_session_id = None;

    let (tx, mut rx) = mpsc::unbounded_channel();
    fixture
        .delivery
        .handle(
            1,
            &fixture.worker,
            BudgetAction::Request {
                extra: BudgetDelta {
                    runtime_secs: 60,
                    ..Default::default()
                },
                reason: "exhausted".into(),
                remaining_work: "finish".into(),
            },
            &tx,
        )
        .await;
    let reply = rx.recv().await.unwrap();
    let ServerEvent::RuntimeCommandResult { data, .. } = reply else {
        panic!("persisted worker request failed: {reply:?}");
    };
    assert_eq!(data["status"], "pending");
    assert_eq!(data["request"]["coordinator"], COORDINATOR);
    Ok(())
}

/// The coordinator can answer before the worker's closing turn has released the
/// agent. That turn has already passed its last safe point, so a message queued
/// into it is never read unless something starts the next turn.
#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "serializes process-wide JCODE_HOME state"
)]
async fn grant_that_lands_on_a_closing_turn_still_resumes_the_worker() -> Result<()> {
    let _storage_guard = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _env = configure_test_env(&temp);
    let fixture = fixture(provider_answering("continued after the closing turn")).await;
    let closing_turn = fixture.agent.clone().lock_owned().await;

    let reply = request_and_grant(&fixture).await;
    assert_eq!(reply["wake_delivered"], true);
    // The turn ends. Nothing reads the queue again.
    drop(closing_turn);

    assert_turn_starts(&fixture, "continued after the closing turn").await;
    Ok(())
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "serializes process-wide JCODE_HOME state"
)]
async fn driven_budget_decision_queues_for_a_busy_worker_once() -> Result<()> {
    let _storage_guard = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _env = configure_test_env(&temp);
    let fixture = fixture(provider_answering("after the decision")).await;
    let queue = fixture.agent.lock().await.soft_interrupt_queue();
    let _running = fixture.agent.clone().lock_owned().await;
    let content = "BUDGET_DECISION_TEXT for the running turn".to_string();
    let id = "budget-decision-1";

    assert!(
        fixture
            .delivery
            .wake_budget_target(&fixture.worker, content.clone(), id, false, true)
            .await,
        "driven wake must reach a busy worker's queue"
    );
    {
        let queued = queue.lock().unwrap();
        let matching: Vec<_> = queued
            .iter()
            .filter(|message| message.client_id.as_deref() == Some(id))
            .collect();
        assert_eq!(matching.len(), 1, "decision is queued before the turn ends");
        assert!(matching[0].content.contains("BUDGET_DECISION_TEXT"));
    }
    // A reconciliation retry with the same delivery id must not queue twice.
    assert!(
        fixture
            .delivery
            .wake_budget_target(&fixture.worker, content, id, false, true)
            .await
    );
    let queued = queue.lock().unwrap();
    assert_eq!(
        queued
            .iter()
            .filter(|message| message.client_id.as_deref() == Some(id))
            .count(),
        1,
        "retry and queue deliver once"
    );
    drop(queued);
    drop(_running);
    Ok(())
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "serializes process-wide JCODE_HOME state"
)]
async fn provider_budget_card_waits_for_escalation_to_the_same_coordinator() -> Result<()> {
    let _guard = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _env = configure_test_env(&temp);
    let fixture = fixture(provider_answering("waiting")).await;
    let (tx, mut cards) = mpsc::unbounded_channel();
    let owner = crate::tool::interactive::attach(COORDINATOR, tx);
    let reply = reply_data(
        &fixture.delivery,
        &fixture.worker,
        BudgetAction::Request {
            extra: BudgetDelta {
                requests: 8,
                ..Default::default()
            },
            reason: "provider limit reached".into(),
            remaining_work: "finish the check".into(),
        },
    )
    .await;
    assert_eq!(reply["status"], "pending");
    let stop = tokio_util::sync::CancellationToken::new();
    let _cancel = stop.clone().drop_guard();
    let (events, rx) = broadcast::channel(1);
    fixture.delivery.start(rx, stop);
    assert!(
        timeout(Duration::from_millis(100), cards.recv())
            .await
            .is_err(),
        "a coordinator can decide without interrupting the attached owner"
    );

    fixture
        .members
        .write()
        .await
        .get_mut(COORDINATOR)
        .unwrap()
        .status = "offline".into();
    events
        .send(crate::server::SwarmEvent {
            id: 1,
            session_id: COORDINATOR.into(),
            session_name: None,
            swarm_id: Some("budget-swarm".into()),
            event: crate::server::SwarmEventType::StatusChange {
                old_status: "running".into(),
                new_status: "offline".into(),
            },
            timestamp: Instant::now(),
            absolute_time: std::time::SystemTime::now(),
        })
        .unwrap();
    timeout(Duration::from_secs(3), cards.recv())
        .await?
        .expect("escalated card");
    assert_eq!(
        owner.pending_ask_ids(),
        [format!("ask-{}", reply["request"]["id"].as_str().unwrap())]
    );
    Ok(())
}
