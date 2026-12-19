// Exercise the public completion stream against a deterministic loopback server.
// No persistent state is fabricated: every cursor/hash is learned from a response.
use jcode_message_types::cache::{CacheObservation, WebSocketReset, WireInput};

type PrefixTestSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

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

// A cold model catalog may be fetched before the Responses handshake.
async fn prefix_test_accept(listener: &tokio::net::TcpListener) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;
    loop {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut head = [0; 32];
        let n = tcp.peek(&mut head).await.unwrap();
        if !head[..n].starts_with(b"GET /v1/models ") {
            return tcp;
        }
        tcp.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"data\":[]}").await.unwrap();
    }
}

async fn prefix_test_request(socket: &mut PrefixTestSocket) -> Value {
    serde_json::from_str(&prefix_test_frame(socket).await).expect("request JSON")
}

async fn prefix_test_frame(socket: &mut PrefixTestSocket) -> String {
    loop {
        match socket
            .next()
            .await
            .expect("request frame")
            .expect("valid frame")
        {
            WsMessage::Text(text) => return text.to_string(),
            WsMessage::Ping(payload) => socket.send(WsMessage::Pong(payload)).await.unwrap(),
            other => panic!("expected response.create, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn codex_parity_verified_empty_delta_then_compaction() {
    assert_codex_parity_verified_empty_delta(false).await;
}

#[tokio::test]
async fn codex_parity_verified_empty_delta_and_stale_full_replay() {
    assert_codex_parity_verified_empty_delta(true).await;
}

async fn assert_codex_parity_verified_empty_delta(stale: bool) {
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
    let _key = EnvVarGuard::set("JCODE_OPENAI_PROMPT_CACHE_KEY", "parity-fixture-key");

    let user = ChatMessage::user(&"synthetic history ".repeat(128));
    let replay = [user.clone(), ChatMessage::assistant_text("resp_fixture")];
    let full_input = build_responses_input(&replay);
    let compacted = [ChatMessage {
        role: Role::User,
        content: vec![ContentBlock::OpenAICompaction {
            encrypted_content: "opaque-compaction-fixture".into(),
        }]
        .into(),
        timestamp: None,
        tool_duration_ms: None,
    }];
    let mut server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut original = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let first = prefix_test_request(&mut original).await;
        assert_eq!(first["input"], json!(&full_input[..1]));
        assert_eq!(first["prompt_cache_key"], "parity-fixture-key");
        assert_eq!(first["service_tier"], "fast");
        let mut output = full_input[1].clone();
        output["id"] = json!("msg_fixture");
        output["status"] = json!("completed");
        for event in [
            json!({"type":"response.created","response":{"id":"resp_fixture"}}),
            json!({"type":"response.output_text.delta","delta":"resp_fixture"}),
            json!({"type":"response.completed","response":{"id":"resp_fixture","status":"completed","output":[output]}}),
        ] {
            original
                .send(WsMessage::Text(event.to_string()))
                .await
                .unwrap();
        }

        // Codex prepare_websocket_request uses allow_empty_delta=true. The
        // logical input is exactly the previous input plus its completed output.
        let delta = prefix_test_frame(&mut original).await;
        let mut expected = first.clone();
        expected["input"] = json!([]);
        expected["previous_response_id"] = json!("resp_fixture");
        expected["prompt_cache_options"]["comparison_response_id"] = json!("resp_fixture");
        assert_eq!(delta, expected.to_string(), "actual continuation bytes");
        let mut full = first.clone();
        full["input"] = json!(full_input);
        let full = full.to_string();
        assert!(delta.len() + 2_048 < full.len());

        if stale {
            let rejected = json!({"type":"error","error":{
                "code":"previous_response_not_found", "message":"Previous response not found."
            }});
            original
                .send(WsMessage::Text(rejected.to_string()))
                .await
                .unwrap();
            prefix_test_expect_disconnect(&mut original).await;
            let (tcp, _) = listener.accept().await.unwrap();
            let mut fresh = tokio_tungstenite::accept_async(tcp).await.unwrap();
            assert_eq!(
                prefix_test_frame(&mut fresh).await,
                full,
                "fresh retry without stale ID"
            );
            prefix_test_response(&mut fresh, "resp_recovered").await;
        } else {
            prefix_test_response(&mut original, "resp_continued").await;
            prefix_test_expect_disconnect(&mut original).await;
            let (tcp, _) = listener.accept().await.unwrap();
            let mut fresh = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let mut expected = first;
            expected["input"] =
                json!([{"type":"compaction","encrypted_content":"opaque-compaction-fixture"}]);
            assert_eq!(
                prefix_test_frame(&mut fresh).await,
                expected.to_string(),
                "compaction starts a full request"
            );
            prefix_test_response(&mut fresh, "resp_compacted").await;
        }
    });
    let provider = prefix_test_provider().await;
    provider
        .set_speed_mode(jcode_provider_core::SpeedMode::Fast)
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        prefix_test_complete(&provider, &[user], "resp_fixture", PrefixTurn::Initial).await;
        if stale {
            prefix_test_complete(&provider, &replay, "resp_recovered", PrefixTurn::Loopback).await;
        } else {
            prefix_test_complete(&provider, &replay, "resp_continued", PrefixTurn::Loopback).await;
            prefix_test_complete(
                &provider,
                &compacted,
                "resp_compacted",
                PrefixTurn::Loopback,
            )
            .await;
        }
    })
    .await;
    if result.is_err() {
        server.abort();
    }
    // On failure, surface the server assertion before a client-side timeout.
    (&mut server).await.expect("Codex-parity wire assertions");
    result.expect("loopback completions");
}

async fn prefix_test_expect_disconnect(socket: &mut PrefixTestSocket) {
    while let Some(frame) = socket.next().await {
        match frame {
            Ok(WsMessage::Ping(data)) => socket.send(WsMessage::Pong(data)).await.unwrap(),
            Ok(WsMessage::Close(_)) | Err(_) => break,
            other => panic!("reused old response chain: {other:?}"),
        }
    }
}

async fn prefix_test_response(socket: &mut PrefixTestSocket, id: &str) {
    prefix_test_output(socket, id, None).await;
}

async fn prefix_test_output(socket: &mut PrefixTestSocket, id: &str, output: Option<&Value>) {
    use serde_json::json;

    for event in [
        json!({"type":"response.created","response":{"id":id}}),
        match output {
            Some(item) => json!({"type":"response.output_item.done","item":item}),
            None => json!({"type":"response.output_text.delta","delta":id}),
        },
        json!({"type":"response.completed","response":{"id":id,"status":"completed","output":output.as_slice()}}),
    ] {
        socket
            .send(WsMessage::Text(event.to_string()))
            .await
            .unwrap();
    }
}

enum PrefixTurn<'a> {
    Initial,
    // The loopback peer checks the actual socket reuse, response ID and payload.
    Loopback,
    Append(&'a WireInput),
    Changed {
        previous: &'a WireInput,
        index: usize,
    },
}

async fn prefix_test_stream(
    provider: &OpenAIProvider,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    turn: PrefixTurn<'_>,
) -> (String, WireInput) {
    use jcode_provider_core::fingerprint::stable_hash_json;

    let mut events = provider
        .complete(messages, tools, "prefix fixture", None)
        .await
        .unwrap();
    let mut text = String::new();
    let mut finished = false;
    let mut wire = None;
    let mut connections = Vec::new();
    let mut resets = Vec::new();
    while let Some(event) = events.next().await {
        match event.expect("valid completion event") {
            StreamEvent::CacheObservation(CacheObservation::Input(input)) => {
                assert!(wire.replace(input).is_none(), "duplicate wire input");
            }
            StreamEvent::CacheObservation(CacheObservation::WebSocketReset(reason)) => {
                resets.push(reason);
            }
            StreamEvent::ConnectionType { connection } => connections.push(connection),
            StreamEvent::TextDelta(delta) => text.push_str(&delta),
            StreamEvent::MessageEnd { .. } => finished = true,
            StreamEvent::Error { message, .. } => panic!("completion failed: {message}"),
            _ => {}
        }
    }
    assert!(finished);
    let wire = wire.expect("full normalized wire input");
    let instructions = if provider.model() == "gpt-6.3-astra" {
        "" // Astra moves the instructions to a developer item.
    } else {
        "prefix fixture"
    };
    assert_eq!(wire.system, Some(stable_hash_json(instructions)));
    assert_eq!(wire.tools, Some(stable_hash_json(&build_tools(tools))));
    match turn {
        PrefixTurn::Loopback => assert!(!connections.is_empty(), "missing connection event"),
        PrefixTurn::Initial => {
            assert_eq!(connections, ["websocket/persistent-fresh"]);
            assert!(resets.is_empty(), "unexpected initial reset: {resets:?}");
        }
        PrefixTurn::Append(previous) => {
            assert_eq!(connections, ["websocket/persistent-reuse"]);
            assert!(resets.is_empty(), "unexpected append reset: {resets:?}");
            // The observation covers the full request, not just the delta sent
            // over the socket with previous_response_id.
            assert!(wire.items.len() > previous.items.len());
            assert!(wire.items.starts_with(&previous.items));
        }
        PrefixTurn::Changed { previous, index } => {
            assert_eq!(connections, ["websocket/persistent-fresh"]);
            assert_eq!(resets, [WebSocketReset::PrefixChanged]);
            assert_eq!(&wire.items[..index], &previous.items[..index]);
            assert_ne!(wire.items[index], previous.items[index]);
        }
    }
    (text, wire)
}

async fn prefix_test_complete(
    provider: &OpenAIProvider,
    messages: &[ChatMessage],
    id: &str,
    turn: PrefixTurn<'_>,
) -> WireInput {
    let (text, wire) = prefix_test_stream(provider, messages, &[], turn).await;
    assert_eq!(text, id);
    let guard = provider.persistent_ws.lock().await;
    let state = guard.as_ref().expect("completed response retained");
    let input = prefix_fixture_input(&provider.model(), messages);
    assert_eq!(state.last_response_id, id);
    assert_eq!(state.last_input_item_count, input.len());
    assert_eq!(
        state.last_input_item_hashes,
        persistent_ws_input_item_hashes(&input)
    );
    assert_eq!(wire.items, state.last_input_item_hashes);
    wire
}

fn prefix_fixture_input(model: &str, messages: &[ChatMessage]) -> Vec<Value> {
    let mut input = build_responses_input(messages);
    if model == "gpt-6.3-astra" {
        input.insert(
            0,
            serde_json::json!({"role":"developer", "content":"prefix fixture"}),
        );
    }
    input
}

async fn prefix_test_provider() -> OpenAIProvider {
    let credentials = prewarm_test_credentials();
    let scope = OpenAIProvider::catalog_scope_for(&credentials);
    let model = "gpt-5.6-sol";
    // Each loopback endpoint serves only Responses, not the model catalog.
    jcode_base::provider::populate_account_models_for_scope(
        &scope,
        vec![model.into(), "gpt-6.3-astra".into()],
    );
    let provider = OpenAIProvider::new(credentials.clone());
    *provider.credentials.write().await = credentials;
    provider.set_model(model).unwrap();
    provider.set_transport("websocket").unwrap();
    provider
}

#[tokio::test]
async fn websocket_reuses_chain_for_final_answer_after_whitespace_only_output() {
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
    let _key = EnvVarGuard::set("JCODE_OPENAI_PROMPT_CACHE_KEY", "empty-result-fixture");
    let prompt = "<system-reminder>The previous provider response was empty after tool results. Provide the final answer.</system-reminder>";

    let mut server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let first = prefix_test_request(&mut socket).await;
        assert_eq!(first["input"].as_array().unwrap().len(), 1);
        assert_eq!(first["prompt_cache_key"], "empty-result-fixture");
        let tool_call = json!({"type":"function_call","id":"fc_fixture","call_id":"call_fixture","name":"fixture","arguments":"{}","status":"completed"});
        for event in [
            json!({"type":"response.created","response":{"id":"resp_tool"}}),
            json!({"type":"response.output_item.done","item":tool_call}),
            json!({"type":"response.completed","response":{"id":"resp_tool","status":"completed","output":[]}}),
        ] {
            socket
                .send(WsMessage::Text(event.to_string()))
                .await
                .unwrap();
        }

        let tool_result = prefix_test_request(&mut socket).await;
        assert_eq!(tool_result["previous_response_id"], "resp_tool");
        assert_eq!(
            tool_result["input"],
            json!([{
                "type":"function_call_output", "call_id":"call_fixture", "output":"fixture result"
            }])
        );
        for event in [
            json!({"type":"response.created","response":{"id":"resp_blank"}}),
            json!({"type":"response.output_text.delta","delta":" \n\t"}),
            json!({"type":"response.output_item.done","item":{
                "type":"message","id":"msg_blank","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":" \n\t","annotations":[]}]
            }}),
            json!({"type":"response.completed","response":{"id":"resp_blank","status":"completed","output":[]}}),
        ] {
            socket
                .send(WsMessage::Text(event.to_string()))
                .await
                .unwrap();
        }

        let retry = loop {
            match socket.next().await {
                Some(Ok(WsMessage::Text(text))) => {
                    break serde_json::from_str::<Value>(&text).unwrap();
                }
                Some(Ok(WsMessage::Ping(data))) => {
                    socket.send(WsMessage::Pong(data)).await.unwrap()
                }
                other => {
                    panic!("required final-answer retry dropped the healthy socket: {other:?}")
                }
            }
        };
        assert_eq!(retry["previous_response_id"], "resp_blank");
        assert_eq!(
            retry["input"],
            json!([{
                "type":"message","role":"user","content":[{"type":"input_text","text":prompt}]
            }])
        );
        for field in ["instructions", "tools", "model", "prompt_cache_key"] {
            assert_eq!(retry[field], first[field], "{field}");
        }
        prefix_test_response(&mut socket, "resp_public_answer").await;
    });

    let provider = prefix_test_provider().await;
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        let mut messages = vec![ChatMessage::user(&"stable history ".repeat(128))];
        let mut response = provider
            .complete(&messages, &[], "prefix fixture", None)
            .await
            .unwrap();
        while let Some(event) = response.next().await {
            event.expect("tool call completion");
        }
        for (role, content) in [
            (
                Role::Assistant,
                ContentBlock::ToolUse {
                    id: "call_fixture".into(),
                    name: "fixture".into(),
                    input: json!({}),
                    thought_signature: None,
                },
            ),
            (
                Role::User,
                ContentBlock::ToolResult {
                    tool_use_id: "call_fixture".into(),
                    content: "fixture result".into(),
                    is_error: None,
                },
            ),
        ] {
            messages.push(ChatMessage {
                role,
                content: vec![content].into(),
                timestamp: None,
                tool_duration_ms: None,
            });
        }
        let mut response = provider
            .complete(&messages, &[], "prefix fixture", None)
            .await
            .unwrap();
        let mut text = String::new();
        while let Some(event) = response.next().await {
            if let StreamEvent::TextDelta(delta) = event.expect("blank completion") {
                text.push_str(&delta);
            }
        }
        assert_eq!(text, " \n\t");
        // The agent omits whitespace-only assistant messages from history.
        messages.push(ChatMessage::user(prompt));
        prefix_test_complete(
            &provider,
            &messages,
            "resp_public_answer",
            PrefixTurn::Initial,
        )
        .await;
    })
    .await;
    if result.is_err() && !server.is_finished() {
        server.abort();
    }
    (&mut server).await.expect("same-socket wire assertions");
    result.expect("loopback completions");
}

#[tokio::test]
async fn request_only_tail_replays_full_wire_input_and_reports_low_read() {
    use jcode_base::kv_cache_monitor::{
        KvCacheMonitor, MissReason, RequestRoute, RequestSignature,
    };
    use jcode_provider_core::fingerprint::capture_canonical_input;
    use serde_json::json;

    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _test_session = EnvVarGuard::set("JCODE_TEST_SESSION", "1");
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _base = EnvVarGuard::set("JCODE_OPENAI_API_BASE", &format!("http://{addr}/v1"));
    let _transport = EnvVarGuard::set("JCODE_OPENAI_TRANSPORT", "websocket");
    let _prewarm = EnvVarGuard::set("JCODE_OPENAI_PREWARM", "0");
    let _key = EnvVarGuard::set("JCODE_OPENAI_PROMPT_CACHE_KEY", "fixture-stable-key");
    let usages = [(142_275, 4_352), (142_566, 19_968)];
    let server = tokio::spawn(async move {
        let mut previous = None::<Value>;
        for (index, (total, cached)) in usages.into_iter().enumerate() {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp)
                .await
                .unwrap_or_else(|error| panic!("request {index}: {error}"));
            let request = prefix_test_request(&mut ws).await;
            assert_eq!(request["prompt_cache_key"], "fixture-stable-key");
            assert!(request.get("previous_response_id").is_none());
            let text = |s: &str| json!({"type":"input_text", "text":s});
            if let Some(old) = previous.as_ref() {
                let old_input = old["input"].as_array().unwrap();
                let new_input = request["input"].as_array().unwrap();
                let common = old_input
                    .iter()
                    .zip(new_input)
                    .take_while(|(a, b)| a == b)
                    .count();
                assert_eq!(common + 1, old_input.len());
                assert_eq!(new_input.len(), old_input.len() + 1);
                assert_eq!(old_input[common]["content"][0], text("one-shot nudge"));
                assert_eq!(new_input[common]["content"][0], text("next user"));
                for field in ["instructions", "tools", "model", "prompt_cache_key"] {
                    assert_eq!(old[field], request[field]);
                }
            }
            previous = Some(request);
            let id = format!("resp_tail_{index}");
            ws.send(WsMessage::Text(
                json!({
                    "type":"response.created", "response":{"id":id}
                })
                .to_string(),
            ))
            .await
            .unwrap();
            ws.send(WsMessage::Text(
                json!({
                    "type":"response.output_text.delta", "delta":"fixture reply"
                })
                .to_string(),
            ))
            .await
            .unwrap();
            ws.send(WsMessage::Text(json!({
                "type":"response.completed",
                "response":{"id":id, "status":"completed", "output":[],
                    "usage":{"input_tokens":total, "input_tokens_details":{"cached_tokens":cached}, "output_tokens":1}}
            }).to_string())).await.unwrap();
            if index == 0 {
                while let Some(frame) = ws.next().await {
                    match frame {
                        Ok(WsMessage::Ping(payload)) => {
                            ws.send(WsMessage::Pong(payload)).await.unwrap()
                        }
                        Ok(WsMessage::Close(_)) | Err(_) => break,
                        other => panic!("changed input must not continue the old chain: {other:?}"),
                    }
                }
            }
        }
    });

    let mut provider = prefix_test_provider().await;
    let mut monitor = KvCacheMonitor::new();
    let route = RequestRoute {
        provider: "openai-api".into(),
        model: provider.model(),
        ..RequestRoute::default()
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        for (index, (total, cached)) in usages.into_iter().enumerate() {
            if index == 1 {
                // Model a cold daemon's new provider instance, not a retained WS.
                provider = prefix_test_provider().await;
            }
            let mut messages = vec![ChatMessage::user("stable prior user")];
            if index == 0 {
                messages.push(ChatMessage::user("one-shot nudge").into_request_only());
            } else {
                messages.push(ChatMessage::user("next user"));
                messages.push(ChatMessage::user("new tail"));
            }
            monitor.begin_request(
                route.clone(),
                RequestSignature {
                    system_static_hash: 1,
                    tools_hash: 2,
                    message_count: index + 1,
                    message_hashes: vec![10; index + 1],
                    ..RequestSignature::default()
                },
            );
            let (events, canonical) = capture_canonical_input(provider.complete(
                &messages,
                &[],
                "stable instructions",
                None,
            ))
            .await;
            monitor.note_canonical_input(canonical.expect("captured Responses input"));
            let mut events = events.unwrap();
            let mut usage = None;
            while let Some(event) = events.next().await {
                if let StreamEvent::TokenUsage {
                    input_tokens,
                    cache_read_input_tokens,
                    ..
                } = event.unwrap()
                {
                    usage = input_tokens.zip(cache_read_input_tokens);
                }
            }
            let (input, read) = usage.expect("terminal usage");
            assert_eq!((input, read), (total, cached));
            let miss = monitor.finish_request_with_prefix(input, Some(input), Some(read));
            if index == 0 {
                assert!(miss.is_none());
            } else {
                let miss = miss.expect("large low read is still visible");
                assert_eq!(
                    (miss.reason, miss.missed_tokens),
                    (MissReason::LowRead, 122_307)
                );
                assert!(
                    miss.message().contains("[wire suffix changed]"),
                    "{}",
                    miss.message()
                );
            }
        }
        server.await.unwrap();
    })
    .await
    .expect("two isolated provider requests must finish");
}

async fn persistent_prefix_changed_output_case(had_real_output: bool) {
    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::TempDir::new().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _base = EnvVarGuard::set("JCODE_OPENAI_API_BASE", &format!("http://{addr}/v1"));
    let _transport = EnvVarGuard::set("JCODE_OPENAI_TRANSPORT", "websocket");
    let _prewarm = EnvVarGuard::set("JCODE_OPENAI_PREWARM", "0");

    let mut original: Vec<_> = (0..58)
        .map(|i| ChatMessage::user(&format!("history {i}")))
        .collect();
    original.push(assistant_tool_use(
        "call_prefix",
        "bash",
        serde_json::json!({"command":"ls"}),
    ));
    if had_real_output {
        original.push(ChatMessage::tool_result("call_prefix", "old output", false));
    }
    original.push(ChatMessage::user("prior tail"));
    let mut changed = original.clone();
    if had_real_output {
        changed[59] = ChatMessage::tool_result("call_prefix", "real output preserved", false);
    } else {
        // A late result removes the synthetic missing-output item, shifting
        // the prior tail and placing the real output before the old cursor.
        changed.push(ChatMessage::tool_result(
            "call_prefix",
            "real output preserved",
            false,
        ));
    }
    changed.push(ChatMessage::user("new tail one"));
    changed.push(ChatMessage::user("new tail two"));
    let original_input = build_responses_input(&original);
    let changed_input = build_responses_input(&changed);
    assert_eq!(original_input.len(), 61);
    assert_eq!(changed_input.len(), 63);
    assert_eq!(
        original_input
            .iter()
            .zip(&changed_input)
            .take_while(|(a, b)| a == b)
            .count(),
        59
    );
    let output_pos = function_call_output_pos(&changed_input, "call_prefix").unwrap();
    assert!(
        output_pos < original_input.len(),
        "real output must precede old cursor"
    );
    assert_eq!(
        function_call_outputs(&changed_input, "call_prefix"),
        vec!["real output preserved"]
    );

    let mut server = tokio::spawn(async move {
        let tcp = prefix_test_accept(&listener).await;
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let first = prefix_test_request(&mut socket).await;
        assert!(first.get("previous_response_id").is_none());
        assert_eq!(first["input"], serde_json::json!(original_input));
        prefix_test_response(&mut socket, "resp_prefix_old").await;
        // A fresh socket is essential. Reject any delta on the old chain even
        // if a retry would later succeed and hide the original regression.
        while let Some(frame) = socket.next().await {
            match frame {
                Ok(WsMessage::Ping(payload)) => {
                    socket.send(WsMessage::Pong(payload)).await.unwrap()
                }
                Ok(WsMessage::Close(_)) | Err(_) => break,
                other => panic!("changed prefix reused old socket: {other:?}"),
            }
        }
        let tcp = prefix_test_accept(&listener).await;
        let mut fresh = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let request = prefix_test_request(&mut fresh).await;
        assert_eq!(request["type"], "response.create");
        assert!(request.get("previous_response_id").is_none(), "{request}");
        assert_eq!(request["input"], serde_json::json!(changed_input));
        assert_eq!(
            request["input"][output_pos]["output"],
            "real output preserved"
        );
        prefix_test_response(&mut fresh, "resp_prefix_fresh").await;
    });
    let provider = prefix_test_provider().await;
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        let previous =
            prefix_test_complete(&provider, &original, "resp_prefix_old", PrefixTurn::Initial)
                .await;
        prefix_test_complete(
            &provider,
            &changed,
            "resp_prefix_fresh",
            PrefixTurn::Changed {
                previous: &previous,
                index: 59,
            },
        )
        .await;
        (&mut server)
            .await
            .expect("prefix loopback server assertions");
    })
    .await;
    if outcome.is_err() {
        server.abort();
        let result = server.await;
        assert!(
            !matches!(&result, Err(error) if error.is_panic()),
            "loopback server panicked: {result:?}"
        );
    }
    outcome.expect("changed-prefix completions and server must finish");
}

#[tokio::test]
async fn persistent_changed_options_replay_full_input() {
    let _lock = jcode_base::storage::lock_test_env();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _base = EnvVarGuard::set("JCODE_OPENAI_API_BASE", &format!("http://{addr}/v1"));
    let _transport = EnvVarGuard::set("JCODE_OPENAI_TRANSPORT", "websocket");
    let _prewarm = EnvVarGuard::set("JCODE_OPENAI_PREWARM", "0");
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut first = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let initial = prefix_test_request(&mut first).await;
        assert_eq!(initial["instructions"], "first settings");
        prefix_test_response(&mut first, "resp_old").await;
        while let Some(frame) = first.next().await {
            match frame {
                Ok(WsMessage::Ping(data)) => first.send(WsMessage::Pong(data)).await.unwrap(),
                Ok(WsMessage::Close(_)) | Err(_) => break,
                other => panic!("changed request options reused old chain: {other:?}"),
            }
        }
        let (tcp, _) = listener.accept().await.unwrap();
        let mut second = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let fresh = prefix_test_request(&mut second).await;
        assert!(fresh.get("previous_response_id").is_none());
        assert_eq!(fresh["instructions"], "changed settings");
        assert_eq!(fresh["input"].as_array().unwrap().len(), 2);
        prefix_test_response(&mut second, "resp_new").await;
    });
    let provider = prefix_test_provider().await;
    let mut messages = vec![ChatMessage::user("first")];
    for (system, expected) in [
        ("first settings", "resp_old"),
        ("changed settings", "resp_new"),
    ] {
        let mut stream = provider
            .complete(&messages, &[], system, None)
            .await
            .unwrap();
        let mut text = String::new();
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                StreamEvent::TextDelta(delta) => text.push_str(&delta),
                StreamEvent::Error { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
        assert_eq!(text, expected);
        messages.push(ChatMessage::user("next"));
    }
    server.await.unwrap();
}

#[tokio::test]
async fn persistent_prefix_late_tool_output_before_cursor_replays_full_input() {
    persistent_prefix_changed_output_case(false).await;
}

#[tokio::test]
async fn persistent_prefix_mutated_tool_output_with_growing_input_replays_full_input() {
    persistent_prefix_changed_output_case(true).await;
}

#[tokio::test]
async fn persistent_prefix_append_only_reuses_socket_and_refreshes_hashes_each_turn() {
    prefix_append_only_case("gpt-5.6-sol").await;
}

#[tokio::test]
async fn persistent_prefix_counts_developer_item_in_astra_cursor() {
    prefix_append_only_case("gpt-6.3-astra").await;
}

#[tokio::test]
async fn persistent_prefix_compacted_astra_notifications_keep_tool_chain() {
    use serde_json::json;

    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::TempDir::new().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _base = EnvVarGuard::set("JCODE_OPENAI_API_BASE", &format!("http://{addr}/v1"));
    let _transport = EnvVarGuard::set("JCODE_OPENAI_TRANSPORT", "websocket");
    let _prewarm = EnvVarGuard::set("JCODE_OPENAI_PREWARM", "0");
    let provider = prefix_test_provider().await;
    provider.set_model("gpt-6.3-astra").unwrap();
    provider.set_reasoning_effort("persistent").unwrap();

    let mut prompt = ChatMessage::user("keep going");
    prompt.timestamp = Some("2026-12-15T01:00:00Z".parse().unwrap());
    let mut history = vec![
        ChatMessage {
            role: Role::User,
            content: vec![ContentBlock::OpenAICompaction {
                encrypted_content: "opaque".into(),
            }]
            .into(),
            timestamp: None,
            tool_duration_ms: None,
        },
        ChatMessage::assistant_text("before switch"),
        prompt,
    ];
    let mut ends = vec![history.len()];
    for (i, notice) in [
        concat!(
            "**Background task** `test` · `build` (`bash`) · ✓ completed · 1.0s · exit 0",
            "\n\n_No output captured._\n\n_Full output:_ `bg action=\"output\" task_id=\"test\"`",
        ),
        concat!(
            "Agent maple finished their work and is ready for more.",
            "\n\nLane plan:\nPhase 1 · build: 1/1 completed\n\nFinal response:\nBuild passed.",
        ),
    ]
    .iter()
    .enumerate()
    {
        let id = format!("call_{i}");
        history.push(assistant_tool_use(&id, "lookup", json!({"key":"test"})));
        history.push(ChatMessage::tool_result(&id, "done", false));
        history.push(ChatMessage::user(notice));
        ends.push(history.len());
    }
    history.push(ChatMessage::assistant_text("finished"));
    let mut followup = ChatMessage::user("another task");
    followup.timestamp = Some("2026-12-16T02:00:00Z".parse().unwrap());
    history.push(followup);
    ends.push(history.len());
    let history = ChatMessage::with_timestamps(&history);

    let server = async {
        let tcp = prefix_test_accept(&listener).await;
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        // One item per message here. The next assistant item is server-owned,
        // so the following delta must omit it as well as the old budget.
        let items = build_responses_input(&history);
        assert_eq!(items.len(), history.len());
        let check_budget = |item: &Value, deadline: &str| {
            assert_eq!(item["role"], "developer");
            assert!(item["content"].as_str().unwrap().contains(deadline));
        };
        for (i, &end) in ends.iter().enumerate() {
            let request = prefix_test_request(&mut socket).await;
            assert_eq!(request["type"], "response.create");
            assert_eq!(request["reasoning"]["effort"], "max");
            let input = request["input"].as_array().unwrap();
            if i == 0 {
                assert!(request.get("previous_response_id").is_none());
                assert_eq!(input.len(), 5);
                assert_eq!(input[0]["content"], "prefix fixture");
                assert_eq!(&input[1..3], &items[..2]);
                check_budget(&input[3], "2026-12-16T01:00:00");
                assert_eq!(input[4], items[2]);
            } else {
                assert_eq!(request["previous_response_id"], format!("resp_{}", i - 1));
                assert_eq!(input.len(), 2, "turn {i}: {input:?}");
                if end == history.len() {
                    check_budget(&input[0], "2026-12-17T02:00:00");
                    assert_eq!(input[1], items[end - 1]);
                } else {
                    assert_eq!(input[0]["type"], "function_call_output");
                    assert_eq!(input, &items[end - 2..end]);
                }
            }
            prefix_test_output(&mut socket, &format!("resp_{i}"), items.get(end)).await;
        }
    };
    let client = async {
        let mut previous = None;
        for &end in &ends {
            let turn = previous
                .as_ref()
                .map_or(PrefixTurn::Initial, PrefixTurn::Append);
            let (_, wire) =
                prefix_test_stream(&provider, &history[..end], &[prewarm_test_tool()], turn).await;
            previous = Some(wire);
        }
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(server, client)
    })
    .await
    .expect("all compacted turns must finish on a single socket");
}

async fn prefix_append_only_case(model: &str) {
    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::TempDir::new().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _base = EnvVarGuard::set("JCODE_OPENAI_API_BASE", &format!("http://{addr}/v1"));
    let _transport = EnvVarGuard::set("JCODE_OPENAI_TRANSPORT", "websocket");
    let _prewarm = EnvVarGuard::set("JCODE_OPENAI_PREWARM", "0");
    let mut messages = vec![ChatMessage::user("first")];
    let mut turns = vec![messages.clone()];
    for i in 1..4 {
        messages.push(assistant_tool_use(
            &format!("call_append_{i}"),
            "bash",
            serde_json::json!({"command":"pwd"}),
        ));
        messages.push(ChatMessage::tool_result(
            &format!("call_append_{i}"),
            &format!("result {i}"),
            false,
        ));
        messages.push(ChatMessage::user(&format!("turn {i}")));
        turns.push(messages.clone());
    }
    let inputs: Vec<_> = turns
        .iter()
        .map(|turn| prefix_fixture_input(model, turn))
        .collect();
    let mut server = tokio::spawn(async move {
        // Exactly one accept: reconnecting cannot satisfy this fixture.
        let tcp = prefix_test_accept(&listener).await;
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let mut cursor = 0;
        for (i, input) in inputs.iter().enumerate() {
            let request = prefix_test_request(&mut socket).await;
            assert_eq!(request["type"], "response.create");
            if i == 0 {
                assert!(request.get("previous_response_id").is_none());
            } else {
                assert_eq!(
                    request["previous_response_id"],
                    format!("resp_append_{}", i - 1)
                );
            }
            assert_eq!(
                request["input"],
                serde_json::json!(&input[cursor..]),
                "turn {i}"
            );
            cursor = input.len();
            prefix_test_response(&mut socket, &format!("resp_append_{i}")).await;
        }
    });
    let provider = prefix_test_provider().await;
    provider.set_model(model).unwrap();
    provider.set_reasoning_effort("low").unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        let mut previous = None;
        for (i, messages) in turns.iter().enumerate() {
            let turn = previous
                .as_ref()
                .map_or(PrefixTurn::Initial, PrefixTurn::Append);
            previous = Some(
                prefix_test_complete(&provider, messages, &format!("resp_append_{i}"), turn).await,
            );
            assert_eq!(
                provider
                    .persistent_ws
                    .lock()
                    .await
                    .as_ref()
                    .unwrap()
                    .message_count,
                i + 1
            );
        }
        (&mut server)
            .await
            .expect("append-only loopback server assertions");
    })
    .await;
    if outcome.is_err() {
        server.abort();
        let result = server.await;
        assert!(
            !matches!(&result, Err(error) if error.is_panic()),
            "loopback server panicked: {result:?}"
        );
    }
    outcome.expect("append-only completions and server must finish");
}
