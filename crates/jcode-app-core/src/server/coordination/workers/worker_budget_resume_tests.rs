//! A granted budget extension must start the worker's next turn by itself.

use super::*;
use crate::server::comm_session::worker_budget_control::Delivery;
use jcode_session_types::budget::{BudgetAction, BudgetDecision, BudgetDelta};
use jcode_session_types::{SpawnGrant, SpawnLimits};

const COORDINATOR: &str = "coordinator-session";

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
