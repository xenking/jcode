use super::*;
use crate::reminder_queue as store;
use crate::server::live_turn::{LiveTurnSwarmContext, accept_automatic_wake};
use crate::server::reminders;
use jcode_session_types::{WakeKind, WakeKinds};

#[derive(Clone, Debug, PartialEq, Eq)]
struct ObservedWake {
    kinds: WakeKinds,
    content: String,
    timestamp_ms: i64,
}

#[tokio::test(start_paused = true)]
#[allow(clippy::await_holding_lock)]
async fn overlapping_reminders_admit_one_provider_turn_and_replay_in_order() {
    let _lock = crate::storage::lock_test_env();
    let root = tempfile::tempdir().unwrap();
    let _env = configure_test_env(&root);
    let _wake_mode = ScopedEnvVar::set("JCODE_WAKE_MODE", "internal");
    let provider = Arc::new(StreamingMockProvider::default());
    for reply in ["Digest handled.", "Completion handled."] {
        provider.queue_response(vec![
            StreamEvent::TextDelta(reply.into()),
            StreamEvent::MessageEnd { stop_reason: None },
        ]);
    }
    let calls = || 2 - provider.responses.lock().unwrap().len();
    let agent = test_agent(provider.clone()).await;
    let session = agent.lock().await.session_id().to_owned();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session.clone(), agent.clone())]),
    ));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let members = Arc::new(RwLock::new(HashMap::from([(
        session.clone(),
        attached_swarm_member(&session, tx),
    )])));
    let (swarms, history, counter, events) = empty_swarm_status_state();
    let swarm = LiveTurnSwarmContext::new(&members, &swarms, &history, &counter, &events);
    store::register(
        &session,
        "todo-review".into(),
        store::Snapshot::Todo {
            summary: "review the plan".into(),
            text: crate::todo::TODO_LONG_SESSION_REVIEW_MESSAGE.into(),
        },
    );
    let review_due = reminders::deadline(&session).unwrap();
    let pending_review =
        store::load_for_test(&session)
            .unwrap()
            .prepare(&session, review_due, None, |_| false);
    assert!(
        !pending_review.needs_turn(),
        "bookkeeping alone must not wake the model"
    );
    assert!(reminders::flush_at(&session, &sessions, &swarm, review_due).await);
    assert_eq!(calls(), 0);
    let member = |number| store::AwaitMember {
        id: format!("worker-{number}"),
        name: format!("worker-{number}"),
        status: "running".into(),
        activity_ms: None,
        stalled: false,
    };
    for number in 1..=5 {
        store::register(
            &session,
            format!("await-{number}"),
            store::Snapshot::Await((1..=number).map(member).collect()),
        );
    }
    store::register(
        &session,
        "todo".into(),
        store::Snapshot::Todo {
            summary: "1 open".into(),
            text: "Compile the workspace".into(),
        },
    );
    store::register(
        &session,
        "bg-elapsed:build".into(),
        store::Snapshot::Background {
            kind: WakeKind::BackgroundElapsed,
            summary: "Build · 300s".into(),
            text: "Build is running\n\n```\nstale build output\n```".into(),
        },
    );
    let due = reminders::deadline(&session).unwrap();
    assert!(!reminders::flush_at(&session, &sessions, &swarm, due - 1).await);
    {
        let busy = agent.lock().await;
        let turn = crate::turn_cancel_registry::register_active_turn(
            &session,
            jcode_agent_runtime::InterruptSignal::new(),
        );
        assert!(!reminders::flush_at(&session, &sessions, &swarm, due).await);
        assert_eq!(calls(), 0);
        drop((busy, turn));
    }
    // Discard all call-local state; the deadline and pending items are read
    // back from the same persistent records that a new daemon will open.
    assert_eq!(reminders::deadline(&session), Some(due));
    assert!(reminders::flush_at(&session, &sessions, &swarm, due).await);
    let live = observed_wakes(&mut rx).await;
    assert_eq!(calls(), 1);
    let [digest] = live.as_slice() else {
        panic!("expected one digest row: {live:?}")
    };
    assert_eq!(
        digest.kinds.iter().collect::<Vec<_>>(),
        [
            WakeKind::AwaitPending,
            WakeKind::TodoReminder,
            WakeKind::BackgroundElapsed
        ]
    );
    for number in 1..=5 {
        assert_eq!(
            digest
                .content
                .matches(&format!("worker-{number} running"))
                .count(),
            1
        );
    }
    assert!(
        digest
            .content
            .contains(crate::todo::TODO_LONG_SESSION_REVIEW_MESSAGE)
    );
    assert!(digest.content.contains("Build · 300s"));
    assert!(digest.content.contains("task_id=\"build\""));
    assert!(!digest.content.contains("stale build output"));
    for offset in 1..=3 {
        assert!(reminders::flush_at(&session, &sessions, &swarm, due + offset * 900_000).await);
    }
    assert_eq!(
        calls(),
        1,
        "unchanged state does not start a turn even after an hour"
    );
    store::remove_subject(&session, "bg-elapsed:build");
    assert!(
        accept_automatic_wake(
            &session,
            WakeKind::BackgroundFinished,
            "Build · exit 0",
            None,
            &sessions,
            swarm,
            Some("wake-time-contract".into())
        )
        .await
        .unwrap()
    );
    let urgent = observed_wakes(&mut rx).await;
    let [completion] = urgent.as_slice() else {
        panic!("expected one completion row: {urgent:?}");
    };
    assert_eq!(completion.kinds, WakeKind::BackgroundFinished.into());
    assert_eq!(completion.content, "Build · exit 0");
    assert_eq!(calls(), 2, "completion bypasses the interval");

    let persisted = crate::session::Session::load_for_remote_startup(&session).unwrap();
    let rows = crate::session::render_messages(&persisted);
    let replayed = rows
        .into_iter()
        .filter_map(|row| {
            Some(ObservedWake {
                kinds: WakeKinds::from_display_role(&row.role)?,
                content: row.content,
                timestamp_ms: row.timestamp_ms.expect("history wake has stored time"),
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(replayed, [digest.clone(), completion.clone()]);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn overdue_reminder_waits_for_reload_grace_and_an_idle_turn() {
    let _lock = crate::storage::lock_test_env();
    let root = tempfile::tempdir().unwrap();
    let _env = configure_test_env(&root);
    let _wake_mode = ScopedEnvVar::set("JCODE_WAKE_MODE", "internal");
    let provider = Arc::new(StreamingMockProvider::default());
    provider.queue_response(vec![
        StreamEvent::TextDelta("Restored reminder handled.".into()),
        StreamEvent::MessageEnd { stop_reason: None },
    ]);
    let agent = test_agent(provider.clone()).await;
    let session = agent.lock().await.session_id().to_owned();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session.clone(), agent.clone())]),
    ));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let members = Arc::new(RwLock::new(HashMap::from([(
        session.clone(),
        attached_swarm_member(&session, tx),
    )])));
    let (swarms, history, counter, events) = empty_swarm_status_state();
    let swarm = LiveTurnSwarmContext::new(&members, &swarms, &history, &counter, &events);
    store::register(
        &session,
        "todo".into(),
        store::Snapshot::Todo {
            summary: "1 open".into(),
            text: "Check the retained work".into(),
        },
    );
    let path = crate::wake_store::directory()
        .unwrap()
        .join("reminders")
        .join(format!("{session}.json"));
    let mut persisted = crate::storage::read_json::<serde_json::Value>(&path).unwrap();
    persisted["deadline_ms"] = serde_json::json!(1);
    crate::storage::write_json_secret_cache(&path, &persisted).unwrap();

    let shutdown = tokio_util::sync::CancellationToken::new();
    let scheduler = tokio::spawn(reminders::run(
        sessions,
        swarm,
        shutdown.clone(),
        900_000,
        None,
    ));
    assert!(
        timeout(Duration::from_millis(250), rx.recv())
            .await
            .is_err(),
        "an overdue reminder must not start a turn as the daemon comes up"
    );
    {
        let busy = agent.lock().await;
        let turn = crate::turn_cancel_registry::register_active_turn(
            &session,
            jcode_agent_runtime::InterruptSignal::new(),
        );
        assert!(
            timeout(Duration::from_millis(2_500), rx.recv())
                .await
                .is_err()
        );
        assert_eq!(provider.responses.lock().unwrap().len(), 1);
        drop((busy, turn));
    }
    let wakes = observed_wakes(&mut rx).await;
    let [wake] = wakes.as_slice() else {
        panic!("expected one restored wake: {wakes:?}");
    };
    assert_eq!(wake.kinds, WakeKind::TodoReminder.into());
    assert!(wake.content.contains("Check the retained work"));
    assert!(provider.responses.lock().unwrap().is_empty());
    shutdown.cancel();
    scheduler.await.unwrap();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_background_stall_that_recovered_is_not_delivered() {
    let _lock = crate::storage::lock_test_env();
    let root = tempfile::tempdir().unwrap();
    let _env = configure_test_env(&root);
    let _wake_mode = ScopedEnvVar::set("JCODE_WAKE_MODE", "internal");
    let provider = Arc::new(StreamingMockProvider::default());
    provider.queue_response(vec![
        StreamEvent::TextDelta("Stale stall handled.".into()),
        StreamEvent::MessageEnd { stop_reason: None },
    ]);
    let agent = test_agent(provider.clone()).await;
    let session = agent.lock().await.session_id().to_owned();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session.clone(), agent.clone())]),
    ));
    let (tx, _rx) = mpsc::unbounded_channel();
    let members = Arc::new(RwLock::new(HashMap::from([(
        session.clone(),
        attached_swarm_member(&session, tx),
    )])));
    let (swarms, history, counter, events) = empty_swarm_status_state();
    let swarm = LiveTurnSwarmContext::new(&members, &swarms, &history, &counter, &events);
    // A running task, armed for 60 s, that wrote output just now: it stalled
    // earlier and has since recovered.
    let task = format!("recovered{}", std::process::id());
    let manager = crate::background::global();
    let status = manager.status_path_for(&task);
    let output = manager.output_path_for(&task);
    std::fs::write(
        &status,
        serde_json::json!({
            "task_id": task, "tool_name": "bash", "session_id": session,
            "status": "running", "exit_code": null, "error": null,
            "started_at": "2026-12-05T00:00:00Z", "completed_at": null,
            "duration_secs": null, "stall_wake_seconds": 60,
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(&output, "resumed output\n").unwrap();
    store::register(
        &session,
        format!("bg-stalled:{task}"),
        store::Snapshot::Background {
            kind: WakeKind::BackgroundStalled,
            summary: "Build · 600s".into(),
            text: "No output from Build in 60 seconds.".into(),
        },
    );
    let due = reminders::deadline(&session).unwrap();
    let flushed = reminders::flush_at(&session, &sessions, &swarm, due).await;
    let _ = (std::fs::remove_file(&status), std::fs::remove_file(&output));
    assert!(flushed);
    assert_eq!(
        provider.responses.lock().unwrap().len(),
        1,
        "a recovered task must not start a turn with its old stall warning"
    );
    assert_eq!(reminders::deadline(&session), None);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn external_mode_flushes_without_a_local_agent() {
    let _lock = crate::storage::lock_test_env();
    let root = tempfile::tempdir().unwrap();
    let _env = configure_test_env(&root);
    let _wake_mode = ScopedEnvVar::set("JCODE_WAKE_MODE", "external");
    crate::config::Config::invalidate_cache();
    // After a restart an ordinary unattached session has no revivable agent.
    let session = "session_external_reminder".to_string();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::new(),
    ));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let members = Arc::new(RwLock::new(HashMap::from([(
        session.clone(),
        attached_swarm_member(&session, tx),
    )])));
    let (swarms, history, counter, events) = empty_swarm_status_state();
    let swarm = LiveTurnSwarmContext::new(&members, &swarms, &history, &counter, &events);
    store::register(
        &session,
        "todo".into(),
        store::Snapshot::Todo {
            summary: "1 open".into(),
            text: "Finish the release notes".into(),
        },
    );
    let due = reminders::deadline(&session).unwrap();
    assert!(reminders::flush_at(&session, &sessions, &swarm, due).await);
    let requested = timeout(Duration::from_secs(2), async {
        loop {
            if let Some(ServerEvent::WakeRequested { notification, .. }) =
                rx.recv().await.map(unwrap_test_turn_event)
            {
                return notification;
            }
        }
    })
    .await
    .expect("the operator is asked to wake the session");
    assert!(requested.contains("Finish the release notes"));
    assert_ne!(
        reminders::deadline(&session),
        Some(due),
        "delivery advanced the deadline"
    );
}

async fn observed_wakes(rx: &mut mpsc::UnboundedReceiver<ServerEvent>) -> Vec<ObservedWake> {
    let mut rows = Vec::new();
    timeout(Duration::from_secs(2), async {
        while let Some(event) = rx.recv().await.map(unwrap_test_turn_event) {
            match event {
                ServerEvent::SoftInterruptInjected {
                    content,
                    display_role: Some(role),
                    timestamp_ms,
                    ..
                } => {
                    if let Some(kinds) = WakeKinds::from_display_role(&role) {
                        rows.push(ObservedWake {
                            kinds,
                            content,
                            timestamp_ms: timestamp_ms.expect("live wake has stored time"),
                        });
                    }
                }
                ServerEvent::Done { .. } => return,
                ServerEvent::Error { message, .. } => panic!("wake failed: {message}"),
                _ => {}
            }
        }
        panic!("session stream closed before turn completion");
    })
    .await
    .expect("fake provider turn finishes");
    rows
}
