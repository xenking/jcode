// Cache-preserving reasoning-effort changes on the Responses wire.
//
// OpenAI documents `configuration_update` for GPT-6 and later: append it before
// the next user message and keep the request-level `reasoning.effort` at the
// value the cached prefix was written with. These tests use the real completion
// path against a deterministic loopback WebSocket, so the assertions cover the
// bytes the provider actually sends, including tool callbacks and reconnects.

fn responses_effort_user(text: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "message",
        "role": "user",
        "content": [{"type": "input_text", "text": text}]
    })
}

fn responses_effort_update(effort: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "configuration_update",
        "reasoning": {"effort": effort}
    })
}

fn responses_effort_function_call(call_id: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "function_call",
        "id": "fc_effort",
        "call_id": call_id,
        "name": "bash",
        "arguments": "{}",
        "status": "completed"
    })
}

fn responses_effort_assistant_item(text: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "message",
        "id": "msg_effort",
        "role": "assistant",
        "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}]
    })
}

fn responses_effort_assistant_context(text: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": text}]
    })
}

async fn responses_effort_send_output(
    socket: &mut PrefixTestSocket,
    response_id: &str,
    text: &str,
    output: Vec<serde_json::Value>,
) {
    let mut events = vec![
        serde_json::json!({"type":"response.created","response":{"id":response_id}}),
    ];
    if !text.is_empty() {
        events.push(serde_json::json!({
            "type": "response.output_text.delta",
            "delta": text,
        }));
    }
    events.push(serde_json::json!({"type":"response.completed","response":{
        "id": response_id,
        "status": "completed",
        "output": output,
    }}));
    for event in events {
        socket
            .send(WsMessage::Text(event.to_string()))
            .await
            .unwrap();
    }
}

async fn responses_effort_provider(model: &str, effort: &str) -> OpenAIProvider {
    let credentials = prewarm_test_credentials();
    let scope = OpenAIProvider::catalog_scope_for(&credentials);
    // Each loopback endpoint serves only Responses, not the model catalog.
    // Keep any models another test already made known: the catalog is global,
    // and replacing it here would break tests that select their model before
    // populating this scope themselves.
    let mut models = jcode_base::provider::known_openai_model_ids_for_scope(&scope);
    if !models.iter().any(|known| known == model) {
        models.push(model.to_owned());
    }
    jcode_base::provider::populate_account_models_for_scope(&scope, models);
    let provider = OpenAIProvider::new(credentials.clone());
    *provider.credentials.write().await = credentials;
    provider.set_model(model).unwrap();
    provider.set_transport("websocket").unwrap();
    provider.set_reasoning_effort(effort).unwrap();
    provider
}

async fn responses_effort_complete(
    provider: &OpenAIProvider,
    messages: &[ChatMessage],
    expected_text: &str,
) {
    let mut events = provider
        .complete(messages, &[], "", None)
        .await
        .expect("completion opens");
    let mut text = String::new();
    while let Some(event) = events.next().await {
        match event.expect("valid completion event") {
            StreamEvent::TextDelta(delta) => text.push_str(&delta),
            StreamEvent::Error { message, .. } => panic!("completion failed: {message}"),
            _ => {}
        }
    }
    assert_eq!(text, expected_text);
}

fn responses_effort_tool_history() -> (ChatMessage, ChatMessage) {
    (
        ChatMessage {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "bash".into(),
                input: serde_json::json!({}),
                thought_signature: None,
            }]
            .into(),
            timestamp: None,
            tool_duration_ms: None,
        },
        ChatMessage {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".into(),
                content: "ok".into(),
                is_error: None,
            }]
            .into(),
            timestamp: None,
            tool_duration_ms: None,
        },
    )
}

#[tokio::test]
async fn configuration_update_is_appended_once_before_the_next_user_turn() {
    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _test_session = EnvVarGuard::set("JCODE_TEST_SESSION", "1");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _base = EnvVarGuard::set("JCODE_OPENAI_API_BASE", &format!("http://{addr}/v1"));
    let _transport = EnvVarGuard::set("JCODE_OPENAI_TRANSPORT", "websocket");
    let _prewarm = EnvVarGuard::set("JCODE_OPENAI_PREWARM", "0");
    let _key = EnvVarGuard::set("JCODE_OPENAI_PROMPT_CACHE_KEY", "effort-update-fixture");

    let (tool_call, tool_result) = responses_effort_tool_history();
    let mut server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();

        let first = prefix_test_request(&mut socket).await;
        assert_eq!(first["input"], serde_json::json!([responses_effort_user("first turn")]));
        assert_eq!(first["reasoning"]["effort"], "xhigh");
        responses_effort_send_output(
            &mut socket,
            "resp_turn_1",
            "answer one",
            vec![responses_effort_assistant_item("answer one")],
        )
        .await;

        let second = prefix_test_request(&mut socket).await;
        assert_eq!(second["previous_response_id"], "resp_turn_1");
        assert_eq!(
            second["reasoning"]["effort"], "xhigh",
            "the request-level effort must stay at the value that wrote the cached prefix"
        );
        assert_eq!(
            second["input"],
            serde_json::json!([
                responses_effort_update("high"),
                responses_effort_user("second turn"),
            ]),
            "the effort change must be an appended item before the new user message"
        );
        responses_effort_send_output(
            &mut socket,
            "resp_turn_2",
            "",
            vec![responses_effort_function_call("call_1")],
        )
        .await;

        let callback = prefix_test_request(&mut socket).await;
        assert_eq!(callback["previous_response_id"], "resp_turn_2");
        assert_eq!(callback["reasoning"]["effort"], "xhigh");
        assert_eq!(
            callback["input"],
            serde_json::json!([{
                "type": "function_call_output",
                "call_id": "call_1",
                "output": "ok",
            }]),
            "a tool callback must not resend or move the configuration update"
        );
        responses_effort_send_output(
            &mut socket,
            "resp_turn_3",
            "answer two",
            vec![responses_effort_assistant_item("answer two")],
        )
        .await;

        let next = prefix_test_request(&mut socket).await;
        assert_eq!(next["previous_response_id"], "resp_turn_3");
        assert_eq!(next["reasoning"]["effort"], "xhigh");
        assert_eq!(
            next["input"],
            serde_json::json!([responses_effort_user("third turn")]),
            "the acknowledged update stays in the prefix and is not appended again"
        );
        responses_effort_send_output(
            &mut socket,
            "resp_turn_4",
            "answer three",
            vec![responses_effort_assistant_item("answer three")],
        )
        .await;
    });

    let provider = responses_effort_provider("gpt-6.2-sol", "xhigh").await;
    let first = ChatMessage::user("first turn");
    let answer_one = ChatMessage::assistant_text("answer one");
    let second = ChatMessage::user("second turn");
    let answer_two = ChatMessage::assistant_text("answer two");
    let third = ChatMessage::user("third turn");
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        responses_effort_complete(&provider, &[first.clone()], "answer one").await;
        provider.set_reasoning_effort("high").unwrap();
        let telemetry_messages = [first.clone(), answer_one.clone(), second.clone()];
        let plan = provider.responses_effort_wire_plan(&telemetry_messages);
        assert_eq!(
            plan.top_level.as_deref(),
            Some("xhigh"),
            "telemetry must compare the top-level value the cache is keyed on"
        );
        assert_eq!(
            plan.appended_update,
            Some(jcode_provider_core::AppendedEffortUpdate {
                from: Some("xhigh".into()),
                to: "high".into(),
            }),
            "telemetry must report the update the request will actually append"
        );
        responses_effort_complete(
            &provider,
            &telemetry_messages,
            "",
        )
        .await;
        responses_effort_complete(
            &provider,
            &[
                first.clone(),
                answer_one.clone(),
                second.clone(),
                tool_call.clone(),
                tool_result.clone(),
            ],
            "answer two",
        )
        .await;
        responses_effort_complete(
            &provider,
            &[
                first,
                answer_one,
                second,
                tool_call,
                tool_result,
                answer_two,
                third,
            ],
            "answer three",
        )
        .await;
    })
    .await;
    if result.is_err() {
        server.abort();
    }
    (&mut server)
        .await
        .expect("effort-update wire assertions");
    result.expect("loopback completions");
}

#[tokio::test]
async fn configuration_update_keeps_its_position_when_a_stale_chain_reconnects() {
    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _test_session = EnvVarGuard::set("JCODE_TEST_SESSION", "1");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _base = EnvVarGuard::set("JCODE_OPENAI_API_BASE", &format!("http://{addr}/v1"));
    let _transport = EnvVarGuard::set("JCODE_OPENAI_TRANSPORT", "websocket");
    let _prewarm = EnvVarGuard::set("JCODE_OPENAI_PREWARM", "0");
    let _key = EnvVarGuard::set("JCODE_OPENAI_PROMPT_CACHE_KEY", "effort-reconnect-fixture");

    let mut server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let first = prefix_test_request(&mut socket).await;
        assert_eq!(first["input"], serde_json::json!([responses_effort_user("first turn")]));
        assert_eq!(first["reasoning"]["effort"], "xhigh");
        responses_effort_send_output(
            &mut socket,
            "resp_turn_1",
            "answer one",
            vec![responses_effort_assistant_item("answer one")],
        )
        .await;

        let second = prefix_test_request(&mut socket).await;
        assert_eq!(second["previous_response_id"], "resp_turn_1");
        assert_eq!(second["reasoning"]["effort"], "xhigh");
        assert_eq!(
            second["input"],
            serde_json::json!([
                responses_effort_update("high"),
                responses_effort_user("second turn"),
            ])
        );
        socket
            .send(WsMessage::Text(
                serde_json::json!({"type":"error","error":{
                    "code":"previous_response_not_found",
                    "message":"Previous response not found."
                }})
                .to_string(),
            ))
            .await
            .unwrap();
        prefix_test_expect_disconnect(&mut socket).await;

        let (tcp, _) = listener.accept().await.unwrap();
        let mut fresh = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let replay = prefix_test_request(&mut fresh).await;
        assert_eq!(replay.get("previous_response_id"), None);
        assert_eq!(replay["reasoning"]["effort"], "xhigh");
        assert_eq!(
            replay["input"],
            serde_json::json!([
                responses_effort_user("first turn"),
                responses_effort_assistant_context("answer one"),
                responses_effort_update("high"),
                responses_effort_user("second turn"),
            ]),
            "a full replay must keep the update before the user turn it applied to"
        );
        responses_effort_send_output(
            &mut fresh,
            "resp_reconnected",
            "answer two",
            vec![responses_effort_assistant_item("answer two")],
        )
        .await;
    });

    let provider = responses_effort_provider("gpt-6.2-sol", "xhigh").await;
    let first = ChatMessage::user("first turn");
    let answer_one = ChatMessage::assistant_text("answer one");
    let second = ChatMessage::user("second turn");
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        responses_effort_complete(&provider, &[first.clone()], "answer one").await;
        provider.set_reasoning_effort("high").unwrap();
        responses_effort_complete(
            &provider,
            &[first, answer_one, second],
            "answer two",
        )
        .await;
    })
    .await;
    if result.is_err() {
        server.abort();
    }
    (&mut server)
        .await
        .expect("reconnected effort-update wire assertions");
    result.expect("loopback completions");
}
