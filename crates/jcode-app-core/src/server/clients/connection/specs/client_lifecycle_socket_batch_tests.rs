use super::*;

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
    until(&mut peer_reader, |e| matches!(e, ServerEvent::SoftInterruptInjected { client_ids, .. } if client_ids == &["a", "b"])).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while provider.calls.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("batch turn was not started promptly");
    let messages = provider.messages.lock().unwrap().clone();
    assert_eq!(messages.len(), 2, "{messages:?}");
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
