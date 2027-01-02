use super::*;

#[test]
fn fifo_queue_keeps_the_second_prompt_and_persists_its_mode() {
    use jcode_agent_runtime::QueuedMessageMode::Queue;
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control =
        SessionControlHandle::cancel_only("fifo_queue_test", queue, InterruptSignal::new());
    for (id, image) in [("first", "aW1hZ2Ux"), ("second", "aW1hZ2Uy")] {
        control
            .enqueue_user_prompt(
                id.into(),
                id.into(),
                vec![("image/png".into(), image.into())],
                Queue,
                None,
            )
            .unwrap();
    }
    let batch = control.take_user_prompt_batch(false).unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].client_id.as_deref(), Some("first"));
    assert_eq!(batch[0].images[0].1, "aW1hZ2Ux");
    let remaining = control.queued_user_prompts().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].client_id, "second");
    let restored = crate::soft_interrupt_store::load("fifo_queue_test").unwrap();
    assert_eq!(restored[1].mode, Queue);
    assert_eq!(restored[1].images[0].1, "aW1hZ2Uy");
}

#[test]
fn queue_remove_and_reorder_are_atomic_against_claim() {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control =
        SessionControlHandle::cancel_only("queue_atomic_test", queue, InterruptSignal::new());
    for id in ["a", "b", "c"] {
        control
            .enqueue_user_prompt(
                id.into(),
                id.into(),
                vec![],
                jcode_agent_runtime::QueuedMessageMode::AfterYield,
                None,
            )
            .unwrap();
    }
    assert!(
        control
            .reorder_user_prompts(&["a".into(), "a".into(), "c".into()])
            .is_err()
    );
    control
        .reorder_user_prompts(&["c".into(), "a".into(), "b".into()])
        .unwrap();
    assert_eq!(
        control
            .take_next_user_prompt(false)
            .unwrap()
            .unwrap()
            .client_id
            .as_deref(),
        Some("c")
    );
    assert_eq!(
        control.remove_user_prompt("c", "conn-1").unwrap(),
        crate::protocol::QueuedPromptRemovalOutcome::InFlight
    );
    assert_eq!(
        control.remove_user_prompt("a", "conn-1").unwrap(),
        crate::protocol::QueuedPromptRemovalOutcome::Removed
    );
    assert_eq!(
        control.remove_user_prompt("missing", "conn-1").unwrap(),
        crate::protocol::QueuedPromptRemovalOutcome::NotFound
    );
    assert_eq!(
        control
            .queued_user_prompts()
            .unwrap()
            .iter()
            .map(|p| p.client_id.as_str())
            .collect::<Vec<_>>(),
        vec!["b"]
    );
}

#[test]
fn queued_edit_hold_survives_turn_end_and_saves_in_place_once() {
    use crate::protocol::QueuedPromptEditOutcome;
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control =
        SessionControlHandle::cancel_only("queue_edit_test", queue.clone(), InterruptSignal::new());
    for (id, mode) in [
        ("a", jcode_agent_runtime::QueuedMessageMode::Steer),
        ("b", jcode_agent_runtime::QueuedMessageMode::AfterYield),
        ("c", jcode_agent_runtime::QueuedMessageMode::Steer),
    ] {
        control
            .enqueue_user_prompt(id.into(), format!("text {id}"), vec![], mode, None)
            .unwrap();
    }
    control
        .set_user_prompt_editing("b", "conn-1", true)
        .unwrap();
    let prompts = control.queued_user_prompts().unwrap();
    assert_eq!(
        prompts
            .iter()
            .map(|prompt| prompt.client_id.as_str())
            .collect::<Vec<_>>(),
        ["a", "b", "c"]
    );
    assert!(prompts[1].editing, "the held item is marked editing");

    let batch = control.take_user_prompt_batch(false).unwrap();
    assert_eq!(
        batch
            .iter()
            .filter_map(|prompt| prompt.client_id.as_deref())
            .collect::<Vec<_>>(),
        ["a", "c"],
        "a held prompt must never be drained"
    );
    let remaining = control.queued_user_prompts().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].client_id, "b");

    // A second connection cannot take over the editor, release, mutate,
    // or remove the message held by the first.
    for editing in [true, false] {
        assert!(
            control
                .set_user_prompt_editing("b", "conn-2", editing)
                .is_err()
        );
    }
    assert!(
        control
            .edit_user_prompt("b", "conn-2", "wrong".into(), vec![], vec![])
            .is_err()
    );
    assert!(control.remove_user_prompt("b", "conn-2").is_err());
    assert_eq!(control.queued_user_prompts().unwrap()[0].content, "text b");
    assert!(!crate::incoming_message::release_edits(
        "queue_edit_test",
        &queue,
        "conn-2"
    ));
    assert!(control.queued_user_prompts().unwrap()[0].editing);

    assert_eq!(
        control
            .edit_user_prompt("b", "conn-1", "text b edited".into(), vec![], vec![])
            .unwrap(),
        QueuedPromptEditOutcome::Edited
    );
    let prompts = control.queued_user_prompts().unwrap();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].content, "text b edited");
    assert_eq!(
        prompts[0].mode,
        crate::protocol::QueuedPromptMode::AfterYield,
        "saving an edit keeps the delivery mode"
    );
    assert!(!prompts[0].editing, "a saved edit releases the hold");

    let next = control.take_next_user_prompt(false).unwrap().unwrap();
    assert_eq!(next.content, "text b edited");
    assert!(control.take_next_user_prompt(false).unwrap().is_none());
    assert_eq!(
        control
            .edit_user_prompt("b", "conn-1", "late".into(), vec![], vec![])
            .unwrap(),
        QueuedPromptEditOutcome::InFlight
    );
}

#[test]
fn remove_racing_turn_claim_has_exactly_one_winner() {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    for n in 0..32 {
        let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
        let control = SessionControlHandle::cancel_only(
            format!("queue_race_{n}"),
            queue.clone(),
            InterruptSignal::new(),
        );
        control
            .enqueue_user_prompt(
                "p".into(),
                "message".into(),
                vec![],
                jcode_agent_runtime::QueuedMessageMode::AfterYield,
                None,
            )
            .unwrap();
        let guard = queue.lock().unwrap();
        let gate = Arc::new(std::sync::Barrier::new(3));
        std::thread::scope(|scope| {
            let remove_control = control.clone();
            let remove_gate = gate.clone();
            let remove = scope.spawn(move || {
                remove_gate.wait();
                remove_control.remove_user_prompt("p", "conn-1").unwrap()
            });
            let claim_control = control.clone();
            let claim_gate = gate.clone();
            let claim = scope.spawn(move || {
                claim_gate.wait();
                claim_control.take_next_user_prompt(false).unwrap()
            });
            gate.wait();
            drop(guard);
            let outcome = remove.join().unwrap();
            let claimed = claim.join().unwrap();
            use crate::protocol::QueuedPromptRemovalOutcome as Outcome;
            assert!(matches!(
                (outcome, claimed),
                (Outcome::Removed, None) | (Outcome::InFlight, Some(_))
            ));
        });
    }
}

#[test]
fn remove_does_not_hide_corrupt_delivery_history() {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let sid = "queue_bad_history";
    let path = crate::session::session_path(sid).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"not a session").unwrap();
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control = SessionControlHandle::cancel_only(sid, queue, InterruptSignal::new());
    assert!(control.remove_user_prompt("p", "conn-1").is_err());
}

#[test]
fn enqueue_does_not_hide_corrupt_delivery_history() {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let sid = "queue_bad_enqueue_history";
    let path = crate::session::session_path(sid).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"not a session").unwrap();
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control = SessionControlHandle::cancel_only(sid, queue.clone(), InterruptSignal::new());
    assert!(
        control
            .enqueue_user_prompt(
                "p".into(),
                "retry".into(),
                vec![],
                jcode_agent_runtime::QueuedMessageMode::AfterYield,
                None,
            )
            .is_err()
    );
    assert!(queue.lock().unwrap().is_empty());
}

#[test]
fn a_held_steer_wakes_waits_only_after_save_cancel_or_disconnect() {
    use jcode_agent_runtime::QueuedMessageMode::{AfterYield, Steer};
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let sid = "session_held_steer";
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control = SessionControlHandle::cancel_only(sid, queue.clone(), InterruptSignal::new());
    crate::incoming_message::bind(sid, &queue);
    control
        .enqueue_user_prompt("p".into(), "follow".into(), vec![], AfterYield, None)
        .unwrap();
    for release in ["save", "cancel", "disconnect"] {
        let watch = crate::incoming_message::watch(sid);
        control.set_user_prompt_editing("p", "owner", true).unwrap();
        control.set_user_prompt_mode("p", Steer, "owner").unwrap();
        assert!(!watch.is_pending(), "an unfinished edit woke a wait");
        match release {
            "save" => {
                control
                    .edit_user_prompt("p", "owner", "edited".into(), vec![], vec![])
                    .unwrap();
            }
            "cancel" => control
                .set_user_prompt_editing("p", "owner", false)
                .unwrap(),
            _ => assert!(crate::incoming_message::release_edits(sid, &queue, "owner")),
        }
        // A delivered notification survives even if the queue changes before polling.
        control
            .set_user_prompt_mode("p", AfterYield, "owner")
            .unwrap();
        assert!(watch.is_pending(), "{release} did not wake the wait");
    }
    crate::incoming_message::forget(sid);
}

#[test]
fn durable_steer_wakes_blocking_wait_but_follow_up_does_not() {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let sid = "session_durable_steer_wakeup";
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control = SessionControlHandle::cancel_only(sid, queue, InterruptSignal::new());
    let watch = crate::incoming_message::watch(sid);
    control
        .enqueue_user_prompt(
            "follow".into(),
            "later".into(),
            vec![],
            jcode_agent_runtime::QueuedMessageMode::AfterYield,
            None,
        )
        .unwrap();
    assert!(
        !watch.is_pending(),
        "follow-up must not interrupt a blocking wait"
    );
    control
        .enqueue_user_prompt(
            "steer".into(),
            "now".into(),
            vec![],
            jcode_agent_runtime::QueuedMessageMode::Steer,
            None,
        )
        .unwrap();
    assert!(
        watch.is_pending(),
        "durable steer must wake a blocking wait"
    );
    crate::incoming_message::forget(sid);
}

#[test]
fn identity_transport_negotiation_preserves_legacy_payload_shape() {
    let identity = crate::protocol::TurnIdentity {
        runtime_generation: "runtime".into(),
        turn_id: 7,
    };
    let wrapped = ServerEvent::TurnEvent {
        identity: identity.clone(),
        text_frames: None,
        event: Box::new(ServerEvent::Done { id: 99 }),
    };
    assert!(matches!(
        event_for_transport(wrapped.clone(), false, false),
        Some(ServerEvent::Done { id: 99 })
    ));
    assert!(matches!(
        event_for_transport(wrapped, true, false),
        Some(ServerEvent::TurnEvent { .. })
    ));
    let started = ServerEvent::TurnStarted { identity };
    assert!(event_for_transport(started.clone(), false, false).is_none());
    assert!(matches!(
        event_for_transport(started, true, false),
        Some(ServerEvent::TurnStarted { .. })
    ));
    assert!(
        event_for_transport(
            ServerEvent::TurnState {
                session_id: "session".into(),
                runtime_generation: "runtime".into(),
                turn_id: None,
                latest_turn_id: 7
            },
            false,
            false
        )
        .is_none()
    );
}

#[test]
fn queued_skill_validation_does_not_fallback_after_session_read_error() {
    let _lock = crate::storage::lock_test_env();
    let _home = IsolatedReloadRecoveryEnv::new();
    let session = crate::session::Session::create(None, None);
    let path = crate::session::session_path(session.id()).unwrap();
    std::fs::create_dir_all(path).unwrap();
    assert!(queued_skill_working_dir(session.id(), "/wrong-project").is_err());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_fetches_complete_background_output_through_runtime() {
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let daemon_socket = home._runtime.path().join("bg-daemon.sock");
    let api_socket = home._runtime.path().join("bg-api.sock");
    let server = crate::server::Server::new_with_paths(
        Arc::new(CompleteImmediatelyProvider),
        daemon_socket.clone(),
        home._runtime.path().join("bg-debug.sock"),
    );
    let runtime = server.runtime();
    let daemon =
        runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&daemon_socket).unwrap());
    let mut bridge = tokio::spawn(jcode_harness_api_server::run_bridge(
        api_socket.clone(),
        daemon_socket,
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !api_socket.exists() {
            if bridge.is_finished() {
                panic!("bridge exited: {:?}", (&mut bridge).await);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    tokio::task::spawn_blocking(move || {
        let client = jcode_sdk::JcodeClient::connect(jcode_sdk::ConnectOptions {
            socket_path: Some(api_socket), client_name: "desktop-bg-test".into(),
            request_timeout: Some(Duration::from_secs(5)), ensure_runtime: false, ..Default::default()
        }).unwrap();
        let session = client.create_session(None).unwrap();
        let manager = crate::background::global();
        let status = serde_json::json!({"task_id":"bgtest123", "tool_name":"bash", "session_id":session.session_id, "status":"completed", "exit_code":0, "error":null, "started_at":"2026-01-01T00:00:00Z", "completed_at":null, "duration_secs":1.0});
        std::fs::write(manager.status_path_for("bgtest123"), status.to_string()).unwrap();
        let output = format!("{}last complete line", "line\n".repeat(300));
        std::fs::write(manager.output_path_for("bgtest123"), &output).unwrap();
        let result = client.runtime_command(&session.session_id, jcode_sdk::api::RuntimeCommand::BackgroundOutput, vec!["bgtest123".into()]).unwrap();
        assert_eq!(result.data["output"], output);
        assert!(client.runtime_command(&session.session_id, jcode_sdk::api::RuntimeCommand::BackgroundOutput, vec!["../other".into()]).is_err());
    }).await.unwrap();
    bridge.abort();
    runtime.shutdown().await;
    daemon.await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_queued_skill_crosses_real_bridge_and_daemon_into_journal() {
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let project = tempfile::tempdir().unwrap();
    let skill = project.path().join(".jcode/skills/poteto-mode");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: poteto-mode\ndescription: Test skill\n---\n\nBe concise.\n",
    )
    .unwrap();
    let daemon_socket = home._runtime.path().join("skill-daemon.sock");
    let api_socket = home._runtime.path().join("skill-api.sock");
    let server = crate::server::Server::new_with_paths(
        Arc::new(CompleteImmediatelyProvider),
        daemon_socket.clone(),
        home._runtime.path().join("skill-debug.sock"),
    );
    let runtime = server.runtime();
    let daemon =
        runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&daemon_socket).unwrap());
    let bridge = tokio::spawn(jcode_harness_api_server::run_bridge(
        api_socket.clone(),
        daemon_socket,
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !api_socket.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let project_path = project.path().to_string_lossy().into_owned();
    let session_id = tokio::task::spawn_blocking(move || {
        let client = jcode_sdk::JcodeClient::connect(jcode_sdk::ConnectOptions {
            socket_path: Some(api_socket),
            client_name: "jcode-desktop-test".into(),
            request_timeout: Some(Duration::from_secs(5)),
            ensure_runtime: false,
            ..Default::default()
        })
        .unwrap();
        assert!(client.supports("skill_message_v1"));
        assert!(client.supports("queued_prompt_active_skill"));
        let session = client.create_session(Some(project_path)).unwrap();
        let catalog = client
            .runtime_command(
                &session.session_id,
                jcode_sdk::api::RuntimeCommand::Skills,
                vec![],
            )
            .unwrap();
        assert!(
            catalog.data["skills"]
                .as_array()
                .unwrap()
                .iter()
                .any(|skill| skill["name"] == "poteto-mode")
        );
        let events = client.events(Some(&session.session_id));
        client
            .queue_prompt(
                &session.session_id,
                jcode_sdk::api::QueuedPrompt {
                    client_id: "desktop-skill-1".into(),
                    content: "fix this please".into(),
                    images: vec![],
                    attachments: vec![],
                    mode: jcode_sdk::api::QueuedPromptMode::AfterYield,
                    active_skill: Some("poteto-mode".into()),
                    editing: false,
                },
            )
            .unwrap();
        loop {
            match events
                .next_timeout(Duration::from_secs(5))
                .expect("turn event timeout")
            {
                jcode_sdk::ApiEvent::TurnDone { .. } => break,
                jcode_sdk::ApiEvent::Error { message, .. } => {
                    panic!("skill turn failed: {message}")
                }
                _ => {}
            }
        }
        session.session_id
    })
    .await
    .unwrap();
    let persisted = crate::session::Session::load(&session_id).unwrap();
    let reminder = persisted.iter_messages().position(|message| {
        message.display_role == Some(crate::session::StoredDisplayRole::System)
            && message.content.iter().any(|block| matches!(block, ContentBlock::Text { text, .. } if text.contains("# Active Skill") && text.contains("Be concise.")))
    }).expect("skill reminder in journal");
    assert!(persisted.iter_messages().skip(reminder + 1).any(|message| {
        matches!(message.role, crate::message::Role::User) && message.display_role.is_none()
            && message.content.iter().any(|block| matches!(block, ContentBlock::Text { text, .. } if text == "fix this please"))
    }));
    bridge.abort();
    runtime.shutdown().await;
    daemon.await.unwrap();
}

#[test]
fn detached_cancel_and_reload_during_ask_have_distinct_labels() -> anyhow::Result<()> {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        for is_reload in [false, true] {
            let session_id = if is_reload {
                "reload-ask-label"
            } else {
                "cancel-ask-label"
            };
            let provider: Arc<dyn Provider> = Arc::new(AskCancelProvider);
            let registry = Registry::new(provider.clone()).await;
            let session = crate::session::Session::create_with_id(session_id.into(), None, None);
            let mut agent = Agent::new_with_session(provider, registry, session, None);
            let shutdown = agent.graceful_shutdown_signal();
            let (input_tx, mut input_rx) = mpsc::unbounded_channel();
            agent.set_stdin_request_tx(input_tx);
            let agent = Arc::new(Mutex::new(agent));
            let (event_tx, mut event_rx) = mpsc::unbounded_channel();
            let task = tokio::spawn(process_message_streaming_mpsc(
                agent.clone(),
                "ask",
                Vec::new(),
                None,
                event_tx,
            ));
            let _pending_question = tokio::time::timeout(Duration::from_secs(5), input_rx.recv())
                .await?
                .expect("ask must be waiting");
            let control = SessionControlHandle::cancel_only(
                session_id,
                Arc::new(std::sync::Mutex::new(Vec::new())),
                InterruptSignal::new(),
            );
            if is_reload {
                crate::server::reload::signal_session_for_reload(session_id, &shutdown);
            } else {
                let (client_event_tx, _client_event_rx) = mpsc::unbounded_channel();
                let members = Arc::new(RwLock::new(HashMap::new()));
                let swarms = Arc::new(RwLock::new(HashMap::new()));
                let history = Arc::new(RwLock::new(std::collections::VecDeque::new()));
                let counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
                let (swarm_tx, _) = broadcast::channel(8);
                let mut processing = false;
                let mut message_id = None;
                let mut cancel_session = None;
                let mut local_task = None;
                cancel_processing_message(
                    &mut ProcessingState {
                        client_is_processing: &mut processing,
                        message_id: &mut message_id,
                        session_id: &mut cancel_session,
                        task: &mut local_task,
                    },
                    &control,
                    &client_event_tx,
                    &SwarmStatusRefs {
                        members: &members,
                        swarms_by_id: &swarms,
                        event_history: &history,
                        event_counter: &counter,
                        event_tx: &swarm_tx,
                    },
                    Some(1),
                    None,
                    None,
                )
                .await;
            }
            tokio::time::timeout(Duration::from_secs(5), task).await???;
            let mut result = None;
            while let Ok(event) = event_rx.try_recv() {
                if let ServerEvent::ToolDone { name, output, .. } = event
                    && name == "ask"
                {
                    result = Some(output);
                }
            }
            if is_reload {
                assert!(
                    result.is_none(),
                    "a recoverable ask must not appear completed: {result:?}"
                );
            } else {
                let result = result.expect("cancelled ask result");
                assert!(result.contains("cancelled by the user"), "{result}");
                assert!(!result.contains("server reload"), "{result}");
            }
            let guard = agent.lock().await;
            assert_eq!(
                crate::server::client_session::session_was_interrupted_by_reload(&guard),
                is_reload
            );
        }
        Ok::<(), anyhow::Error>(())
    })
}

/// Regression for issue #428: a turn actively streaming in this session but
/// NOT owned by the cancelling connection (no local task handle: post-reload
/// reattach, server-initiated wake turns, headless recovery) must abort
/// promptly even when the control handle's stop signal is a *different
/// instance* from the streaming agent's own `graceful_shutdown` signal.
///
/// Before the fix, `cancel_processing_message` hit the NO_LOCAL_TASK branch,
/// fired the stale handle-local signal (which nothing was listening to),
/// emitted `Interrupted` immediately, and the provider stream kept generating
/// for minutes ("Interrupting..." disappears, model keeps going, eventually
/// "Interrupted [x66]").
#[test]
fn cancel_aborts_detached_streaming_turn_with_stale_stop_signal() -> anyhow::Result<()> {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let session_id = "session_detached_streaming_cancel_428";

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let provider: Arc<dyn Provider> = Arc::new(NeverEndingStreamProvider);
        let registry = Registry::new(Arc::clone(&provider)).await;
        let mut session =
            crate::session::Session::create_with_id(session_id.to_string(), None, None);
        session.apply_route(crate::session::Route {
            model: Some("never-ending-stream".to_string()),
            ..session.route()
        });
        let agent = Arc::new(Mutex::new(Agent::new_with_session(
            provider, registry, session, None,
        )));

        let (event_tx, mut event_rx) = mpsc::unbounded_channel::<ServerEvent>();

        let turn_agent = Arc::clone(&agent);
        let turn = tokio::spawn(async move {
            process_message_streaming_mpsc(turn_agent, "stream forever", Vec::new(), None, event_tx)
                .await
        });

        // Wait until the provider stream is actively producing output.
        loop {
            match tokio::time::timeout(Duration::from_secs(5), event_rx.recv()).await {
                Ok(Some(ServerEvent::TextDelta { .. })) => break,
                Ok(Some(_)) => continue,
                Ok(None) => panic!("event channel closed before streaming started"),
                Err(_) => panic!("turn never started streaming"),
            }
        }

        // Esc arrives on a connection that does not own the task. Its control
        // handle holds a stop signal instance that is NOT the streaming
        // agent's graceful_shutdown signal (stale/lost registration).
        let stale_stop_signal = InterruptSignal::new();
        let control = SessionControlHandle::cancel_only(
            session_id,
            Arc::new(std::sync::Mutex::new(Vec::new())),
            stale_stop_signal.clone(),
        );
        let (client_event_tx, _client_event_rx) = mpsc::unbounded_channel::<ServerEvent>();
        let swarm_members = Arc::new(RwLock::new(HashMap::new()));
        let swarms_by_id = Arc::new(RwLock::new(HashMap::new()));
        let event_history = Arc::new(RwLock::new(std::collections::VecDeque::new()));
        let event_counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (swarm_event_tx, _) = broadcast::channel(8);
        let mut client_is_processing = false;
        let mut message_id = None;
        let mut cancel_session_id = None;
        let mut task = None;

        cancel_processing_message(
            &mut ProcessingState {
                client_is_processing: &mut client_is_processing,
                message_id: &mut message_id,
                session_id: &mut cancel_session_id,
                task: &mut task,
            },
            &control,
            &client_event_tx,
            &SwarmStatusRefs {
                members: &swarm_members,
                swarms_by_id: &swarms_by_id,
                event_history: &event_history,
                event_counter: &event_counter,
                event_tx: &swarm_event_tx,
            },
            Some(1),
            None,
            None,
        )
        .await;

        // The streaming turn must observe the cancel and stop promptly, not
        // minutes later when the provider happens to finish (issue #428).
        let result = tokio::time::timeout(Duration::from_secs(2), turn)
            .await
            .expect("streaming turn must abort promptly after cancel (issue #428)")
            .expect("turn task join");
        result.expect("cancelled turn should checkpoint cleanly");

        // The turn is over, so its cancel registration must be gone and the
        // agent's own signal must be reset so the *next* turn is not aborted
        // by the consumed cancel.
        assert!(
            crate::turn_cancel_registry::active_turn_signals(session_id).is_empty(),
            "finished turn must unregister its cancel signal"
        );
        let agent_signal = {
            let agent_guard = agent.lock().await;
            agent_guard.graceful_shutdown_signal()
        };
        assert!(
            !agent_signal.is_set(),
            "consumed cancel must not leak into the next turn"
        );
    });
    Ok(())
}

/// The connection that owned a turn can be gone (Desktop reconnect). The
/// requester of a cancel is a different connection and must still be told the
/// detached turn has stopped, or its UI waits for confirmation forever.
#[test]
fn detached_cancel_is_confirmed_to_the_requesting_connection() -> anyhow::Result<()> {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let session_id = "session_detached_cancel_confirmation";

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let provider: Arc<dyn Provider> = Arc::new(NeverEndingStreamProvider);
        let registry = Registry::new(Arc::clone(&provider)).await;
        let mut session =
            crate::session::Session::create_with_id(session_id.to_string(), None, None);
        session.apply_route(crate::session::Route {
            model: Some("never-ending-stream".to_string()),
            ..session.route()
        });
        let agent = Arc::new(Mutex::new(Agent::new_with_session(
            provider, registry, session, None,
        )));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel::<ServerEvent>();
        let turn_agent = Arc::clone(&agent);
        let turn = tokio::spawn(async move {
            process_message_streaming_mpsc(turn_agent, "stream forever", Vec::new(), None, event_tx)
                .await
        });
        loop {
            match tokio::time::timeout(Duration::from_secs(5), event_rx.recv()).await {
                Ok(Some(ServerEvent::TextDelta { .. })) => break,
                Ok(Some(_)) => continue,
                Ok(None) => panic!("event channel closed before streaming started"),
                Err(_) => panic!("turn never started streaming"),
            }
        }

        let control = SessionControlHandle::cancel_only(
            session_id,
            Arc::new(std::sync::Mutex::new(Vec::new())),
            InterruptSignal::new(),
        );
        let (client_event_tx, mut client_event_rx) = mpsc::unbounded_channel::<ServerEvent>();
        let swarm_members = Arc::new(RwLock::new(HashMap::new()));
        let swarms_by_id = Arc::new(RwLock::new(HashMap::new()));
        let event_history = Arc::new(RwLock::new(std::collections::VecDeque::new()));
        let event_counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (swarm_event_tx, _) = broadcast::channel(8);
        let mut client_is_processing = false;
        let mut message_id = None;
        let mut cancel_session_id = None;
        let mut task = None;
        cancel_processing_message(
            &mut ProcessingState {
                client_is_processing: &mut client_is_processing,
                message_id: &mut message_id,
                session_id: &mut cancel_session_id,
                task: &mut task,
            },
            &control,
            &client_event_tx,
            &SwarmStatusRefs {
                members: &swarm_members,
                swarms_by_id: &swarms_by_id,
                event_history: &event_history,
                event_counter: &event_counter,
                event_tx: &swarm_event_tx,
            },
            Some(1),
            None,
            None,
        )
        .await;

        tokio::time::timeout(Duration::from_secs(2), turn)
            .await
            .expect("turn must stop")
            .expect("turn task join")
            .expect("cancelled turn should checkpoint cleanly");
        match tokio::time::timeout(Duration::from_secs(2), client_event_rx.recv()).await {
            Ok(Some(ServerEvent::Interrupted)) => {}
            other => {
                panic!("requester must receive Interrupted once the turn exits, got {other:?}")
            }
        }
    });
    Ok(())
}

/// A cancel that arrives while the session is idle must not arm the cancel
/// signal at all.
///
/// The no-local-task branch cannot tell an idle session from one whose turn
/// another connection owns, so it used to fire the signal and clear it on a
/// 500ms timer. Any message sent inside that window began with the flag
/// already set and was aborted the instant it started: no reply, no error,
/// just a message that vanished. Pressing Esc on an idle prompt and typing
/// immediately is an ordinary thing to do, so this must be a true no-op.
#[test]
fn idle_cancel_does_not_arm_the_signal_for_the_next_turn() -> anyhow::Result<()> {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let session_id = "session_idle_cancel_noop";

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let stop_signal = InterruptSignal::new();
        let control = SessionControlHandle::cancel_only(
            session_id,
            Arc::new(std::sync::Mutex::new(Vec::new())),
            stop_signal.clone(),
        );
        let (client_event_tx, mut client_event_rx) = mpsc::unbounded_channel::<ServerEvent>();
        let swarm_members = Arc::new(RwLock::new(HashMap::new()));
        let swarms_by_id = Arc::new(RwLock::new(HashMap::new()));
        let event_history = Arc::new(RwLock::new(std::collections::VecDeque::new()));
        let event_counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (swarm_event_tx, _) = broadcast::channel(8);
        let mut client_is_processing = false;
        let mut message_id = None;
        let mut cancel_session_id = None;
        let mut task = None;

        assert!(
            !crate::turn_cancel_registry::has_active_turn(session_id),
            "test precondition: the session must be idle"
        );

        cancel_processing_message(
            &mut ProcessingState {
                client_is_processing: &mut client_is_processing,
                message_id: &mut message_id,
                session_id: &mut cancel_session_id,
                task: &mut task,
            },
            &control,
            &client_event_tx,
            &SwarmStatusRefs {
                members: &swarm_members,
                swarms_by_id: &swarms_by_id,
                event_history: &event_history,
                event_counter: &event_counter,
                event_tx: &swarm_event_tx,
            },
            Some(1),
            None,
            None,
        )
        .await;

        assert!(
            !stop_signal.is_set(),
            "an idle cancel must not arm the stop signal; the next turn would die instantly"
        );
        match client_event_rx.try_recv() {
            Ok(ServerEvent::Interrupted) => {}
            other => panic!("idle cancel must still report Interrupted, got {other:?}"),
        }
    });
    Ok(())
}

#[test]
fn ping_request_is_lightweight_control_request() {
    assert!((Request::Ping { id: 1 }).is_lightweight_control_request());
}

#[test]
fn initial_subscribe_requires_an_absolute_client_working_dir() {
    for invalid in [None, Some(""), Some("relative/project")] {
        let error = initial_subscribe_working_dir(&subscribe_request(invalid))
            .expect_err("invalid client cwd must be rejected before session creation");
        assert!(error.contains("working_dir") || error.contains("working directory"));
    }

    let absolute = std::env::temp_dir().join("jcode-client-project");
    assert_eq!(
        initial_subscribe_working_dir(&subscribe_request(absolute.to_str()))
            .expect("absolute client cwd"),
        absolute.to_string_lossy()
    );

    let error = initial_subscribe_working_dir(&Request::GetState { id: 2 })
        .expect_err("stateful requests must not create an unbound session");
    assert!(error.contains("must Subscribe"));
}

#[test]
fn remote_subscribe_requires_an_existing_server_directory() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let file = directory.path().join("not-a-directory");
    std::fs::write(&file, "file")?;
    let missing = directory.path().join("missing");
    for path in [&file, &missing] {
        let mut request = subscribe_request(path.to_str());
        assert!(
            initial_subscribe_working_dir(&request).is_ok(),
            "local subscription behavior remains unchanged"
        );
        if let Request::Subscribe {
            continue_on_disconnect,
            ..
        } = &mut request
        {
            *continue_on_disconnect = true;
        }
        assert!(
            initial_subscribe_working_dir(&request)
                .unwrap_err()
                .contains("must exist and be a directory on the server")
        );
    }
    assert_eq!(
        validated_subscribe_working_dir(directory.path().to_str(), true)
            .expect("existing directory"),
        directory.path().to_str().unwrap()
    );
    Ok(())
}

#[tokio::test]
async fn new_client_agent_stamps_client_cwd_into_initial_context() {
    let provider: Arc<dyn Provider> = Arc::new(CompleteImmediatelyProvider);
    let registry = Registry::new(Arc::clone(&provider)).await;
    let client_cwd = std::env::temp_dir().join("jcode-authoritative-client-project");
    let client_cwd = client_cwd.to_string_lossy();
    let agent = Agent::new_with_initial_working_dir(provider, registry, Some(&client_cwd));

    assert_eq!(agent.working_dir(), Some(client_cwd.as_ref()));
    let context = agent.iter_messages().next().unwrap().content_preview();
    assert!(
        context.contains(&format!("Working directory: {client_cwd}")),
        "initial context must be created from the client cwd: {context}"
    );
}

#[test]
fn server_reload_starting_is_true_only_for_recent_starting_marker() {
    let _guard = crate::storage::lock_test_env();
    let _runtime = IsolatedRuntimeDir::new();

    assert!(!server_reload_starting());

    crate::server::write_reload_state(
        "reload-lifecycle-test",
        "test-hash",
        crate::server::ReloadPhase::Starting,
        Some("session_test_reload".to_string()),
    );
    assert!(server_reload_starting());

    crate::server::write_reload_state(
        "reload-lifecycle-test",
        "test-hash",
        crate::server::ReloadPhase::SocketReady,
        Some("session_test_reload".to_string()),
    );
    assert!(!server_reload_starting());
}

#[test]
fn reload_starting_rejects_new_turn_without_spawning_processing_task() {
    let _guard = crate::storage::lock_test_env();
    let _runtime = IsolatedRuntimeDir::new();
    crate::server::write_reload_state(
        "reload-lifecycle-starting",
        "test-hash",
        crate::server::ReloadPhase::Starting,
        Some("session_guard".to_string()),
    );

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let forked = Arc::new(AtomicBool::new(false));
        let provider: Arc<dyn Provider> = Arc::new(PanicOnForkProvider {
            forked: Arc::clone(&forked),
        });
        let registry = Registry::new(Arc::clone(&provider)).await;
        let mut session =
            crate::session::Session::create_with_id("session_guard".to_string(), None, None);
        session.apply_route(crate::session::Route {
            model: Some("panic-on-fork".to_string()),
            ..session.route()
        });
        let agent = Arc::new(Mutex::new(Agent::new_with_session(
            provider, registry, session, None,
        )));

        let (client_event_tx, mut client_event_rx) = mpsc::unbounded_channel::<ServerEvent>();
        let (processing_done_tx, mut processing_done_rx) = mpsc::unbounded_channel();
        let mut client_is_processing = false;
        let mut processing_message_id = None;
        let mut processing_session_id = None;
        let mut processing_task = None;
        let swarm_members = Arc::new(RwLock::new(HashMap::new()));
        let swarms_by_id = Arc::new(RwLock::new(HashMap::new()));
        let event_history = Arc::new(RwLock::new(std::collections::VecDeque::new()));
        let event_counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (swarm_event_tx, _) = broadcast::channel(8);

        start_processing_message(
            ProcessingMessage {
                inline_html: false,
                attachment_data: None,
                queued_client_id: None,
                jarvis_voice: false,
                resume_cache_pause: false,
                id: 42,
                content: "do not start during reload".to_string(),
                images: Vec::new(),
                system_reminder: None,
                active_skill: None,
                pending_check: None,
                server_failover: false,
            },
            "session_guard",
            &mut ProcessingState {
                client_is_processing: &mut client_is_processing,
                message_id: &mut processing_message_id,
                session_id: &mut processing_session_id,
                task: &mut processing_task,
            },
            &agent,
            &client_event_tx,
            &processing_done_tx,
            Vec::new(),
            &SwarmStatusRefs {
                members: &swarm_members,
                swarms_by_id: &swarms_by_id,
                event_history: &event_history,
                event_counter: &event_counter,
                event_tx: &swarm_event_tx,
            },
        )
        .await;

        let event = client_event_rx
            .recv()
            .await
            .expect("reload event should be sent to client");
        assert!(matches!(
            event,
            ServerEvent::Reloading {
                new_socket: None,
                ..
            }
        ));
        assert!(
            client_event_rx.try_recv().is_err(),
            "reload guard should only emit the reload notification"
        );
        assert!(!client_is_processing);
        assert_eq!(processing_message_id, None);
        assert_eq!(processing_session_id, None);
        assert!(processing_task.is_none());
        assert!(processing_done_rx.try_recv().is_err());
        assert!(
            !forked.load(Ordering::SeqCst),
            "rejecting during reload should not fork or invoke provider work"
        );
    });
}

include!("text_framing_tests.rs");

#[tokio::test]
async fn turn_publication_reserves_runtime_until_aborted_or_finished_queue_drains() {
    let _guard = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let provider: Arc<dyn Provider> = Arc::new(CompleteImmediatelyProvider);
    let registry = Registry::new(Arc::clone(&provider)).await;
    let mut agent = Agent::new(provider, registry);
    let initial_messages = agent.message_count();
    let reserved = agent.claim_server_turn().unwrap();
    let (output, _) = mpsc::unbounded_channel();
    assert!(agent.run_once("forbidden direct turn").await.is_err());
    assert!(agent.run_once_capture("forbidden capture").await.is_err());
    assert!(
        agent
            .run_once_streaming_mpsc("forbidden stream", Vec::new(), None, output)
            .await
            .is_err()
    );
    assert_eq!(
        agent.message_count(),
        initial_messages,
        "rejected entries must not touch transcript"
    );
    drop(reserved);
    for abort in [false, true] {
        let members = Arc::new(RwLock::new(HashMap::new()));
        let blocked_delivery = members.write().await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let lease = agent.claim_server_turn().unwrap();
        let events = super::super::super::state::TurnEventChannel::new(
            agent.session_id().into(),
            Arc::clone(&members),
            tx,
            &lease,
        );
        let retained_sender = events.sender();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let producer = tokio::spawn(async move {
            events
                .sender()
                .send(ServerEvent::TextDelta {
                    text: "old output".into(),
                })
                .unwrap();
            events.sender().send(ServerEvent::Done { id: 7 }).unwrap();
            ready_tx.send(()).unwrap();
            if abort {
                std::future::pending::<()>().await;
            }
            events.finish().await;
            drop(lease);
        });
        ready_rx.await.unwrap();
        if abort {
            producer.abort();
            assert!(producer.await.unwrap_err().is_cancelled());
        } else {
            // Drop the handle, not the task. Normal finalization must also
            // remain reserved while the publication queue is blocked.
            drop(producer);
        }
        assert!(
            agent.claim_server_turn().is_err(),
            "queue still owns the old turn"
        );
        assert!(rx.try_recv().is_err());
        drop(blocked_delivery);
        assert!(matches!(
            rx.recv().await,
            Some(ServerEvent::TurnStarted { .. })
        ));
        assert!(
            matches!(rx.recv().await, Some(ServerEvent::TurnEvent { event, .. })
            if matches!(&*event, ServerEvent::TextDelta { text } if text == "old output"))
        );
        assert!(
            matches!(rx.recv().await, Some(ServerEvent::TurnEvent { event, .. })
            if matches!(*event, ServerEvent::Done { id: 7 }))
        );
        let next = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(lease) = agent.claim_server_turn() {
                    break lease;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("drained queue releases the runtime");
        assert!(
            retained_sender.send(ServerEvent::Done { id: 7 }).is_err(),
            "late producer clones cannot inject terminals into the new turn"
        );
        assert!(rx.try_recv().is_err());
        drop(next);
    }
}

#[tokio::test]
async fn terminal_done_then_immediate_message_reconciles_finished_turn() {
    let _guard = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let session_id = "session_terminal_then_message";
    let provider: Arc<dyn Provider> = Arc::new(CompleteImmediatelyProvider);
    let registry = Registry::new(Arc::clone(&provider)).await;
    let mut session = crate::session::Session::create_with_id(session_id.into(), None, None);
    session.apply_route(crate::session::Route {
        model: Some("complete-immediately".into()),
        ..session.route()
    });
    let agent = Arc::new(Mutex::new(Agent::new_with_session(
        provider, registry, session, None,
    )));
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel();
    let (request_tx, mut request_rx) = mpsc::unbounded_channel();
    let connections = Arc::new(RwLock::new(HashMap::new()));
    let members = Arc::new(RwLock::new(HashMap::new()));
    let swarms = Arc::new(RwLock::new(HashMap::new()));
    let history = Arc::new(RwLock::new(std::collections::VecDeque::new()));
    let counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (swarm_tx, _) = broadcast::channel(8);
    let swarm = SwarmStatusRefs {
        members: &members,
        swarms_by_id: &swarms,
        event_history: &history,
        event_counter: &counter,
        event_tx: &swarm_tx,
    };
    let mut processing = false;
    let mut message_id = None;
    let mut processing_session = None;
    let mut task = None;
    let mut state = ProcessingState {
        client_is_processing: &mut processing,
        message_id: &mut message_id,
        session_id: &mut processing_session,
        task: &mut task,
    };

    // Another connection has accepted a turn but has not spawned its provider
    // task yet. Connection-local flags are idle and the Agent mutex is free.
    // Only the runtime reservation can reject this competing acceptance.
    let initial_messages = agent.lock().await.message_count();
    let other_connection = agent.lock().await.claim_server_turn().unwrap();
    start_processing_message(
        ProcessingMessage {
            inline_html: false,
            attachment_data: None,
            queued_client_id: None,
            jarvis_voice: false,
            resume_cache_pause: false,
            id: 1,
            content: "must not enter transcript".into(),
            images: Vec::new(),
            system_reminder: None,
            active_skill: None,
            pending_check: None,
            server_failover: false,
        },
        session_id,
        &mut state,
        &agent,
        &event_tx,
        &done_tx,
        Vec::new(),
        &swarm,
    )
    .await;
    assert!(matches!(event_rx.recv().await.unwrap(),
        ServerEvent::Error { id: 1, message, .. } if message == "Already processing a message"));
    assert!(!*state.client_is_processing);
    assert!(state.task.is_none());
    assert!(done_rx.try_recv().is_err());
    assert_eq!(agent.lock().await.message_count(), initial_messages);
    drop(other_connection);

    for (id, content) in [(1, "first turn"), (2, "acceptance back on laptop")] {
        request_tx
            .send(ProcessingMessage {
                inline_html: false,
                attachment_data: None,
                queued_client_id: None,
                jarvis_voice: false,
                resume_cache_pause: false,
                id,
                content: content.into(),
                images: Vec::new(),
                system_reminder: None,
                active_skill: None,
                pending_check: None,
                server_failover: false,
            })
            .unwrap();
        // Force the real actor's worst-case ordering: after Done, both input
        // and completion are ready, but biased select chooses input first.
        let message = tokio::select! {
            biased;
            message = request_rx.recv() => message.unwrap(),
            _ = done_rx.recv() => panic!("input must win the biased select"),
        };
        if id == 2 {
            assert!(
                *state.client_is_processing,
                "old local state is still busy after Done"
            );
            assert_eq!(*state.message_id, Some(1));
        }
        reconcile_processing_completions(
            None,
            &mut done_rx,
            &mut state,
            "connection",
            &connections,
            &swarm,
        )
        .await;
        assert!(!*state.client_is_processing);
        assert!(state.message_id.is_none());
        assert!(state.session_id.is_none());
        assert!(state.task.is_none());
        start_processing_message(
            message,
            session_id,
            &mut state,
            &agent,
            &event_tx,
            &done_tx,
            Vec::new(),
            &swarm,
        )
        .await;
        assert!(*state.client_is_processing);
        assert_eq!(*state.message_id, Some(id));

        if id == 2 {
            let stale_owner = tokio::spawn(async {}).id();
            done_tx.send((2, Ok(()), None, stale_owner, None)).unwrap();
            done_tx
                .send((
                    2,
                    Err(anyhow::anyhow!("late error")),
                    None,
                    stale_owner,
                    None,
                ))
                .unwrap();
            reconcile_processing_completions(
                None,
                &mut done_rx,
                &mut state,
                "connection",
                &connections,
                &swarm,
            )
            .await;
            assert!(*state.client_is_processing);
            assert_eq!(*state.message_id, Some(2));
            assert_eq!(state.session_id.as_deref(), Some(session_id));
            assert!(state.task.is_some());
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match recv_turn_payload(&mut event_rx).await.unwrap() {
                    ServerEvent::Done { id: done_id } => {
                        assert_eq!(done_id, id, "no duplicate terminal from the previous turn");
                        break;
                    }
                    ServerEvent::Error { message, .. } => {
                        panic!("new turn was rejected: {message}")
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("each prompt must reach the provider and complete");
        // Deliberately do not poll completion here. The next Message must
        // reconcile it, rather than becoming a lost interleave.
    }
    reconcile_processing_completions(
        None,
        &mut done_rx,
        &mut state,
        "connection",
        &connections,
        &swarm,
    )
    .await;
    assert!(!*state.client_is_processing);
    let persisted = crate::session::Session::load(session_id).unwrap();
    for expected in ["first turn", "acceptance back on laptop"] {
        assert!(
            persisted.iter_messages().any(|message| {
                message.content.iter().any(
                    |block| matches!(block, ContentBlock::Text { text, .. } if text == expected),
                )
            }),
            "prompt must be persisted as a real model turn: {expected}"
        );
    }
}

#[tokio::test]
async fn terminal_reconciliation_waits_for_terminal_enqueue_for_done_and_error() {
    let _guard = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    for failed in [false, true] {
        let (done_tx, mut done_rx) = mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut task = Some(tokio::spawn(async move {
            let result = if failed {
                Err(anyhow::anyhow!("terminal test error"))
            } else {
                Ok(())
            };
            done_tx
                .send((7, result, None, tokio::task::id(), None))
                .unwrap();
            release_rx.await.unwrap();
            let terminal = if failed {
                ServerEvent::Error {
                    id: 7,
                    message: "terminal test error".into(),
                    retry_after_secs: Some(3),
                }
            } else {
                ServerEvent::Done { id: 7 }
            };
            event_tx.send(terminal).unwrap();
        }));
        let completion = done_rx.recv().await.unwrap();
        let mut processing = true;
        let mut message_id = Some(7);
        let mut session_id = Some("session_terminal_enqueue_gap".to_string());
        let mut state = ProcessingState {
            client_is_processing: &mut processing,
            message_id: &mut message_id,
            session_id: &mut session_id,
            task: &mut task,
        };
        let (disconnect_tx, _) = mpsc::unbounded_channel();
        let connections = Arc::new(RwLock::new(HashMap::from([(
            "connection".into(),
            ClientConnectionInfo {
                client_id: "connection".into(),
                session_id: "session_terminal_enqueue_gap".into(),
                client_instance_id: None,
                debug_client_id: None,
                connected_at: Instant::now(),
                last_seen: Instant::now(),
                is_processing: true,
                current_tool_name: Some("old tool".into()),
                terminal_env: Vec::new(),
                disconnect_tx,
            },
        )])));
        let members = Arc::new(RwLock::new(HashMap::new()));
        let swarms = Arc::new(RwLock::new(HashMap::new()));
        let history = Arc::new(RwLock::new(std::collections::VecDeque::new()));
        let counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (swarm_tx, _) = broadcast::channel(8);
        let swarm = SwarmStatusRefs {
            members: &members,
            swarms_by_id: &swarms,
            event_history: &history,
            event_counter: &counter,
            event_tx: &swarm_tx,
        };
        {
            let reconcile = reconcile_processing_completions(
                Some(completion),
                &mut done_rx,
                &mut state,
                "connection",
                &connections,
                &swarm,
            );
            tokio::pin!(reconcile);
            assert!(
                futures::poll!(&mut reconcile).is_pending(),
                "must not retire before terminal enqueue"
            );
            assert!(event_rx.try_recv().is_err());
            release_tx.send(()).unwrap();
            reconcile.await;
        }
        assert!(!*state.client_is_processing);
        assert!(state.message_id.is_none());
        assert!(state.session_id.is_none());
        assert!(state.task.is_none());
        let connections = connections.read().await;
        assert!(!connections["connection"].is_processing);
        assert!(connections["connection"].current_tool_name.is_none());
        let terminal = event_rx
            .try_recv()
            .expect("terminal is queued before new turn can start");
        if failed {
            assert!(matches!(
                terminal,
                ServerEvent::Error {
                    id: 7,
                    retry_after_secs: Some(3),
                    ..
                }
            ));
        } else {
            assert!(matches!(terminal, ServerEvent::Done { id: 7 }));
        }
        assert!(event_rx.try_recv().is_err(), "one terminal event only");
    }
}

#[test]
fn queue_preserves_separate_turns_during_update_handoff() {
    use jcode_agent_runtime::QueuedMessageMode::{Queue, Steer};
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let sid = "queue_park_test";
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control = SessionControlHandle::cancel_only(sid, queue.clone(), InterruptSignal::new());
    for (id, mode) in [("guide", Steer), ("one", Queue), ("two", Queue)] {
        control
            .enqueue_user_prompt(id.into(), id.into(), vec![], mode, None)
            .unwrap();
    }
    control
        .set_user_prompt_editing("guide", "editor", true)
        .unwrap();
    assert!(control.park_for_update().unwrap());
    assert!(queue.lock().unwrap()[0].editing_by.is_some());
    *queue.lock().unwrap() = crate::soft_interrupt_store::load(sid).unwrap();
    for id in ["guide", "one", "two"] {
        let batch = control.take_user_prompt_batch(true).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].client_id.as_deref(), Some(id));
        assert_ne!(
            batch[0].mode,
            jcode_agent_runtime::QueuedMessageMode::Interrupt
        );
    }
}

#[test]
fn accepted_turn_keeps_pipelined_steer_and_queue_until_provider_registration() {
    use jcode_agent_runtime::QueuedMessageMode::{Queue, Steer};
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let sid = "pipeline_start";
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control = SessionControlHandle::cancel_only(sid, queue.clone(), InterruptSignal::new());
    let (handle, _registration) = futures::future::AbortHandle::new_pair();
    let _supervisor = crate::turn_cancel_registry::register_force_stop(sid, handle);
    for (id, mode) in [("guide", Steer), ("waiting", Queue)] {
        control
            .enqueue_user_prompt_with_skill(
                id.into(),
                id.into(),
                vec![],
                mode,
                None,
                None,
                vec![],
                None,
                true,
            )
            .unwrap();
    }
    let pending = queue.lock().unwrap();
    assert_eq!(pending[0].mode, Steer);
    assert_eq!(pending[1].mode, Queue);
    assert!(!pending[1].starts_after_stop());
}

#[test]
fn update_preserves_idle_backlog_without_a_witnessed_yield() {
    use jcode_agent_runtime::QueuedMessageMode::{AfterYield, Queue};
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let sid = "update_idle_unknown";
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control = SessionControlHandle::cancel_only(sid, queue.clone(), InterruptSignal::new());
    control
        .enqueue_user_prompt("waiting".into(), "waiting".into(), vec![], Queue, None)
        .unwrap();
    control
        .enqueue_user_prompt_with_skill(
            "direct".into(),
            "direct".into(),
            vec![],
            AfterYield,
            None,
            None,
            vec![],
            None,
            true,
        )
        .unwrap();
    *queue.lock().unwrap() = crate::soft_interrupt_store::load(sid).unwrap();
    // A new mobile submission must follow the parked request, even when the
    // previous daemon's last outcome is unavailable after reload.
    control
        .enqueue_user_prompt_with_skill(
            "fresh".into(),
            "fresh".into(),
            vec![],
            Queue,
            None,
            None,
            vec![],
            None,
            true,
        )
        .unwrap();
    *queue.lock().unwrap() = crate::soft_interrupt_store::load(sid).unwrap();
    control
        .set_user_prompt_editing("waiting", "editor", true)
        .unwrap();
    for (expected, armed_only) in [("direct", true), ("fresh", false)] {
        let batch = control.take_user_prompt_batch(armed_only).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].content, expected);
    }
    assert!(control.take_user_prompt_batch(true).unwrap().is_empty());
    let pending = queue.lock().unwrap();
    assert_eq!(pending.len(), 3);
    assert!(pending[..2].iter().all(|m| m.mode.is_in_flight()));
    assert_eq!(pending[2].content, "waiting");
    assert!(!pending[2].starts_after_stop());
}

#[test]
fn update_parks_direct_messages_behind_edits_without_downgrading_a_live_steer() {
    use jcode_agent_runtime::QueuedMessageMode::{AfterYield, Queue, Steer};
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let sid = "park_behind_edit";
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control = SessionControlHandle::cancel_only(sid, queue.clone(), InterruptSignal::new());
    let _active = crate::turn_cancel_registry::register_active_turn(sid, InterruptSignal::new());
    for (id, mode) in [("guide", Steer), ("held", Queue), ("direct", AfterYield)] {
        control
            .enqueue_user_prompt(id.into(), id.into(), vec![], mode, None)
            .unwrap();
    }
    control
        .set_user_prompt_editing("held", "editor", true)
        .unwrap();
    assert!(control.park_for_update().unwrap());
    {
        let q = queue.lock().unwrap();
        assert_eq!(q[0].mode, Steer);
        assert!(q[2].starts_after_stop());
    }
    assert!(control.take_user_prompt_batch(true).unwrap().is_empty());
    control
        .set_user_prompt_editing("held", "editor", false)
        .unwrap();
    for name in ["held", "direct"] {
        let batch = control.take_user_prompt_batch(true).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].content, name);
    }
}

#[test]
fn steer_and_send_now_respect_holds_and_inflight_claims() {
    use jcode_agent_runtime::QueuedMessageMode::{AfterYield, Queue, Steer};
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control = SessionControlHandle::cancel_only(
        "steer_claim_test",
        queue.clone(),
        InterruptSignal::new(),
    );
    for (id, mode) in [("first", Queue), ("selected", Steer)] {
        control
            .enqueue_user_prompt(id.into(), id.into(), vec![], mode, None)
            .unwrap();
    }
    assert!(queue.lock().unwrap()[1].urgent);
    control
        .set_user_prompt_mode("selected", AfterYield, "editor")
        .unwrap();
    assert!(control.take_user_prompt_batch(true).unwrap().is_empty());
    control
        .set_user_prompt_editing("selected", "editor", true)
        .unwrap();
    let ids = ["selected".to_owned()];
    assert!(control.interrupt_user_prompts(&ids).is_err());
    assert!(
        control
            .set_user_prompt_mode("selected", Steer, "other")
            .is_err()
    );
    drop(
        crate::turn_activity::global()
            .stop("steer_claim_test")
            .unwrap(),
    );
    assert!(
        !control
            .set_user_prompt_mode("selected", Steer, "editor")
            .unwrap()
    );
    assert_eq!(queue.lock().unwrap()[1].mode, Steer);
    assert!(control.queued_user_prompts().unwrap()[1].editing);
    assert!(control.interrupt_user_prompts(&ids).is_err());
    control
        .set_user_prompt_editing("selected", "editor", false)
        .unwrap();
    assert!(queue.lock().unwrap()[1].urgent);
    assert!(
        control
            .set_user_prompt_mode("selected", Steer, "editor")
            .unwrap()
    );
    assert_eq!(queue.lock().unwrap()[0].mode, AfterYield);
    assert_eq!(
        control.interrupt_user_prompts(&ids).unwrap(),
        (true, vec![])
    );
    let batch = control.take_user_prompt_batch(true).unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].client_id.as_deref(), Some("selected"));
    assert_eq!(
        control.interrupt_user_prompts(&ids).unwrap(),
        (false, vec![])
    );
    assert!(control.take_user_prompt_batch(true).unwrap().is_empty());
    assert_eq!(control.queued_user_prompts().unwrap()[0].client_id, "first");
}
