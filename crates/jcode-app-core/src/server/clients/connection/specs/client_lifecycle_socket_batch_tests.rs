use super::*;

#[cfg(unix)]
async fn send_request(writer: &mut crate::transport::WriteHalf, value: serde_json::Value) {
    writer
        .write_all(format!("{value}\n").as_bytes())
        .await
        .unwrap();
}

#[cfg(unix)]
async fn until_socket_event(
    reader: &mut BufReader<crate::transport::ReadHalf>,
    mut predicate: impl FnMut(&ServerEvent) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            let event: ServerEvent = serde_json::from_str(&line).unwrap();
            if predicate(&event) {
                break;
            }
        }
    })
    .await
    .expect("daemon event timeout");
}

#[cfg(unix)]
#[tokio::test]
async fn fragmented_request_survives_a_bus_event_over_socket() {
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let socket = home._runtime.path().join("fragmented-request.sock");
    let server = crate::server::Server::new_with_paths(
        Arc::new(TerminalSocketProvider::default()),
        socket.clone(),
        home._runtime.path().join("fragmented-debug.sock"),
    );
    let handle = server
        .runtime()
        .spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());
    let (reader, mut writer) = crate::transport::Stream::connect(&socket)
        .await
        .unwrap()
        .into_split();
    let mut events = BufReader::new(reader).lines();

    // The first read can already buffer the Ping prefix along with Subscribe.
    let subscribe = serde_json::json!({"type":"subscribe","id":1,"working_dir":home._home.path()});
    writer
        .write_all(format!("{subscribe}\n{{\"type\":\"ping\",").as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut session_id = None;
        loop {
            let line = events.next_line().await.unwrap().unwrap();
            match serde_json::from_str::<ServerEvent>(&line).unwrap() {
                ServerEvent::SessionId { session_id: id } => session_id = Some(id),
                ServerEvent::Done { id: 1 } => break,
                _ => {}
            }
        }
        let session_id = session_id.expect("Subscribe returned a session ID");
        let message = "event between request fragments";
        crate::bus::Bus::global().publish(crate::bus::BusEvent::SettingChange {
            session_id,
            message: message.into(),
        });
        loop {
            let line = events.next_line().await.unwrap().unwrap();
            if matches!(serde_json::from_str::<ServerEvent>(&line).unwrap(),
                ServerEvent::Notification { message: text, .. } if text == message)
            {
                break;
            }
        }
        writer.write_all(b"\"id\":2}\n").await.unwrap();
        loop {
            let line = events.next_line().await.unwrap().unwrap();
            match serde_json::from_str::<ServerEvent>(&line).unwrap() {
                ServerEvent::Pong { id: 2, .. } => break,
                ServerEvent::Error { message, .. } => panic!("fragmented Ping rejected: {message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("expected Subscribe, bus notification and Pong");
    handle.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn interrupt_queued_batch_delivers_one_turn_promptly() {
    interrupt_batch("after_yield", false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn interrupt_fifo_batch_delivers_one_turn_promptly() {
    interrupt_batch("queue", false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn separate_text_then_image_keeps_order_and_receipts_over_socket() {
    interrupt_batch("after_yield", true).await;
}

#[cfg(unix)]
async fn interrupt_batch(mode: &str, text_then_image: bool) {
    use serde_json::json;
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    for (name, body) in [
        ("batch-one", "First skill instructions"),
        ("batch-two", "Second skill instructions"),
    ] {
        let dir = home._home.path().join(".jcode/skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: test\n---\n\n{body}\n"),
        )
        .unwrap();
    }
    let provider = TerminalSocketProvider::default();
    provider.long_tool.store(true, Ordering::SeqCst);
    let socket = home._runtime.path().join("batch-interrupt.sock");
    let server = crate::server::Server::new_with_paths(
        Arc::new(provider.clone()),
        socket.clone(),
        home._runtime.path().join("batch-debug.sock"),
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
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                let event: ServerEvent = serde_json::from_str(&line).unwrap();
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
    send(
        &mut writer,
        json!({"type":"message","id":2,"content":"busy"}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), provider.first_started.notified())
        .await
        .unwrap();
    provider.finish_first.notify_one();
    until(
        &mut reader,
        |e| matches!(e, ServerEvent::ToolStart { name, .. } if name == "bash"),
    )
    .await;
    for (id, client_id, content, skill) in [
        (3, "a", "first queued", "batch-one"),
        (4, "b", "second queued", "batch-two"),
    ] {
        let mut prompt = json!({"type":"queue_prompt","id":id,"client_id":client_id,"content":content,"mode":mode});
        if !text_then_image {
            prompt["active_skill"] = json!(skill);
        } else if client_id == "b" {
            prompt["content"] = json!("");
        }
        if mode == "queue" || (text_then_image && client_id == "b") {
            prompt["images"] = json!([[
                "image/png",
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+XWZkAAAAASUVORK5CYII="
            ]]);
        }
        send(&mut writer, prompt).await;
        until(
            &mut reader,
            |e| matches!(e, ServerEvent::Ack { id: n } if *n == id),
        )
        .await;
    }
    let session_id = server
        .handles
        .sessions
        .snapshot()
        .await
        .keys()
        .next()
        .unwrap()
        .clone();
    let (peer_reader, mut peer_writer) = crate::transport::Stream::connect(&socket)
        .await
        .unwrap()
        .into_split();
    let mut peer_reader = BufReader::new(peer_reader);
    send(
        &mut peer_writer,
        json!({"type":"subscribe","id":10,"target_session_id":session_id}),
    )
    .await;
    until(&mut peer_reader, |e| {
        matches!(e, ServerEvent::Done { id: 10 })
    })
    .await;
    send(
        &mut peer_writer,
        json!({"type":"interrupt_queued_prompts","id":5,"ids":["a","b"]}),
    )
    .await;
    for (expected_id, expected_content) in [
        ("a", "first queued"),
        ("b", if text_then_image { "" } else { "second queued" }),
    ] {
        until(&mut peer_reader, |event| match event {
            ServerEvent::SoftInterruptInjected {
                client_ids,
                content,
                author,
                display_role,
                point,
                ..
            } if point == "turn_start" && client_ids == &[expected_id] => {
                assert_eq!(content, expected_content);
                assert_eq!(
                    author, &None,
                    "legacy user input must not be attributed to automation"
                );
                assert_ne!(display_role.as_deref(), Some("system"));
                true
            }
            _ => false,
        })
        .await;
        if mode == "queue" {
            until(&mut peer_reader, |event| match event {
                ServerEvent::UserImageIds {
                    original_content, ..
                } => {
                    assert_eq!(original_content, expected_content);
                    true
                }
                ServerEvent::SoftInterruptInjected { .. } => panic!("photo left its prompt"),
                _ => false,
            })
            .await;
        }
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while provider.calls.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("batch turn was not started promptly");
    let messages = provider.messages.lock().unwrap().clone();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(
        messages[1]
            .iter()
            .any(|message| message.contains("first queued"))
    );
    assert!(
        !messages[1]
            .iter()
            .any(|message| message.contains("Automation") && message.contains("first queued")),
        "legacy human text was decorated as automation: {messages:?}"
    );
    let journal = crate::session::Session::load(&session_id).unwrap();
    if text_then_image {
        let items: Vec<_> = journal
            .iter_messages()
            .filter(|m| m.id.starts_with("queued:"))
            .collect();
        assert_eq!(
            items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            [r#"queued:["a"]"#, r#"queued:["b"]"#]
        );
        assert!(items[0].content.iter().any(
            |b| matches!(b, ContentBlock::Text { text, .. } if text.contains("first queued"))
        ));
        assert!(
            !items[0]
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::Image { .. }))
        );
        assert!(items[1].content.iter().any(
            |b| matches!(b, ContentBlock::Image { media_type, .. } if media_type == "image/png")
        ));
        assert_eq!(provider.images.lock().unwrap()[1].len(), 1);
    } else {
        assert_eq!(journal.pinned_skill(), Some("batch-two"));
        let contents: Vec<_> = journal
            .iter_messages()
            .map(|message| (message.display_role, format!("{:?}", message.content)))
            .collect();
        let first = contents
            .iter()
            .position(|(role, text)| {
                *role == Some(crate::session::StoredDisplayRole::System)
                    && text.contains("First skill instructions")
            })
            .unwrap();
        assert!(
            contents[first + 1].1.contains("first queued"),
            "{contents:?}"
        );
        assert!(
            contents[first + 2].0 == Some(crate::session::StoredDisplayRole::System)
                && contents[first + 2].1.contains("Second skill instructions"),
            "{contents:?}"
        );
        assert!(
            contents[first + 3].1.contains("second queued"),
            "{contents:?}"
        );
    }
    // The second client can click Send all after the first delivery has already
    // been committed. A stale click must acknowledge the snapshot, not retry it.
    send(
        &mut peer_writer,
        json!({"type":"interrupt_queued_prompts","id":11,"ids":["a","b"]}),
    )
    .await;
    until(&mut peer_reader, |event| match event {
        ServerEvent::Error {
            id: 11, message, ..
        } => panic!("committed batch rejected: {message}"),
        ServerEvent::SoftInterruptInjected {
            point, client_ids, ..
        } => point == "already_delivered" && client_ids == &["a", "b"],
        _ => false,
    })
    .await;
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    send(
        &mut peer_writer,
        json!({"type":"interrupt_queued_prompts","id":12,"ids":["unknown"]}),
    )
    .await;
    until(&mut peer_reader, |event| {
        matches!(event, ServerEvent::Error { id: 12, .. })
    })
    .await;
    drop(writer);
    drop(reader);
    drop(peer_writer);
    drop(peer_reader);
    runtime.shutdown().await;
    handle.await.unwrap();
}

/// A Stop writes a session fence. A later queue drain must refuse admission
/// before it claims a preserved user prompt, so the prompt survives until an
/// explicit send and then runs exactly once.
#[cfg(unix)]
#[tokio::test]
async fn stop_fence_keeps_a_queued_prompt_until_an_explicit_send() {
    release_edit_after_yield(EditRelease::Stop).await;
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_a_held_edit_after_yield_delivers_the_original_prompt_once() {
    release_edit_after_yield(EditRelease::Cancel).await;
}

#[cfg(unix)]
#[tokio::test]
async fn disconnecting_an_editor_releases_the_prompt_to_an_idle_peer() {
    release_edit_after_yield(EditRelease::Disconnect).await;
}

#[cfg(unix)]
#[tokio::test]
async fn stopped_peer_sees_a_disconnected_edit_release_without_polling_or_delivery() {
    release_edit_after_yield(EditRelease::StopAndDisconnect).await;
}

#[cfg(unix)]
#[tokio::test]
async fn sole_editor_reconnects_after_yield_and_delivers_once() {
    release_edit_after_yield(EditRelease::Reconnect).await;
}

#[cfg(unix)]
#[tokio::test]
async fn an_idle_queue_send_recovers_from_failure_without_replaying_the_backlog() {
    release_edit_after_yield(EditRelease::RetryAfterFailure).await;
}

#[cfg(unix)]
enum EditRelease {
    Reconnect,
    RetryAfterFailure,
    Stop,
    StopAndDisconnect,
    Cancel,
    Disconnect,
}

#[cfg(unix)]
async fn release_edit_after_yield(release: EditRelease) {
    let stopped = matches!(release, EditRelease::Stop | EditRelease::StopAndDisconnect);
    use serde_json::json;

    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    std::fs::write(
        home._home.path().join("config.toml"),
        "[skill_suggestions]\nenabled = false\n",
    )
    .unwrap();
    crate::config::Config::invalidate_cache();
    let provider = TerminalSocketProvider::default();
    let retry = matches!(release, EditRelease::RetryAfterFailure);
    provider.reject_first.store(retry, Ordering::SeqCst);
    let socket = home._runtime.path().join("stop-queue.sock");
    let server = crate::server::Server::new_with_paths(
        Arc::new(provider.clone()),
        socket.clone(),
        home._runtime.path().join("stop-queue-debug.sock"),
    );
    let runtime = server.runtime();
    let handle = runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());
    let (reader, mut writer) = crate::transport::Stream::connect(&socket)
        .await
        .unwrap()
        .into_split();
    let mut reader = BufReader::new(reader);

    send_request(
        &mut writer,
        json!({"type":"subscribe","id":1,"working_dir":home._home.path()}),
    )
    .await;
    until_socket_event(&mut reader, |e| matches!(e, ServerEvent::Done { id: 1 })).await;
    let session_id = server
        .handles
        .sessions
        .snapshot()
        .await
        .keys()
        .next()
        .unwrap()
        .clone();

    send_request(
        &mut writer,
        json!({"type":"message","id":2,"content":"busy"}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), provider.first_started.notified())
        .await
        .unwrap();
    send_request(
        &mut writer,
        json!({"type":"queue_prompt","id":3,"client_id":"q","content":"queued follow-up","mode":"queue"}),
    )
    .await;
    until_socket_event(&mut reader, |e| matches!(e, ServerEvent::Ack { id: 3 })).await;
    send_request(
        &mut writer,
        json!({"type":"set_queued_prompt_editing","id":4,"client_id":"q","prompt_id":"q","editing":true}),
    )
    .await;
    until_socket_event(&mut reader, |e| matches!(e, ServerEvent::Ack { id: 4 })).await;
    provider.finish_first.notify_one();
    if retry {
        until_socket_event(&mut reader, |e| matches!(e, ServerEvent::Error { .. })).await;
    } else {
        until_socket_event(&mut reader, |e| matches!(e, ServerEvent::Done { id: 2 })).await;
    }
    // Let the finished turn publish its outcome and release its reservation;
    // the next dispatch must read "yielded", not a cancellation race.
    tokio::time::timeout(Duration::from_secs(2), async {
        while crate::turn_cancel_registry::has_active_turn(&session_id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the completed turn must release its reservation");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        1,
        "the held prompt must not run with the turn"
    );

    if stopped {
        send_request(&mut writer, json!({"type":"cancel","id":5})).await;
        until_socket_event(&mut reader, |e| matches!(e, ServerEvent::Interrupted)).await;
        assert!(
            crate::turn_activity::session_is_stopped(&session_id),
            "Stop must fence the session"
        );
    }
    if matches!(
        release,
        EditRelease::Disconnect | EditRelease::StopAndDisconnect | EditRelease::Reconnect
    ) {
        let reconnect = matches!(release, EditRelease::Reconnect);
        if reconnect {
            drop((reader, writer));
            tokio::time::timeout(Duration::from_secs(2), async {
                while !server.handles.client_connections.read().await.is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("editor did not disconnect");
        }
        let (peer, mut tx) = crate::transport::Stream::connect(&socket)
            .await
            .unwrap()
            .into_split();
        let mut rx = BufReader::new(peer);
        send_request(
            &mut tx,
            json!({"type":"subscribe","id":10,"target_session_id":session_id}),
        )
        .await;
        until_socket_event(&mut rx, |e| matches!(e, ServerEvent::Done { id: 10 })).await;
        reader = rx;
        writer = tx;
        if !reconnect {
            until_socket_event(&mut reader, |event| {
                matches!(event, ServerEvent::QueuedPrompts { id: 0, prompts }
                    if prompts.len() == 1 && prompts[0].client_id == "q" && !prompts[0].editing)
            })
            .await;
        }
    } else {
        send_request(
        &mut writer,
        json!({"type":"set_queued_prompt_editing","id":6,"client_id":"q","prompt_id":"q","editing":false}),
    )
    .await;
        until_socket_event(&mut reader, |e| matches!(e, ServerEvent::Ack { id: 6 })).await;
    }
    if retry {
        // Android submits even its idle messages via QueuePrompt.
        send_request(&mut writer, json!({"type":"queue_prompt","id":7,"client_id":"retry","content":"explicit retry","mode":"queue"})).await;
        until_socket_event(&mut reader, |e| matches!(e, ServerEvent::Ack { id: 7 })).await;
        until_socket_event(&mut reader, |e| matches!(e, ServerEvent::Done { id: 0 })).await;
        let messages = provider.messages.lock().unwrap().clone();
        assert!(
            messages[1]
                .iter()
                .any(|text| text.contains("explicit retry"))
        );
        assert!(
            !messages[1]
                .iter()
                .any(|text| text.contains("queued follow-up"))
        );
        // After the retry succeeds, normal delivery resumes.
    }
    if !stopped {
        until_socket_event(&mut reader, |e| matches!(e, ServerEvent::Done { id: 0 })).await;
        let messages = provider.messages.lock().unwrap().clone();
        assert_eq!(messages.len(), if retry { 3 } else { 2 }, "{messages:?}");
        assert!(
            messages
                .last()
                .unwrap()
                .iter()
                .any(|text| text.contains("queued follow-up"))
        );
        drop(writer);
        drop(reader);
        runtime.shutdown().await;
        handle.await.unwrap();
        return;
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(600), async {
            while provider.calls.load(Ordering::SeqCst) == 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_err(),
        "a stopped session must not spend a provider call on a preserved queued prompt"
    );

    send_request(&mut writer, json!({"type":"get_queued_prompts","id":7})).await;
    let mut prompts = Vec::new();
    until_socket_event(&mut reader, |event| match event {
        ServerEvent::QueuedPrompts {
            id: 7,
            prompts: queued,
        } => {
            prompts = queued.clone();
            true
        }
        _ => false,
    })
    .await;
    assert_eq!(
        prompts.len(),
        1,
        "the queued prompt must survive the Stop: {prompts:?}"
    );
    assert_eq!(prompts[0].content, "queued follow-up");

    // Explicit Send lifts the fence and runs first; only then may the preserved
    // prompt follow in its own turn, exactly once.
    send_request(
        &mut writer,
        json!({"type":"message","id":8,"content":"after stop"}),
    )
    .await;
    until_socket_event(&mut reader, |e| matches!(e, ServerEvent::Done { id: 8 })).await;
    assert!(
        !crate::turn_activity::session_is_stopped(&session_id),
        "explicit Send must lift the fence"
    );

    until_socket_event(&mut reader, |event| {
        matches!(event, ServerEvent::Done { id: 0 })
    })
    .await;
    send_request(&mut writer, json!({"type":"get_queued_prompts","id":9})).await;
    until_socket_event(&mut reader, |event| match event {
        ServerEvent::QueuedPrompts { id: 9, prompts } => {
            assert!(
                prompts.is_empty(),
                "delivered prompt remained queued: {prompts:?}"
            );
            true
        }
        _ => false,
    })
    .await;
    let messages = provider.messages.lock().unwrap().clone();
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert!(
        messages[1].iter().any(|text| text.contains("after stop"))
            && !messages[1]
                .iter()
                .any(|text| text.contains("queued follow-up")),
        "the explicit send must own its own turn: {messages:?}"
    );
    assert!(
        messages[2]
            .iter()
            .any(|text| text.contains("queued follow-up")),
        "{messages:?}"
    );

    drop(writer);
    drop(reader);
    runtime.shutdown().await;
    handle.await.unwrap();
}
