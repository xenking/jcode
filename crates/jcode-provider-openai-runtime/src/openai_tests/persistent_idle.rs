#[derive(Clone, Copy)]
enum IdlePeer {
    Healthy,
    Closed,
    Silent,
}

#[tokio::test]
async fn persistent_ws_long_tool_wait_reuses_healthy_socket() {
    check_persistent_ws_long_tool_wait(IdlePeer::Healthy).await;
}

#[tokio::test]
async fn persistent_ws_long_tool_wait_reconnects_closed_socket() {
    check_persistent_ws_long_tool_wait(IdlePeer::Closed).await;
}

#[tokio::test]
async fn persistent_ws_long_tool_wait_reconnects_unresponsive_socket() {
    check_persistent_ws_long_tool_wait(IdlePeer::Silent).await;
}

async fn check_persistent_ws_long_tool_wait(peer: IdlePeer) {
    use serde_json::json;
    use tokio::io::AsyncReadExt;

    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _test = EnvVarGuard::set("JCODE_TEST_SESSION", "1");
    let _prewarm = EnvVarGuard::set("JCODE_OPENAI_PREWARM", "0");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _base = EnvVarGuard::set("JCODE_OPENAI_API_BASE", &format!("http://{addr}/v1"));
    let provider = prefix_test_provider().await;

    let first = ChatMessage::user("start the tool");
    let history = [
        first.clone(),
        assistant_tool_use("call_idle", "read", json!({})),
        ChatMessage::tool_result("call_idle", "finished", false),
    ];
    let full_input = build_responses_input(&history);
    let mut server = tokio::spawn(async move {
        let tcp = prefix_test_accept(&listener).await;
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let request = prefix_test_request(&mut socket).await;
        assert_eq!(request["type"], "response.create");
        assert_eq!(request["input"], json!(&full_input[..1]));
        let tool_call = &full_input[1];
        for event in [
            json!({"type":"response.created","response":{"id":"resp_tool"}}),
            json!({"type":"response.output_text.delta","delta":"resp_tool"}),
            json!({"type":"response.output_item.done","item":tool_call}),
            json!({"type":"response.completed","response":{"id":"resp_tool","status":"completed","output":[tool_call]}}),
        ] {
            socket
                .send(WsMessage::Text(event.to_string()))
                .await
                .unwrap();
        }

        if matches!(peer, IdlePeer::Closed) {
            socket.close(None).await.unwrap();
        } else {
            let frame = socket.next().await;
            let Some(Ok(WsMessage::Ping(payload))) = frame else {
                panic!(
                    "expected healthcheck ping on original socket before any request, got {frame:?}"
                );
            };
            if matches!(peer, IdlePeer::Healthy) {
                socket.send(WsMessage::Pong(payload)).await.unwrap();
            } else {
                // Reading the raw TCP stream avoids flushing tungstenite's queued pong.
                let mut extra = [0];
                match socket.get_mut().read(&mut extra).await {
                    Ok(0) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {}
                    other => {
                        panic!("client sent data instead of dropping the silent socket: {other:?}")
                    }
                }
            }
        }

        if matches!(peer, IdlePeer::Healthy) {
            let continuation = prefix_test_request(&mut socket).await;
            assert_eq!(continuation["type"], "response.create");
            assert_eq!(continuation["previous_response_id"], "resp_tool");
            assert_eq!(continuation["input"], json!(&full_input[2..]));
            prefix_test_response(&mut socket, "resp_done").await;
        } else {
            let tcp = prefix_test_accept(&listener).await;
            let mut fresh = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let request = prefix_test_request(&mut fresh).await;
            assert_eq!(request["type"], "response.create");
            assert!(request.get("previous_response_id").is_none());
            assert_eq!(request["input"], json!(full_input));
            prefix_test_response(&mut fresh, "resp_done").await;
        }
    });
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        prefix_test_complete(&provider, &[first], "resp_tool", PrefixTurn::Initial).await;
        {
            let mut slot = provider.persistent_ws.lock().await;
            let state = slot.as_mut().unwrap();
            let idle_since = Instant::now() - Duration::from_secs(680);
            state.last_response_completed_at = idle_since;
            state.last_activity_at = idle_since;
        }
        prefix_test_complete(&provider, &history, "resp_done", PrefixTurn::Loopback).await;
    })
    .await;
    if outcome.is_err() {
        server.abort();
    }
    if let Err(error) = (&mut server).await {
        assert!(!error.is_panic(), "loopback wire assertion failed: {error}");
    }
    outcome.expect("loopback requests did not finish");
}
