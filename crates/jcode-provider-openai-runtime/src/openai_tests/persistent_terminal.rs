// Synthetic two-turn wire regression: the saved cursor covers request input,
// while previous_response_id also owns the response output appended after it.
#[tokio::test]
async fn persistent_turn_state_resets_only_for_new_user_turn() {
    let provider = OpenAIProvider::new(prewarm_test_credentials());
    let (mut state, server) = test_persistent_ws_state().await;
    state.turn_state = Arc::clone(&provider.turn_state);
    *provider.turn_state.lock().unwrap() = Some("first-token".into());
    *provider.persistent_ws.lock().await = Some(state);
    provider.begin_turn("turn-1").await;
    assert!(provider.turn_state.lock().unwrap().is_none());
    *provider.turn_state.lock().unwrap() = Some("second-token".into());
    *provider.persistent_ws.lock().await = None;
    provider.begin_turn("turn-1").await;
    assert_eq!(
        provider.turn_state.lock().unwrap().as_deref(),
        Some("second-token")
    );
    provider.begin_turn("turn-2").await;
    assert!(provider.turn_state.lock().unwrap().is_none());
    server.abort();
}

#[tokio::test]
async fn persistent_delta_wire_excludes_saved_response_output() {
    assert_delta_wire_excludes_saved_response_output(false, false).await;
}

#[tokio::test]
async fn persistent_delta_wire_preserves_output_before_empty_completion() {
    assert_delta_wire_excludes_saved_response_output(true, false).await;
}

#[tokio::test]
async fn persistent_delta_wire_oauth_does_not_add_cache_options() {
    assert_delta_wire_excludes_saved_response_output(true, true).await;
}

#[tokio::test]
async fn oauth_close_and_full_retry_keep_turn_affinity() {
    use serde_json::json;

    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _test = EnvVarGuard::set("JCODE_TEST_SESSION", "1");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let _base = EnvVarGuard::set("JCODE_TEST_OPENAI_OAUTH_BASE", &base);
    let model = "gpt-6.2-sol";
    let credentials = oauth_creds();
    let scope = OpenAIProvider::catalog_scope_for(&credentials);
    jcode_base::provider::populate_account_models_for_scope(&scope, vec![model.into()]);
    let provider = OpenAIProvider::new(credentials);
    provider.set_model(model).unwrap();
    provider.set_transport("websocket").unwrap();
    provider.set_session_id("fixture-session");
    provider.begin_turn("fixture-turn").await;

    let mut server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut initial = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let first = prefix_test_request(&mut initial).await;
        let original = first["input"].as_array().unwrap();
        assert!(original[0]["role"] == "developer");
        assert!(first["prompt_cache_key"].is_string());
        let call = json!({
            "type":"function_call", "call_id":"call_retry", "name":"read", "arguments":"{}"
        });
        let callback = json!({
            "type":"function_call_output", "call_id":"call_retry", "output":"done"
        });
        for event in [
            json!({"type":"response.created", "response":{"id":"resp_original"}}),
            json!({"type":"response.metadata", "headers":{"X-Codex-Turn-State":["sticky-fixture"]}}),
            json!({"type":"response.output_item.done", "item":call}),
            json!({"type":"response.completed", "response":{"id":"resp_original", "status":"completed", "output":[call]}}),
        ] {
            initial
                .send(WsMessage::Text(event.to_string()))
                .await
                .unwrap();
        }
        let delta = prefix_test_request(&mut initial).await;
        assert!(delta["previous_response_id"] == "resp_original");
        assert!(delta["input"] == json!([callback]));
        initial.close(None).await.unwrap();

        let (tcp, _) = listener.accept().await.unwrap();
        let mut fresh = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let replay = prefix_test_request(&mut fresh).await;
        assert!(replay.get("previous_response_id").is_none());
        let replayed = replay["input"].as_array().unwrap();
        assert!(replayed.starts_with(original));
        assert!(replayed[original.len()..] == [call, callback]);
        for field in [
            "model",
            "tools",
            "instructions",
            "prompt_cache_key",
            "service_tier",
            "reasoning",
            "store",
            "parallel_tool_calls",
        ] {
            assert!(replay[field] == first[field] && delta[field] == first[field]);
        }
        assert!(
            replay["client_metadata"]["x-codex-turn-state"] == "sticky-fixture",
            "fresh retry must preserve same-turn routing affinity"
        );
        assert!(delta["client_metadata"]["x-codex-turn-state"] == "sticky-fixture");
        prefix_test_response(&mut fresh, "resp_recovered").await;

        let resumed = prefix_test_request(&mut fresh).await;
        assert!(resumed["previous_response_id"] == "resp_recovered");
        assert!(resumed["client_metadata"]["x-codex-turn-state"] == "sticky-fixture");
        assert!(resumed["prompt_cache_key"] == first["prompt_cache_key"]);
        prefix_test_response(&mut fresh, "resp_resumed").await;
    });
    let first = ChatMessage::user("start");
    let tool_turn = [
        first.clone(),
        assistant_tool_use("call_retry", "read", json!({})),
        ChatMessage::tool_result("call_retry", "done", false),
    ];
    let resumed = [tool_turn.as_slice(), &[ChatMessage::user("next")]].concat();
    tokio::time::timeout(Duration::from_secs(8), async {
        for history in [&[first][..], &tool_turn, &resumed] {
            let mut stream = provider
                .complete(history, &[], "stable guidance", None)
                .await
                .unwrap();
            let mut completed = false;
            while let Some(event) = stream.next().await {
                match event {
                    Ok(StreamEvent::MessageEnd { .. }) => completed = true,
                    Ok(StreamEvent::Error { .. }) | Err(_) => break,
                    _ => {}
                }
            }
            if !completed {
                (&mut server).await.expect("loopback wire assertions");
                panic!("fixture generation did not complete");
            }
        }
        (&mut server).await.expect("loopback wire assertions");
    })
    .await
    .expect("loopback requests did not complete");
}

#[tokio::test]
async fn oauth_effort_change_sends_new_effort_without_configuration_update() {
    check_oauth_effort_change(false).await;
}

#[tokio::test]
async fn oauth_effort_change_replays_the_same_prefix_after_socket_close() {
    check_oauth_effort_change(true).await;
}

async fn check_oauth_effort_change(close_after_first: bool) {
    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _test = EnvVarGuard::set("JCODE_TEST_SESSION", "1");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let _base = EnvVarGuard::set("JCODE_TEST_OPENAI_OAUTH_BASE", &base);
    let credentials = oauth_creds();
    let scope = OpenAIProvider::catalog_scope_for(&credentials);
    jcode_base::provider::populate_account_models_for_scope(&scope, vec!["gpt-6.2-sol".into()]);
    let provider = OpenAIProvider::new(credentials);
    provider.set_model("gpt-6.2-sol").unwrap();
    provider.set_transport("websocket").unwrap();
    provider.set_session_id("effort-fixture");
    provider.set_reasoning_effort("low").unwrap();

    let mut server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut first = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let original = prefix_test_request(&mut first).await;
        assert_eq!(original["reasoning"]["effort"], "low");
        prefix_test_response(&mut first, "first").await;
        if close_after_first {
            first.close(None).await.unwrap();
        }
        let frame = if close_after_first {
            None
        } else {
            first.next().await
        };
        let (updated, mut socket) = match frame {
            Some(Ok(WsMessage::Text(text))) => {
                (serde_json::from_str::<Value>(&text).unwrap(), first)
            }
            Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut fresh = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let request = prefix_test_request(&mut fresh).await;
                (request, fresh)
            }
            other => panic!("unexpected WebSocket frame: {other:?}"),
        };
        assert_eq!(updated["reasoning"]["effort"], "high");
        if close_after_first {
            assert!(updated.get("previous_response_id").is_none());
            let prefix = original["input"].as_array().unwrap();
            let replay = updated["input"].as_array().unwrap();
            assert!(!prefix.is_empty() && replay.starts_with(prefix));
            assert_eq!(replay.last().unwrap()["role"], "user");
            assert!(original["prompt_cache_key"].is_string());
        }
        if let Some(previous) = updated.get("previous_response_id") {
            assert_eq!(previous, "first");
        }
        assert_eq!(updated["prompt_cache_key"], original["prompt_cache_key"]);
        assert!(
            !updated["input"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["type"] == "configuration_update")
        );
        prefix_test_response(&mut socket, "second").await;
    });
    let first = ChatMessage::user("first user turn");
    let next = [
        first.clone(),
        ChatMessage::assistant_text("first"),
        ChatMessage::user("next user turn"),
    ];
    let result = tokio::time::timeout(Duration::from_secs(8), async {
        for (messages, expected) in [(&[first][..], "first"), (&next[..], "second")] {
            if expected == "second" {
                provider.set_reasoning_effort("high").unwrap();
            }
            let mut stream = provider
                .complete(messages, &[], "prefix fixture", None)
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
        }
    })
    .await;
    if result.is_err() {
        server.abort();
    }
    (&mut server).await.expect("OAuth effort wire assertions");
    result.expect("OAuth effort fixture timed out");
}

async fn assert_delta_wire_excludes_saved_response_output(empty_completion: bool, oauth: bool) {
    let _env_lock = jcode_base::storage::lock_test_env();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let user = serde_json::json!({"type":"message", "role":"user", "content":[{"type":"input_text", "text":"original"}]});
    let next = serde_json::json!({"type":"message", "role":"user", "content":[{"type":"input_text", "text":"next"}]});
    let assistant = serde_json::json!({"type":"message", "role":"assistant", "phase":"commentary", "content":[{"type":"output_text", "text":"Working"}]});
    let call = serde_json::json!({"type":"function_call", "call_id":"call_wire", "name":"read", "arguments":"{}"});
    let callback =
        serde_json::json!({"type":"function_call_output", "call_id":"call_wire", "output":"done"});
    let injected = serde_json::json!({"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"Client history"}]});
    let wire_reasoning = serde_json::json!({"type":"reasoning", "id":"rs_wire", "status":"completed", "summary":[], "encrypted_content":"opaque-fixture", "content":null});
    let wire_empty_reasoning = serde_json::json!({"type":"reasoning", "id":"rs_empty", "status":"completed", "summary":[], "encrypted_content":null});
    let second_call = serde_json::json!({"type":"function_call", "id":"fc_second", "status":"completed", "call_id":"call_second", "name":"read", "arguments":"{}"});
    let second_callback = serde_json::json!({"type":"function_call_output", "call_id":"call_second", "output":"second done"});
    let output = vec![
        wire_reasoning,
        wire_empty_reasoning,
        assistant.clone(),
        call.clone(),
        second_call.clone(),
    ];
    let expected_delta = vec![callback.clone(), second_callback.clone(), injected.clone()];
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        for turn in 0..2 {
            let request: Value = loop {
                match ws.next().await.unwrap().unwrap() {
                    WsMessage::Text(text) => break serde_json::from_str(&text).unwrap(),
                    WsMessage::Ping(payload) => ws.send(WsMessage::Pong(payload)).await.unwrap(),
                    _ => {}
                }
            };
            // Check the actual serialized continuation, not a reconstruction
            // of it. Tool callbacks and empty completion payloads must not
            // change the routing key or the static cacheable prefix.
            assert_eq!(request["prompt_cache_key"], "wire-session");
            assert_eq!(request["instructions"], "stable system");
            assert_eq!(request["tools"], serde_json::json!([]));
            if oauth {
                assert!(request.get("prompt_cache_options").is_none());
            } else {
                assert_eq!(request["prompt_cache_options"]["mode"], "implicit");
                assert_eq!(
                    request["prompt_cache_options"]["comparison_response_id"],
                    if turn == 0 {
                        "resp_previous"
                    } else {
                        "resp_wire_0"
                    },
                );
            }
            if oauth && turn == 1 {
                assert_eq!(
                    request["client_metadata"]["x-codex-turn-state"],
                    "sticky-test"
                );
            }
            if turn == 1 {
                assert_eq!(request["previous_response_id"], "resp_wire_0");
                assert_eq!(request["input"], serde_json::json!(expected_delta));
            }
            let id = format!("resp_wire_{turn}");
            ws.send(WsMessage::Text(
                serde_json::json!({"type":"response.created", "response":{"id":id}}).to_string(),
            ))
            .await
            .unwrap();
            if turn == 0 {
                if oauth {
                    ws.send(WsMessage::Text(serde_json::json!({"type":"response.metadata", "headers":{"x-codex-turn-state":"sticky-test"}}).to_string())).await.unwrap();
                }
                for item in &output {
                    ws.send(WsMessage::Text(
                        serde_json::json!({"type":"response.output_item.done", "item":item})
                            .to_string(),
                    ))
                    .await
                    .unwrap();
                }
            }
            ws.send(WsMessage::Text(serde_json::json!({"type":"response.completed", "response":{"id":id, "status":"completed", "output": if turn == 0 && !empty_completion {output.clone()} else {vec![]}}}).to_string())).await.unwrap();
        }
        while ws.next().await.is_some() {}
    });
    let (ws_stream, _) = connect_ws(format!("ws://{addr}")).await.unwrap();
    let mut creds = prewarm_test_credentials();
    if oauth {
        creds.refresh_token = "fixture-refresh".into();
    }
    let identity = openai_websocket_prewarm::prewarm_identity(&creds, Some("gpt-5.6-sol"), None);
    let credentials = Arc::new(RwLock::new(creds));
    let state = Arc::new(Mutex::new(Some(PersistentWsState {
        ws_stream,
        identity,
        cache_key: Some("wire-session".into()),
        last_response_id: "resp_previous".into(),
        connected_at: Instant::now(),
        last_activity_at: Instant::now(),
        last_response_completed_at: Instant::now(),
        message_count: 1,
        last_input_item_count: 1,
        last_request_options: None,
        turn_state: Arc::new(StdMutex::new(None)),
        last_input_item_hashes: persistent_ws_input_item_hashes(std::slice::from_ref(&user)),
        last_response_output: Vec::new(),
    })));
    let (tx, mut rx) = mpsc::channel(100);
    let mut input = vec![user, next];
    tokio::time::timeout(Duration::from_secs(3), async {
        for turn in 0..2 {
            let mut request = serde_json::json!({
                "model":"gpt-5.6-sol",
                "prompt_cache_key":"wire-session",
                "instructions":"stable system",
                "tools":[],
            });
            if !oauth {
                request["prompt_cache_options"] = serde_json::json!({"mode":"implicit"});
            }
            assert!(matches!(
                try_persistent_ws_continuation(&state, &credentials, &request, &input, &tx, None,)
                    .await,
                PersistentWsResult::Success
            ));
            if turn == 0 {
                // A commentary stop would make the agent discard this call,
                // leaving the socket with an unanswered tool and no usable delta.
                let mut completed_calls = Vec::new();
                let mut stops = Vec::new();
                while let Ok(event) = rx.try_recv() {
                    match event.unwrap() {
                        StreamEvent::ToolUseEndFor { id } => completed_calls.push(id),
                        StreamEvent::MessageEnd { stop_reason } => stops.push(stop_reason),
                        _ => {}
                    }
                }
                assert_eq!(completed_calls, ["call_wire", "call_second"]);
                assert_eq!(stops, [None]);
                assert_eq!(
                    state
                        .lock()
                        .await
                        .as_ref()
                        .unwrap()
                        .last_response_output
                        .len(),
                    5
                );
                // Build the second full input through the same normalizer as the
                // real provider. In particular it inserts callbacks between calls.
                let message = |role, content: Vec<ContentBlock>| ChatMessage {
                    role,
                    content: content.into(),
                    timestamp: None,
                    tool_duration_ms: None,
                };
                let messages = [
                    message(
                        jcode_message_types::Role::Assistant,
                        vec![
                            ContentBlock::Text {
                                text: "Working".into(),
                                cache_control: None,
                            },
                            ContentBlock::OpenAIReasoning {
                                id: "rs_wire".into(),
                                summary: vec![],
                                encrypted_content: Some("opaque-fixture".into()),
                                status: Some("completed".into()),
                            },
                            ContentBlock::ToolUse {
                                id: "call_wire".into(),
                                name: "read".into(),
                                input: serde_json::json!({}),
                                thought_signature: None,
                            },
                            ContentBlock::ToolUse {
                                id: "call_second".into(),
                                name: "read".into(),
                                input: serde_json::json!({}),
                                thought_signature: None,
                            },
                        ],
                    ),
                    message(
                        jcode_message_types::Role::User,
                        vec![
                            ContentBlock::ToolResult {
                                tool_use_id: "call_wire".into(),
                                content: "done".into(),
                                is_error: None,
                            },
                            ContentBlock::ToolResult {
                                tool_use_id: "call_second".into(),
                                content: "second done".into(),
                                is_error: None,
                            },
                        ],
                    ),
                ];
                input.extend(jcode_provider_openai::build_responses_input(&messages));
                input.push(injected.clone());
            }
        }
        assert!(
            state
                .lock()
                .await
                .as_ref()
                .unwrap()
                .last_response_output
                .is_empty()
        );
    })
    .await
    .expect("two continuation turns should complete");
    server.abort();
}

// Public Provider::complete + EventStream regressions using a loopback Responses
// server. These are deterministic protocol fixtures, not live OpenAI acceptance.
async fn persistent_terminal_public_case(
    error_kind: &str,
    code: Option<&str>,
    next_on_error: bool,
    missing_output: bool,
) {
    let _env_lock = jcode_base::storage::lock_test_env();
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _base = EnvVarGuard::set("JCODE_OPENAI_API_BASE", &format!("http://{addr}/v1"));
    let error_kind = error_kind.to_owned();
    let code = code.map(str::to_owned);
    let recover = code.as_deref() == Some("previous_response_not_found") || missing_output;
    let messages = vec![
        ChatMessage::user("original"),
        ChatMessage::assistant_text("earlier"),
        ChatMessage::user("next"),
    ];
    let full_input = build_responses_input(&messages);
    let expected_input = full_input.clone();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let delta: Value =
            serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(delta["previous_response_id"], "resp_stale");
        assert!(delta["input"].as_array().unwrap().len() < expected_input.len());
        let error = serde_json::json!({"type":"invalid_request_error", "code":code,
            "message": if missing_output {"No tool output found for function call call_fixture."} else if recover {"Previous response not found."} else {"Invalid tool schema."}});
        let frame = if error_kind == "response.failed" {
            serde_json::json!({"type":error_kind,"response":{"status":"failed","error":error}})
        } else {
            serde_json::json!({"type":error_kind,"error":error})
        };
        ws.send(WsMessage::Text(frame.to_string())).await.unwrap();
        // Keep the failed socket open, just like the incident. A correct client
        // drops it rather than waiting for another frame or sending a new delta.
        while let Some(frame) = ws.next().await {
            match frame {
                Ok(WsMessage::Ping(p)) => {
                    let _ = ws.send(WsMessage::Pong(p)).await;
                }
                Ok(WsMessage::Text(text)) => panic!("reused failed socket: {text}"),
                _ => break,
            }
        }
        // Model discovery may independently connect before the fresh response
        // socket. Do not mistake that HTTP GET for the recovery WebSocket.
        let mut ws = loop {
            let (tcp, _) = listener.accept().await.unwrap();
            if let Ok(ws) = tokio_tungstenite::accept_async(tcp).await {
                break ws;
            }
        };
        let fresh: Value =
            serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert!(fresh.get("previous_response_id").is_none(), "{fresh}");
        assert_eq!(fresh["input"], serde_json::json!(expected_input));
        for event in [
            serde_json::json!({"type":"response.created","response":{"id":"resp_fresh"}}),
            serde_json::json!({"type":"response.output_text.delta","delta":"recovered"}),
            serde_json::json!({"type":"response.completed","response":{"id":"resp_fresh","status":"completed","output":[]}}),
        ] {
            ws.send(WsMessage::Text(event.to_string())).await.unwrap();
        }
        // Retain a healthy connection until the test tears down the provider.
        while ws.next().await.is_some() {}
    });
    let (ws_stream, _) = connect_ws(format!("ws://{addr}/v1/responses"))
        .await
        .unwrap();
    let provider = OpenAIProvider::new(prewarm_test_credentials());
    *provider.credentials.write().await = prewarm_test_credentials();
    provider.set_model("gpt-5.6-sol").unwrap();
    provider.set_transport("websocket").unwrap();
    *provider.persistent_ws.lock().await = Some(PersistentWsState {
        ws_stream,
        identity: openai_websocket_prewarm::prewarm_identity(
            &prewarm_test_credentials(),
            None,
            None,
        ),
        cache_key: Some(provider.cache_routing_key()),
        last_response_id: "resp_stale".into(),
        connected_at: Instant::now(),
        last_activity_at: Instant::now(),
        last_response_completed_at: Instant::now(),
        message_count: 1,
        last_input_item_count: 1,
        last_response_output: Vec::new(),
        last_request_options: None,
        turn_state: Arc::new(StdMutex::new(None)),
        last_input_item_hashes: persistent_ws_input_item_hashes(&full_input[..1]),
    });
    let outcome = tokio::time::timeout(Duration::from_secs(2), async {
        let mut stream = provider
            .complete(&messages, &[], "fixture", None)
            .await
            .unwrap();
        let mut errors = 0;
        let mut text = String::new();
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                StreamEvent::Error { message, .. } => {
                    errors += 1;
                    assert!(message.contains("Invalid tool schema"), "{message}");
                    if next_on_error {
                        break;
                    }
                }
                StreamEvent::TextDelta(delta) => text.push_str(&delta),
                _ => {}
            }
        }
        if recover {
            assert_eq!(errors, 0);
        } else {
            assert_eq!(errors, 1);
            // Keep the old stream alive while the next call acquires the mutex.
            let mut next = provider
                .complete(&messages, &[], "fixture", None)
                .await
                .unwrap();
            while let Some(event) = next.next().await {
                match event.unwrap() {
                    StreamEvent::TextDelta(delta) => text.push_str(&delta),
                    StreamEvent::Error { message, .. } => panic!("next call failed: {message}"),
                    _ => {}
                }
            }
        }
        assert_eq!(text, "recovered");
        assert_eq!(
            provider
                .persistent_ws
                .lock()
                .await
                .as_ref()
                .unwrap()
                .last_response_id,
            "resp_fresh"
        );
    })
    .await;
    server.abort();
    assert!(
        outcome.is_ok(),
        "terminal error left stream or next complete() stalled"
    );
}

#[tokio::test]
async fn persistent_terminal_public_stream_ends() {
    persistent_terminal_public_case("error", None, false, false).await;
}

#[tokio::test]
async fn persistent_terminal_public_next_call_not_stalled() {
    persistent_terminal_public_case("response.failed", None, true, false).await;
}

#[tokio::test]
async fn persistent_terminal_public_missing_previous_full_replay() {
    persistent_terminal_public_case("error", Some("previous_response_not_found"), false, false)
        .await;
}

// Synthetic concurrency regression: a mutex waiter is queued before failure,
// so a caller-side clear after the helper returns cannot hide a stale handoff.
#[tokio::test]
async fn persistent_terminal_failure_invalidates_before_mutex_handoff() {
    let _env_lock = jcode_base::storage::lock_test_env();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (request_seen_tx, request_seen_rx) = tokio::sync::oneshot::channel();
    let (fail_tx, fail_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        assert!(matches!(
            ws.next().await.unwrap().unwrap(),
            WsMessage::Text(_)
        ));
        request_seen_tx.send(()).unwrap();
        fail_rx.await.unwrap();
        ws.send(WsMessage::Text(
            r#"{"type":"error","error":{"type":"server_error","message":"internal server error"}}"#
                .into(),
        ))
        .await
        .unwrap();
        while ws.next().await.is_some_and(|frame| frame.is_ok()) {}
    });
    let (ws_stream, _) = connect_ws(format!("ws://{addr}")).await.unwrap();
    let credentials = Arc::new(RwLock::new(prewarm_test_credentials()));
    let persistent_ws = Arc::new(Mutex::new(Some(PersistentWsState {
        ws_stream,
        identity: openai_websocket_prewarm::prewarm_identity(
            &prewarm_test_credentials(),
            None,
            None,
        ),
        cache_key: None,
        last_response_id: "resp_stale".into(),
        connected_at: Instant::now(),
        last_activity_at: Instant::now(),
        last_response_completed_at: Instant::now(),
        message_count: 1,
        last_input_item_count: 1,
        last_response_output: Vec::new(),
        last_request_options: None,
        turn_state: Arc::new(StdMutex::new(None)),
        last_input_item_hashes: persistent_ws_input_item_hashes(&[
            serde_json::json!({"role":"user","content":"old"}),
        ]),
    })));
    let state = Arc::clone(&persistent_ws);
    let (tx, mut rx) = mpsc::channel(100);
    let attempt = tokio::spawn(async move {
        try_persistent_ws_continuation(
            &state,
            &credentials,
            &serde_json::json!({"model":"gpt-5.6-sol"}),
            &[
                serde_json::json!({"role":"user","content":"old"}),
                serde_json::json!({"role":"user","content":"new"}),
            ],
            &tx,
            None,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        request_seen_rx.await.unwrap();
        let waiter = persistent_ws.lock();
        tokio::pin!(waiter);
        assert!(futures::poll!(&mut waiter).is_pending());
        fail_tx.send(()).unwrap();
        assert!(
            waiter.await.is_none(),
            "queued request observed failed response chain"
        );
        assert!(matches!(
            attempt.await.unwrap(),
            PersistentWsResult::Failed(_)
        ));
        while let Some(event) = rx.recv().await {
            assert!(
                !matches!(event.unwrap(), StreamEvent::Error { .. }),
                "retryable failure must not leak a terminal error"
            );
        }
        server.await.unwrap();
    })
    .await
    .expect("failure should promptly release persistent state");
}

#[tokio::test]
async fn persistent_missing_tool_output_recovers_with_full_replay() {
    persistent_terminal_public_case("error", None, false, true).await;
}

#[tokio::test]
async fn persistent_failed_missing_tool_output_recovers_with_full_replay() {
    persistent_terminal_public_case("response.failed", None, false, true).await;
}

// Fresh sockets: OpenAI reports usage limits with an `error` frame and then
// keeps the socket open. The stream must end after forwarding the error rather
// than waiting for a response.completed that never arrives.
#[tokio::test]
async fn fresh_ws_terminal_error_ends_stream_with_socket_open() {
    let frame = serde_json::json!({"type":"error","error":{
        "type":"usage_limit_reached","message":"The usage limit has been reached"}});
    let error = fresh_ws_failure(WsMessage::Text(frame.to_string())).await;
    assert!(error.contains("usage limit"), "{error}");
}

#[tokio::test]
async fn fresh_ws_terminal_controls_do_not_reconnect_or_downgrade() {
    use jcode_provider_core::recovery::{TurnStop, turn_stop};
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
    let detail = "tool outcome unknown: private diagnostic";
    for frame in [
        WsMessage::Close(Some(CloseFrame {
            code: CloseCode::Error,
            reason: detail.into(),
        })),
        WsMessage::Text(format!(
            "falling back from websockets to https transport: {detail}"
        )),
    ] {
        let error = fresh_ws_failure(frame).await;
        assert_eq!(turn_stop(&error), Some(TurnStop::Unknown), "{error}");
        assert!(!error.contains("private diagnostic"));
    }
}

async fn fresh_ws_failure(failure: WsMessage) -> String {
    let _env_lock = jcode_base::storage::lock_test_env();
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _base = EnvVarGuard::set("JCODE_OPENAI_API_BASE", &format!("http://{addr}/v1"));
    let server = tokio::spawn(async move {
        // Skip any non-websocket side requests until the response socket opens.
        let mut ws = loop {
            let (tcp, _) = listener.accept().await.unwrap();
            if let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await
                && let Some(Ok(WsMessage::Text(_))) = ws.next().await
            {
                break ws;
            }
        };
        ws.send(failure).await.unwrap();
        while ws.next().await.is_some_and(|frame| frame.is_ok()) {}
    });
    let provider = OpenAIProvider::new(prewarm_test_credentials());
    *provider.credentials.write().await = prewarm_test_credentials();
    provider.set_model("gpt-5.6-sol").unwrap();
    provider.set_transport("websocket").unwrap();
    let messages = vec![ChatMessage::user("hi")];
    let errors = tokio::time::timeout(Duration::from_secs(5), async {
        let mut stream = provider
            .complete(&messages, &[], "fixture", None)
            .await
            .unwrap();
        let mut errors = Vec::new();
        while let Some(event) = stream.next().await {
            if let Ok(StreamEvent::Error { message, .. }) | Err(message) =
                event.map_err(|error| error.to_string())
            {
                errors.push(message);
            }
        }
        errors
    })
    .await;
    server.abort();
    let errors = errors.expect("terminal WebSocket failure stalled or retried");
    assert_eq!(errors.len(), 1, "{errors:?}");
    errors.into_iter().next().unwrap()
}
