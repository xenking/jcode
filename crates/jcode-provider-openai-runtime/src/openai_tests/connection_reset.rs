use super::*;

#[tokio::test]
async fn keepalive_reset_marks_only_the_next_fresh_websocket() {
    keepalive_reset_case(false, false).await;
}

#[tokio::test]
async fn keepalive_reset_does_not_cross_session_rebind() {
    keepalive_reset_case(true, false).await;
}

#[tokio::test]
async fn keepalive_reset_is_not_reported_after_failed_request() {
    keepalive_reset_case(false, true).await;
}

async fn keepalive_reset_case(rebind: bool, fail: bool) {
    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _test_session = EnvVarGuard::set("JCODE_TEST_SESSION", "1");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _base = EnvVarGuard::set("JCODE_OPENAI_API_BASE", &format!("http://{addr}/v1"));
    let _transport = EnvVarGuard::set("JCODE_OPENAI_TRANSPORT", "websocket");
    let _prewarm = EnvVarGuard::set("JCODE_OPENAI_PREWARM", "0");
    let _key = EnvVarGuard::set("JCODE_OPENAI_PROMPT_CACHE_KEY", "reset-fixture");
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let first = prefix_test_request(&mut ws).await;
        prefix_test_response(&mut ws, "first").await;
        while let Some(frame) = ws.next().await {
            if matches!(frame, Ok(WsMessage::Ping(_))) {
                ws.send(WsMessage::Close(Some(
                    tokio_tungstenite::tungstenite::protocol::CloseFrame {
                        code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Restart,
                        reason: "synthetic restart".into(),
                    },
                )))
                .await
                .unwrap();
                break;
            }
        }
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let second = prefix_test_request(&mut ws).await;
        assert!(second.get("previous_response_id").is_none());
        assert_eq!(second["input"][0], first["input"][0]);
        if fail {
            ws.send(WsMessage::Text(
                serde_json::json!({"type":"response.failed","response":{"status":"failed","error":{"type":"invalid_request_error","message":"Invalid tool schema."}}}).to_string(),
            )).await.unwrap();
            let (tcp, _) = listener.accept().await.unwrap();
            ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        } else {
            prefix_test_response(&mut ws, "second").await;
        }
        let third = prefix_test_request(&mut ws).await;
        if fail {
            assert!(third.get("previous_response_id").is_none());
            assert_eq!(third["input"][0], first["input"][0]);
        } else {
            assert_eq!(third["previous_response_id"], "second");
        }
        prefix_test_response(&mut ws, "third").await;
    });
    let provider = prefix_test_provider().await;
    tokio::time::timeout(Duration::from_secs(10), async {
        let messages = [ChatMessage::user("stable synthetic history")];
        let mut first = provider
            .complete(&messages, &[], "prefix fixture", None)
            .await
            .unwrap();
        while let Some(event) = first.next().await {
            assert!(!matches!(event.unwrap(), StreamEvent::WebSocketReconnected));
        }
        let connected_at = {
            let mut guard = provider.persistent_ws.lock().await;
            let state = guard.as_mut().unwrap();
            state.last_activity_at = Instant::now()
                - Duration::from_secs(WEBSOCKET_PERSISTENT_HEALTHCHECK_IDLE_SECS + 1);
            state.connected_at
        };
        let keepalive = spawn_persistent_ws_keepalive_with_interval(
            Arc::downgrade(&provider.persistent_ws),
            Arc::clone(&provider.ws_reconnect),
            connected_at,
            provider.model(),
            Duration::from_millis(1),
        );
        keepalive.await.unwrap();
        if rebind {
            provider.set_session_id("other-synthetic-session");
        }
        let messages = [
            ChatMessage::user("stable synthetic history"),
            ChatMessage::user("next"),
        ];
        let mut second = provider
            .complete(&messages, &[], "prefix fixture", None)
            .await
            .unwrap();
        let mut reconnected = false;
        let mut saw_error = false;
        while let Some(event) = second.next().await {
            match event.unwrap() {
                StreamEvent::WebSocketReconnected => reconnected = true,
                StreamEvent::Error { .. } => saw_error = true,
                _ => {}
            }
        }
        assert_eq!(saw_error, fail);
        assert_eq!(
            reconnected,
            !rebind && !fail,
            "reconnect context must stay with the original session"
        );
        let messages = [
            ChatMessage::user("stable synthetic history"),
            ChatMessage::user("next"),
            ChatMessage::user("later"),
        ];
        let mut third = provider
            .complete(&messages, &[], "prefix fixture", None)
            .await
            .unwrap();
        while let Some(event) = third.next().await {
            assert!(!matches!(event.unwrap(), StreamEvent::WebSocketReconnected));
        }
    })
    .await
    .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn replacement_provider_does_not_inherit_live_websocket_chain() {
    use serde_json::json;

    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _test_session = EnvVarGuard::set("JCODE_TEST_SESSION", "1");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _base = EnvVarGuard::set("JCODE_OPENAI_API_BASE", &format!("http://{addr}/v1"));
    let _transport = EnvVarGuard::set("JCODE_OPENAI_TRANSPORT", "websocket");
    let _prewarm = EnvVarGuard::set("JCODE_OPENAI_PREWARM", "0");
    let _key = EnvVarGuard::set("JCODE_OPENAI_PROMPT_CACHE_KEY", "replacement-fixture");

    let user = ChatMessage::user(&"synthetic history ".repeat(128));
    let replay = [user.clone(), ChatMessage::assistant_text("resp_fixture")];
    let expected_input = build_responses_input(&replay);
    let mut server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut old = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let first = prefix_test_request(&mut old).await;
        assert!(
            try_freeze_response_transports().is_none(),
            "active stream must block cutover"
        );
        assert!(first.get("previous_response_id").is_none());
        let mut output = expected_input[1].clone();
        output["id"] = json!("msg_fixture");
        output["status"] = json!("completed");
        for event in [
            json!({"type":"response.created","response":{"id":"resp_fixture"}}),
            json!({"type":"response.output_text.delta","delta":"resp_fixture"}),
            json!({"type":"response.completed","response":{"id":"resp_fixture","status":"completed","output":[output]}}),
        ] {
            old.send(WsMessage::Text(event.to_string())).await.unwrap();
        }
        prefix_test_expect_disconnect(&mut old).await;
        let (tcp, _) = listener.accept().await.unwrap();
        let mut replacement = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let request = prefix_test_request(&mut replacement).await;
        assert!(request.get("previous_response_id").is_none());
        assert_eq!(request["prompt_cache_key"], first["prompt_cache_key"]);
        assert_eq!(request["input"], json!(expected_input));
        prefix_test_response(&mut replacement, "resp_replacement").await;
    });
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        let old = prefix_test_provider().await;
        let mut slots = vec![Arc::downgrade(&old.persistent_ws)];
        assert_eq!(response_socket_retry_after(&mut slots), None);
        prefix_test_complete(&old, &[user], "resp_fixture", PrefixTurn::Initial).await;
        assert!(response_socket_retry_after(&mut slots).is_some());
        assert!(live_response_socket_retry_after().is_some());
        let mut guard = old.persistent_ws.lock().await;
        assert_eq!(
            response_socket_retry_after(&mut slots),
            Some(Duration::from_secs(1))
        );
        guard.as_mut().unwrap().connected_at =
            Instant::now() - Duration::from_secs(WEBSOCKET_PERSISTENT_MAX_AGE_SECS);
        drop(guard);
        assert_eq!(
            response_socket_retry_after(&mut slots),
            Some(Duration::from_secs(1))
        );
        drop(old);
        assert_eq!(response_socket_retry_after(&mut slots), None);
        let parent = prefix_test_provider().await;
        let replacement = parent.fork();
        let mut events = replacement
            .complete(&replay, &[], "prefix fixture", None)
            .await
            .unwrap();
        let mut text = String::new();
        while let Some(event) = events.next().await {
            match event.expect("valid completion event") {
                StreamEvent::TextDelta(delta) => text.push_str(&delta),
                StreamEvent::Error { message, .. } => panic!("completion failed: {message}"),
                _ => {}
            }
        }
        assert_eq!(text, "resp_replacement");
        let registry = LIVE_RESPONSE_SOCKETS
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        assert!(
            registry.iter().filter_map(Weak::upgrade).any(|slot| {
                slot.try_lock().ok().is_some_and(|guard| {
                    guard
                        .as_ref()
                        .is_some_and(|state| state.last_response_id == "resp_replacement")
                })
            }),
            "fork socket was not registered"
        );
    })
    .await;
    if result.is_err() {
        server.abort();
    }
    (&mut server).await.expect("replacement wire assertions");
    result.expect("loopback completions");
}
