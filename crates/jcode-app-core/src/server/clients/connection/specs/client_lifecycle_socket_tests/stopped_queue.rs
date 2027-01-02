//! A queued prompt after Stop: explicit input, so it lifts the Stop fence the
//! way a sent message does instead of being refused as "Session is stopped".
//! While the stopped turn is still exiting, explicit input waits for it to exit.

use super::*;

async fn reject_conflicting_prompt(
    reader: &mut BufReader<crate::transport::ReadHalf>,
    writer: &mut crate::transport::WriteHalf,
    client_id: &str,
) {
    let request = serde_json::json!({
        "type": "queue_prompt", "id": 90, "client_id": client_id,
        "content": "different prompt", "mode": "queue"
    });
    writer
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            let event: ServerEvent = serde_json::from_str(&line).unwrap();
            match event {
                ServerEvent::Error {
                    id: 90, message, ..
                } => {
                    assert!(
                        message.contains("client_id already belongs to another prompt"),
                        "{message}"
                    );
                    break;
                }
                ServerEvent::Ack { id: 90 } => panic!("conflicting prompt was accepted"),
                _ => {}
            }
        }
    })
    .await
    .expect("rejected queue prompt did not reply");
}

#[tokio::test]
async fn a_prompt_queued_after_stop_starts_a_turn() {
    use serde_json::json;
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let provider = TerminalSocketProvider::default();
    let socket = home._runtime.path().join("stopped-queue.sock");
    let server = crate::server::Server::new_with_paths(
        Arc::new(provider.clone()),
        socket.clone(),
        home._runtime.path().join("stopped-queue-debug.sock"),
    );
    let runtime = server.runtime();
    let handle = runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());
    let (reader, mut writer) = crate::transport::Stream::connect(&socket)
        .await
        .unwrap()
        .into_split();
    let mut reader = BufReader::new(reader);
    async fn send(writer: &mut crate::transport::WriteHalf, value: serde_json::Value) {
        writer
            .write_all(format!("{value}\n").as_bytes())
            .await
            .unwrap();
    }
    async fn until(
        reader: &mut BufReader<crate::transport::ReadHalf>,
        predicate: impl Fn(&ServerEvent) -> bool,
    ) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                let event: ServerEvent = serde_json::from_str(&line).unwrap();
                assert!(
                    !matches!(&event, ServerEvent::Error { message, .. } if message.contains("stopped")),
                    "{event:?}"
                );
                if predicate(&event) {
                    break;
                }
            }
        })
        .await
        .expect("daemon event timeout");
    }
    send(
        &mut writer,
        json!({"type":"subscribe","id":1,"working_dir":home._home.path()}),
    )
    .await;
    until(&mut reader, |e| matches!(e, ServerEvent::Done { id: 1 })).await;
    let (session_id, agent) = {
        let sessions = server.handles.sessions.snapshot().await;
        let (id, agent) = sessions.iter().next().unwrap();
        (id.clone(), agent.clone())
    };
    {
        let agent = agent.lock().await;
        crate::server::SessionControlHandle::new(
            &session_id,
            agent.soft_interrupt_queue(),
            agent.background_tool_signal(),
            agent.graceful_shutdown_signal(),
        )
        .enqueue_user_prompt(
            "held".into(),
            "held before Stop".into(),
            Vec::new(),
            jcode_agent_runtime::QueuedMessageMode::Queue,
            None,
        )
        .unwrap();
    }
    send(&mut writer, json!({"type":"cancel","id":2})).await;
    until(&mut reader, |e| matches!(e, ServerEvent::Ack { id: 2 })).await;
    assert!(crate::turn_activity::session_is_stopped(&session_id));
    reject_conflicting_prompt(&mut reader, &mut writer, "held").await;
    assert!(crate::turn_activity::session_is_stopped(&session_id));
    let original = "continue after Stop";
    let prompt = |id, content: &str| {
        json!({
            "type":"queue_prompt", "id":id, "client_id":"after-stop",
            "content":content, "mode":"after_yield"
        })
    };
    send(&mut writer, prompt(3, original)).await;
    until(&mut reader, |e| matches!(e, ServerEvent::Ack { id: 3 })).await;
    tokio::time::timeout(Duration::from_secs(10), provider.first_started.notified())
        .await
        .expect("the queued prompt did not start a turn");
    let first = provider.messages.lock().unwrap()[0].join("\n");
    assert!(first.contains(original) && !first.contains("held before Stop"));
    assert!(!crate::turn_activity::session_is_stopped(&session_id));
    send(&mut writer, json!({"type":"cancel","id":4})).await;
    until(&mut reader, |e| matches!(e, ServerEvent::Ack { id: 4 })).await;
    assert!(crate::turn_activity::session_is_stopped(&session_id));
    for (id, content) in [(5, original), (6, "replacement")] {
        send(&mut writer, prompt(id, content)).await;
        until(&mut reader, |event| {
            matches!(event, ServerEvent::SoftInterruptInjected { point, client_ids, .. }
                if point == "already_delivered" && client_ids == &["after-stop"])
        })
        .await;
        assert!(crate::turn_activity::session_is_stopped(&session_id));
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    let pending = crate::soft_interrupt_store::load(&session_id).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].client_id.as_deref(), Some("held"));
    let session = crate::session::Session::load(&session_id).unwrap();
    let mut receipts = session
        .iter_messages()
        .filter(|row| row.id == r#"queued:["after-stop"]"#);
    let text = receipts.next().unwrap().content_preview();
    assert!(text.contains(original) && !text.contains("replacement"));
    assert!(receipts.next().is_none());
    provider.finish_first.notify_one();
    drop(writer);
    drop(reader);
    runtime.shutdown().await;
    handle.await.unwrap();
}

/// The incident sequence on one socket: a queued prompt is promoted, the turn
/// is stopped, and the stopped turn outlives both cancel waits. Queue controls
/// stay answered throughout. A promotion and a prompt queued while the stopped
/// turn exits are explicit sends: both start once it has exited, never before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_controls_answer_while_a_stopped_turn_cannot_exit() {
    stopped_turn_queue_controls(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_prompt_cannot_lift_stop_when_turn_exits() {
    stopped_turn_queue_controls(false).await;
}

async fn stopped_turn_queue_controls(accept_explicit_input: bool) {
    use serde_json::json;
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let provider = TerminalSocketProvider::default();
    provider.long_tool.store(true, Ordering::SeqCst);
    let socket = home._runtime.path().join("stuck-stop.sock");
    let server = crate::server::Server::new_with_paths(
        Arc::new(provider.clone()),
        socket.clone(),
        home._runtime.path().join("stuck-stop-debug.sock"),
    );
    let runtime = server.runtime();
    let handle = runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());
    let (reader, mut writer) = crate::transport::Stream::connect(&socket)
        .await
        .unwrap()
        .into_split();
    let mut reader = BufReader::new(reader);
    async fn acked(
        reader: &mut BufReader<crate::transport::ReadHalf>,
        writer: &mut crate::transport::WriteHalf,
        request: serde_json::Value,
    ) {
        let want = request["id"].as_u64().unwrap();
        writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                let event: ServerEvent = serde_json::from_str(&line).unwrap();
                if matches!(&event, ServerEvent::Ack { id } | ServerEvent::Error { id, .. } if *id == want)
                {
                    break event;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no reply to {request}"));
        assert!(
            matches!(reply, ServerEvent::Ack { .. }),
            "{request}: {reply:?}"
        );
    }
    acked(
        &mut reader,
        &mut writer,
        json!({"type":"subscribe","id":1,"working_dir":home._home.path()}),
    )
    .await;
    let (session_id, agent) = {
        let sessions = server.handles.sessions.snapshot().await;
        let (id, agent) = sessions.iter().next().unwrap();
        (id.clone(), agent.clone())
    };
    let tool_started = Arc::new(tokio::sync::Notify::new());
    let registry = agent.lock().await.registry();
    registry
        .register(
            "bash".into(),
            Arc::new(NeverReturningTool(tool_started.clone())),
        )
        .await;
    acked(
        &mut reader,
        &mut writer,
        json!({"type":"message","id":2,"content":"first turn"}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), provider.first_started.notified())
        .await
        .unwrap();
    provider.finish_first.notify_one();
    tokio::time::timeout(Duration::from_secs(5), tool_started.notified())
        .await
        .unwrap();
    acked(&mut reader, &mut writer, json!({"type":"queue_prompt","id":3,"client_id":"queued","content":"queued during turn","mode":"after_yield"})).await;
    // Another holder queues for the Agent behind the turn, so the stopped turn
    // cannot finish its cleanup within either cancel wait.
    let release = Arc::new(tokio::sync::Notify::new());
    let holder = tokio::spawn({
        let agent = agent.clone();
        let release = release.clone();
        async move {
            let _agent = agent.lock().await;
            release.notified().await;
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    for request in [
        json!({"type":"interrupt_queued_prompts","id":4,"ids":["queued"]}),
        json!({"type":"set_queued_prompt_mode","id":5,"client_id":"queued","mode":"queue"}),
        json!({"type":"queue_prompt","id":60,"client_id":"explicit","content":"sent while stopping","mode":"queue"}),
        json!({"type":"cancel","id":6}),
    ] {
        acked(&mut reader, &mut writer, request).await;
    }
    if !accept_explicit_input {
        reject_conflicting_prompt(&mut reader, &mut writer, "explicit").await;
        assert!(crate::turn_activity::session_is_stopped(&session_id));
        release.notify_one();
        holder.await.unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            crate::turn_activity::global().wait_until_idle(&session_id),
        )
        .await
        .expect("stopped turn did not exit");
        assert!(crate::turn_activity::session_is_stopped(&session_id));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        drop(writer);
        drop(reader);
        runtime.shutdown().await;
        handle.await.unwrap();
        return;
    }
    for request in [
        json!({"type":"set_queued_prompt_mode","id":7,"client_id":"queued","mode":"queue"}),
        json!({"type":"queue_prompt","id":8,"client_id":"explicit","content":"sent while stopping","mode":"queue"}),
        json!({"type":"queue_prompt","id":80,"client_id":"explicit","content":"sent while stopping","mode":"queue"}),
        json!({"type":"get_queued_prompts","id":9}),
    ] {
        acked(&mut reader, &mut writer, request).await;
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert!(crate::turn_activity::session_is_stopped(&session_id));
    release.notify_one();
    holder.await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let sent = provider.messages.lock().unwrap().iter().flatten().fold(
                (false, false),
                |(explicit, promoted), text| {
                    (
                        explicit || text.contains("sent while stopping"),
                        promoted || text.contains("queued during turn"),
                    )
                },
            );
            if sent == (true, true) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("explicit sends during the stop must start once the stopped turn exits");
    assert!(!crate::turn_activity::session_is_stopped(&session_id));
    drop(writer);
    drop(reader);
    runtime.shutdown().await;
    handle.await.unwrap();
}
