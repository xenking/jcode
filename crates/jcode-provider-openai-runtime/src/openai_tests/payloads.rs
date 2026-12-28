#[test]
fn test_build_response_request_includes_stream_for_http() {
    let request = OpenAIProvider::build_response_request(
        "gpt-5.4",
        "system".to_string(),
        &[],
        &[],
        false,
        Some(DEFAULT_MAX_OUTPUT_TOKENS),
        None,
        None,
        None,
        None,
        None,
    );
    assert_eq!(request["stream"], serde_json::json!(true));
    assert_eq!(request["store"], serde_json::json!(false));
    assert_eq!(request["parallel_tool_calls"], true);
}

#[test]
fn test_websocket_payload_strips_stream_and_background() {
    let mut request = OpenAIProvider::build_response_request(
        "gpt-5.4",
        "system".to_string(),
        &[serde_json::json!({"role": "user", "content": "hello"})],
        &[],
        false,
        Some(DEFAULT_MAX_OUTPUT_TOKENS),
        None,
        None,
        None,
        None,
        None,
    );

    assert_eq!(request["stream"], serde_json::json!(true));

    request["background"] = serde_json::json!(true);

    let obj = request.as_object_mut().expect("request is object");
    obj.insert(
        "type".to_string(),
        serde_json::Value::String("response.create".to_string()),
    );
    obj.remove("stream");
    obj.remove("background");

    assert!(
        request.get("stream").is_none(),
        "stream must be stripped for WebSocket payloads"
    );
    assert!(
        request.get("background").is_none(),
        "background must be stripped for WebSocket payloads"
    );
    assert_eq!(request["type"], serde_json::json!("response.create"));
}

#[test]
fn test_websocket_payload_preserves_required_fields() {
    let mut request = OpenAIProvider::build_response_request(
        "gpt-5.4",
        "system prompt".to_string(),
        &[serde_json::json!({"role": "user", "content": "hello"})],
        &[serde_json::json!({"type": "function", "name": "bash"})],
        false,
        Some(16384),
        Some("high"),
        None,
        None,
        None,
        None,
    );

    let obj = request.as_object_mut().expect("request is object");
    obj.insert(
        "type".to_string(),
        serde_json::Value::String("response.create".to_string()),
    );
    obj.remove("stream");
    obj.remove("background");

    assert_eq!(request["type"], "response.create");
    assert_eq!(request["model"], "gpt-5.4");
    assert_eq!(request["instructions"], "system prompt");
    assert!(request["input"].is_array());
    assert!(request["tools"].is_array());
    assert_eq!(request["max_output_tokens"], serde_json::json!(16384));
    assert_eq!(
        request["reasoning"],
        serde_json::json!({"effort": "high", "summary": "auto"})
    );
    assert_eq!(request["tool_choice"], "auto");
}

#[test]
fn test_websocket_continuation_request_excludes_transport_fields() {
    let base_request = OpenAIProvider::build_response_request(
        "gpt-5.4",
        "system".to_string(),
        &[],
        &[serde_json::json!({"type": "function", "name": "bash"})],
        false,
        Some(DEFAULT_MAX_OUTPUT_TOKENS),
        None,
        Some("flex"),
        Some("jcode-test-cache"),
        Some("24h"),
        Some(160_000),
    );

    let continuation = super::openai_stream_runtime::persistent_ws_delta_request(
        &base_request,
        &[serde_json::json!({"role": "user", "content": "follow up"})],
        "resp_abc123",
    );

    assert!(
        continuation.get("stream").is_none(),
        "continuation request must not include stream"
    );
    assert!(
        continuation.get("background").is_none(),
        "continuation request must not include background"
    );
    assert_eq!(continuation["type"], "response.create");
    assert_eq!(continuation["previous_response_id"], "resp_abc123");
    assert_eq!(continuation["model"], "gpt-5.4");
    assert_eq!(continuation["parallel_tool_calls"], true);
    assert_eq!(continuation["store"], false);
    assert_eq!(continuation["service_tier"], "flex");
    assert_eq!(continuation["prompt_cache_key"], "jcode-test-cache");
    assert_eq!(continuation["prompt_cache_retention"], "24h");
    assert_eq!(
        continuation["context_management"],
        serde_json::json!([
            {
                "type": "compaction",
                "compact_threshold": 160_000,
            }
        ])
    );
}

#[test]
fn test_websocket_continuation_delta_preserves_new_reasoning_items() {
    let input = vec![
        serde_json::json!({
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": "first" }]
        }),
        serde_json::json!({
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": "ok" }]
        }),
        serde_json::json!({
            "type": "reasoning",
            "id": "rs_duplicate_from_previous_response",
            "summary": []
        }),
        serde_json::json!({
            "type": "function_call_output",
            "call_id": "call_1",
            "output": "done"
        }),
        serde_json::json!({
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": "continue" }]
        }),
    ];

    let (delta, skipped_reasoning) = persistent_ws_incremental_items(&input, 2, vec![]);

    assert_eq!(skipped_reasoning, 0);
    assert_eq!(delta.len(), 3);
    assert_eq!(delta[0]["type"], "reasoning");
    assert_eq!(delta[1]["type"], "function_call_output");
    assert_eq!(delta[2]["type"], "message");
}

#[test]
fn websocket_delta_removes_only_matched_previous_response_output() {
    let output = vec![
        serde_json::json!({"type":"message", "id":"msg_1", "status":"completed", "role":"assistant", "phase":"commentary", "content":[{"type":"output_text", "text":"Working", "annotations":[]}]}),
        serde_json::json!({"type":"function_call", "id":"fc_1", "status":"completed", "call_id":"call_1", "name":"read", "arguments":"{ \"path\": \"file\" }"}),
    ];
    let replay_text = serde_json::json!({"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"Working"}]});
    let replay_call = serde_json::json!({"type":"function_call", "call_id":"call_1", "name":"read", "arguments":"{\"path\":\"file\"}"});
    let callback =
        serde_json::json!({"type":"function_call_output", "call_id":"call_1", "output":"done"});
    let injected = serde_json::json!({"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"Client-injected history"}]});
    let injected_call = serde_json::json!({"type":"function_call", "call_id":"client_call", "name":"read", "arguments":"{}"});
    let user = serde_json::json!({"type":"message", "role":"user", "content":[{"type":"input_text", "text":"next"}]});
    let input = vec![
        user.clone(),
        replay_text.clone(),
        replay_call,
        callback.clone(),
        injected.clone(),
        injected_call.clone(),
        replay_text.clone(),
        user.clone(),
    ];
    let (delta, skipped) = persistent_ws_incremental_items(
        &input,
        1,
        persistent_ws_replay_positions(&input, 1, &output).unwrap(),
    );
    assert_eq!(skipped, 2);
    assert_eq!(
        delta,
        vec![callback, injected, injected_call, replay_text, user]
    );
    assert_eq!(input.len(), 8, "full canonical history must not be mutated");
    let (without_output, skipped) = persistent_ws_incremental_items(&input, 1, vec![]);
    assert_eq!(without_output, input[1..]);
    assert_eq!(skipped, 0);
}

#[test]
fn websocket_delta_matches_visible_citations_without_rewriting_provider_output() {
    let marker = "\u{e200}cite\u{e202}turn0view0\u{e201}";
    let annotation = serde_json::json!({"type":"url_citation", "start_index":6,
        "end_index":6+marker.chars().count(), "url":"https://example.org", "title":"Source"});
    for (annotations, visible) in [
        (vec![annotation], "Read. [Source](<https://example.org>)"),
        (vec![], "Read."),
    ] {
        let raw = serde_json::json!({"type":"message","role":"assistant", "content":[{"type":"output_text", "text":format!("Read. {marker}"), "annotations":annotations}]});
        let mut output = WsResponseOutput::default();
        output.observe(&serde_json::json!({"type":"response.output_item.done", "item":raw}));
        let output = output.into_items();
        let replay = serde_json::json!({"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":visible}]});
        let input = [replay.clone(), replay.clone()];
        let positions = persistent_ws_replay_positions(&input, 0, &output).unwrap();
        let (delta, skipped) = persistent_ws_incremental_items(&input, 0, positions);
        assert_eq!(skipped, 1);
        assert_eq!(delta, vec![replay]);
        assert_eq!(output, vec![raw]);
    }
}

#[test]
fn websocket_delta_preserves_unmatched_nontext_assistant_content() {
    let previous = serde_json::json!({"type":"message", "role":"assistant", "content":[{"type":"refusal", "refusal":"previous"}]});
    let injected = serde_json::json!({"type":"message", "role":"assistant", "content":[{"type":"refusal", "refusal":"different"}]});
    let diff = persistent_ws_replay_positions(
        std::slice::from_ref(&injected),
        0,
        std::slice::from_ref(&previous),
    )
    .unwrap_err();
    assert_eq!((diff.input_index, diff.output_index), (0, 0));
}

#[test]
fn websocket_delta_does_not_replay_custom_tool_calls_as_functions() {
    for input in [
        serde_json::json!("{ \"action\": \"spawn\" }"),
        serde_json::json!({"action":"spawn"}),
    ] {
        let output = serde_json::json!({
            "type":"custom_tool_call", "id":"ctc_1", "status":"completed",
            "call_id":"call_1", "name":"swarm", "input":input,
        });
        let replay = serde_json::json!({
            "type":"function_call", "call_id":"call_1", "name":"swarm",
            "arguments":"{\"action\":\"spawn\"}",
        });
        let callback = serde_json::json!({
            "type":"function_call_output", "call_id":"call_1", "output":"done",
        });
        let input = [replay, callback.clone()];
        let positions = persistent_ws_replay_positions(&input, 0, &[output]).unwrap();
        let (delta, skipped) = persistent_ws_incremental_items(&input, 0, positions);
        assert_eq!(delta, vec![callback]);
        assert_eq!(skipped, 1);
    }
}

#[test]
fn websocket_delta_only_sends_native_exec_callback_and_keeps_raw_source_identity() {
    let call = serde_json::json!({
        "type":"custom_tool_call", "id":"ctc_1", "status":"completed",
        "call_id":"call_1", "name":"exec", "input":"text(\"éñ\");\n",
    });
    let mut replay = call.clone();
    replay.as_object_mut().unwrap().remove("id");
    replay.as_object_mut().unwrap().remove("status");
    let callback = serde_json::json!({
        "type":"custom_tool_call_output", "call_id":"call_1", "output":"done",
    });
    let next = serde_json::json!({
        "type":"function_call", "call_id":"call_2", "name":"read", "arguments":"{}",
    });
    let mut input = [replay, callback.clone(), next.clone()];
    let output = [call, next];
    let positions = persistent_ws_replay_positions(&input, 0, &output).unwrap();
    let (delta, skipped) = persistent_ws_incremental_items(&input, 0, positions);
    assert_eq!(delta, vec![callback]);
    assert_eq!(skipped, 2);

    input[0]["input"] = serde_json::json!("text(\"éñ\");");
    assert!(persistent_ws_replay_positions(&input, 0, &output).is_err());
}

#[test]
fn websocket_delta_matches_normalized_empty_tool_arguments() {
    for arguments in ["", " ", "null", " null "] {
        let output = serde_json::json!({
            "type":"function_call", "call_id":"call_1", "name":"read",
            "arguments":arguments,
        });
        let replay = serde_json::json!({
            "type":"function_call", "call_id":"call_1", "name":"read",
            "arguments":"{}",
        });
        let input = [replay];
        let positions = persistent_ws_replay_positions(&input, 0, &[output]).unwrap();
        let (delta, skipped) = persistent_ws_incremental_items(&input, 0, positions);
        assert!(delta.is_empty());
        assert_eq!(skipped, 1);
    }
}

#[test]
fn websocket_delta_preserves_modified_custom_tool_calls() {
    let output = serde_json::json!({
        "type":"custom_tool_call", "call_id":"call_1", "name":"read",
        "input":"{\"path\":\"old\"}",
    });
    for (id, name, arguments) in [
        ("call_2", "read", "{\"path\":\"old\"}"),
        ("call_1", "write", "{\"path\":\"old\"}"),
        ("call_1", "read", "{\"path\":\"new\"}"),
    ] {
        let replay = serde_json::json!({
            "type":"function_call", "call_id":id, "name":name, "arguments":arguments,
        });
        let diff = persistent_ws_replay_positions(
            std::slice::from_ref(&replay),
            0,
            std::slice::from_ref(&output),
        )
        .unwrap_err();
        assert_eq!((diff.input_index, diff.output_index), (0, 0));
    }
}

#[test]
fn websocket_output_bookkeeping_uses_completed_output_without_duplicates() {
    let item = serde_json::json!({"type":"function_call", "call_id":"call_1", "name":"read", "arguments":"{}"});
    for response in [
        serde_json::json!({}),
        serde_json::json!({"output":[item]}),
        serde_json::json!({"output":[]}),
    ] {
        let mut output = WsResponseOutput::default();
        output.observe(&serde_json::json!({"type":"response.output_item.done", "item":item}));
        output.observe(&serde_json::json!({"type":"response.completed", "response":response}));
        assert_eq!(output.into_items(), vec![item.clone()]);
    }
}

#[test]
fn websocket_empty_terminal_output_preserves_calls_for_next_delta() {
    let call = serde_json::json!({
        "type":"function_call", "id":"fc_1", "status":"completed",
        "call_id":"call_1", "name":"swarm", "arguments":"{\"action\":\"spawn\"}",
    });
    let mut output = WsResponseOutput::default();
    output.observe(&serde_json::json!({"type":"response.output_item.done", "item":call}));
    output.observe(&serde_json::json!({"type":"response.completed","response":{"output":[]}}));
    let callback = serde_json::json!({
        "type":"function_call_output", "call_id":"call_1", "output":"spawned",
    });
    let input = [call, callback.clone()];
    let output = output.into_items();
    let positions = persistent_ws_replay_positions(&input, 0, &output).unwrap();
    let (delta, skipped) = persistent_ws_incremental_items(&input, 0, positions);
    assert_eq!(
        delta,
        vec![callback],
        "only the tool result is new to the provider"
    );
    assert_eq!(skipped, 1);
}

#[test]
fn websocket_nonempty_terminal_output_remains_authoritative() {
    let mut output = WsResponseOutput::default();
    output.observe(&serde_json::json!({"type":"response.output_item.done", "output_index":1, "item":{"type":"message", "id":"old"}}));
    let final_item = serde_json::json!({"type":"message", "id":"final"});
    output.observe(
        &serde_json::json!({"type":"response.completed", "response":{"output":[final_item]}}),
    );
    assert_eq!(output.into_items(), vec![final_item]);
    let mut output = WsResponseOutput::default();
    output.observe(&serde_json::json!({"type":"response.completed","response":{"output":[]}}));
    assert!(
        output.into_items().is_empty(),
        "no output must not fabricate a prior response"
    );
}

#[test]
fn max_and_swarm_efforts_are_preserved_at_the_strongest_api_level() {
    let provider = OpenAIProvider::new_browser_only();
    assert_eq!(
        OpenAIProvider::normalize_reasoning_effort("swarm").as_deref(),
        Some("swarm")
    );
    assert_eq!(
        provider
            .api_reasoning_effort_with_swarm_root(Some("swarm"), Some("max"))
            .as_deref(),
        Some("max")
    );
    assert_eq!(
        OpenAIProvider::normalize_reasoning_effort("max").as_deref(),
        Some("max")
    );
    assert_eq!(
        OpenAIProvider::normalize_reasoning_effort("minimal").as_deref(),
        Some("minimal")
    );
    assert_eq!(
        provider.api_reasoning_effort(Some("max")).as_deref(),
        Some("max")
    );
    assert_eq!(
        provider.api_reasoning_effort(Some("high")).as_deref(),
        Some("high")
    );
    assert_eq!(provider.api_reasoning_effort(None), None);

    let request = OpenAIProvider::build_response_request(
        "gpt-5.4",
        "system".to_string(),
        &[],
        &[],
        false,
        Some(DEFAULT_MAX_OUTPUT_TOKENS),
        provider
            .api_reasoning_effort_with_swarm_root(Some("swarm"), Some("max"))
            .as_deref(),
        None,
        None,
        None,
        None,
    );
    assert_eq!(request["reasoning"]["effort"], serde_json::json!("max"));
    assert_eq!(request["reasoning"]["summary"], serde_json::json!("auto"));
}

#[test]
fn gpt_5_6_sol_defaults_to_low_reasoning_effort() {
    let _guard = jcode_base::storage::lock_test_env();
    jcode_base::auth::codex::set_active_account_override(Some("sol-low-default-test".to_string()));
    jcode_base::provider::populate_account_models(vec!["gpt-5.6-sol".to_string()]);
    let provider = OpenAIProvider::new(CodexCredentials {
        access_token: "test".to_string(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    });
    provider.set_model("gpt-5.6-sol").unwrap();
    *provider
        .reasoning_effort
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    let selected = provider.reasoning_effort();
    assert_eq!(selected.as_deref(), Some("low"));

    let request = OpenAIProvider::build_response_request(
        "gpt-5.6-sol",
        "system".to_string(),
        &[],
        &[],
        false,
        Some(DEFAULT_MAX_OUTPUT_TOKENS),
        selected.as_deref(),
        None,
        None,
        None,
        None,
    );
    assert_eq!(request["reasoning"]["effort"], serde_json::json!("low"));

    provider.set_reasoning_effort("high").unwrap();
    assert_eq!(provider.reasoning_effort().as_deref(), Some("high"));
    jcode_base::auth::codex::set_active_account_override(None);
}

#[test]
fn response_request_places_instructions_by_model() {
    use serde_json::json;

    let system = "Base instructions\n\nProject-specific overlay";
    let history = [
        json!({"role": "user", "content": "first turn"}),
        json!({"role": "assistant", "content": "first reply"}),
        json!({"role": "user", "content": "follow-up"}),
    ];
    for (model, developer_first) in [
        ("gpt-6.3-astra", true),
        ("gpt-6.3-astra-2026-12-01", true),
        ("gpt-6.3-astral", false),
        ("gpt-6.2-astra", true),
        ("gpt-6.2-sol", true),
        ("gpt-6.1-astra", false),
        ("gpt-6.1-sol", false),
        ("gpt-5.4", false),
    ] {
        for oauth in [false, true] {
            let request = OpenAIProvider::build_response_request(
                model,
                system.into(),
                &history,
                &[],
                oauth,
                None,
                None,
                None,
                None,
                None,
                None,
            );
            let input = request["input"].as_array().unwrap();
            if developer_first {
                assert_eq!(request["instructions"], "", "{model}, oauth={oauth}");
                let (first, rest) = input.split_first().unwrap();
                assert_eq!(first["role"], "developer", "{model}, oauth={oauth}");
                let content = &first["content"];
                assert!(
                    content == system
                        || content == &json!([{"type": "input_text", "text": system}]),
                    "unexpected developer content for {model}, oauth={oauth}: {content}"
                );
                assert_eq!(rest, &history, "{model}, oauth={oauth}");
            } else {
                assert_eq!(request["instructions"], system, "{model}, oauth={oauth}");
                assert_eq!(input.as_slice(), &history, "{model}, oauth={oauth}");
            }
        }
    }
}

/// Regression guard for issue #203: prompt overlays (`AGENTS.md`,
/// `.jcode/prompt-overlay.md`) were silently dropped in ChatGPT/Codex OAuth
/// mode because the provider replaced the caller's fully-built system prompt
/// with a hardcoded ChatGPT instruction block. The composed system prompt must
/// reach the Responses API verbatim in *both* ChatGPT-OAuth and API-key modes,
/// otherwise user boot instructions are counted in prompt accounting but never
/// actually sent.
#[test]
fn test_build_response_request_passes_system_prompt_through_verbatim() {
    let system = "BASE PROMPT\n\n# Project Instructions (AGENTS.md)\nmarker-xyz";

    for is_chatgpt_mode in [true, false] {
        let request = OpenAIProvider::build_response_request(
            "gpt-5.4",
            system.to_string(),
            &[],
            &[],
            is_chatgpt_mode,
            Some(DEFAULT_MAX_OUTPUT_TOKENS),
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(
            request["instructions"],
            serde_json::json!(system),
            "system prompt must not be rewritten (is_chatgpt_mode={is_chatgpt_mode})"
        );
    }
}

#[test]
fn gpt_6_2_places_stable_instructions_before_conversation() {
    for chatgpt in [true, false] {
        let input = vec![serde_json::json!({"role":"user", "content":"hello"})];
        let request = OpenAIProvider::build_response_request(
            "gpt-6.2-sol",
            "system marker".into(),
            &input,
            &[],
            chatgpt,
            None,
            None,
            None,
            Some("session"),
            None,
            None,
        );
        assert!(request.get("instructions").is_none() || request["instructions"] == "");
        assert_eq!(request["input"][0]["role"], "developer");
        assert_eq!(request["input"][0]["content"], "system marker");
        assert_eq!(request["input"][1], input[0]);
    }
}

#[tokio::test]
async fn openai_62_defaults_to_low_without_allowing_explicit_none() {
    let provider = OpenAIProvider::new_browser_only();
    for model in ["gpt-6.2-sol", "gpt-6.2-astra"] {
        *provider.model.write().await = model.into();
        let payload = || {
            provider
                .response_request_with_tier(model, &[][..], &[], "", true, None)
                .0
        };
        assert!(provider.set_reasoning_effort("none").is_err());
        provider.set_reasoning_effort("high").unwrap();
        assert_eq!(payload()["reasoning"]["effort"], "high");
        provider.set_reasoning_effort("").unwrap();
        assert_eq!(payload()["reasoning"]["effort"], "low");
    }
}

#[tokio::test]
async fn configured_swarm_root_effort_resolves_without_changing_stored_mode() {
    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let provider = OpenAIProvider::new_browser_only();
    *provider.model.write().await = "gpt-5.6".to_string();
    seed_model_efforts(&provider, "gpt-5.6", &["low", "medium", "high", "xhigh"]);
    {
        let mode = "swarm";
        provider.set_reasoning_effort(mode).unwrap();
        for (configured, expected) in [
            ("low", "low"),
            ("medium", "medium"),
            ("max", "xhigh"),
            ("none", "low"),
            ("minimal", "low"),
        ] {
            let effort =
                provider.api_reasoning_effort_with_swarm_root(Some(mode), Some(configured));
            assert_eq!(effort.as_deref(), Some(expected));
            let request = OpenAIProvider::build_response_request(
                "gpt-5.6",
                "system".into(),
                &[],
                &[],
                false,
                Some(DEFAULT_MAX_OUTPUT_TOKENS),
                effort.as_deref(),
                None,
                None,
                None,
                None,
            );
            assert_eq!(request["reasoning"]["effort"], expected);
            assert_eq!(provider.reasoning_effort().as_deref(), Some(mode));
        }
    }
    seed_model_efforts(&provider, "gpt-5.6", &["none", "low", "max"]);
    {
        let mode = "swarm";
        let effort = provider.api_reasoning_effort_with_swarm_root(Some(mode), Some("none"));
        let request = OpenAIProvider::build_response_request(
            "gpt-5.6",
            "system".into(),
            &[],
            &[],
            false,
            Some(DEFAULT_MAX_OUTPUT_TOKENS),
            effort.as_deref(),
            None,
            None,
            None,
            None,
        );
        assert_eq!(request["reasoning"]["effort"], "none");
    }
    assert_eq!(
        provider
            .api_reasoning_effort_with_swarm_root(Some("high"), Some("low"))
            .as_deref(),
        Some("high")
    );
}

#[test]
fn configured_swarm_root_effort_reads_real_config() {
    // Run this single test in a child process so changing config cannot race
    // other provider tests or reuse an already-initialized global config cache.
    if jcode_env::var_os("JCODE_TEST_SWARM_ROOT_CHILD").is_none() {
        let output = jcode_env::command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env("JCODE_TEST_SWARM_ROOT_CHILD", "1")
            .env("JCODE_SWARM_ROOT_EFFORT", "low")
            .output()
            .expect("run isolated config test");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let provider = OpenAIProvider::new_browser_only();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        *provider.model.write().await = "gpt-5.6".into();
    });
    let home = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    seed_model_efforts(&provider, "gpt-5.6", &["none", "low", "max"]);
    {
        let (mode, expected) = ("swarm", "low");
        provider.set_reasoning_effort(mode).unwrap();
        let effort = provider.api_reasoning_effort(provider.reasoning_effort().as_deref());
        let request = OpenAIProvider::build_response_request(
            "gpt-5.6",
            "system".into(),
            &[],
            &[],
            false,
            Some(DEFAULT_MAX_OUTPUT_TOKENS),
            effort.as_deref(),
            None,
            None,
            None,
            None,
        );
        assert_eq!(request["reasoning"]["effort"], expected);
        assert_eq!(provider.reasoning_effort().as_deref(), Some(mode));
    }
}

#[test]
fn reasoning_effort_change_keeps_the_cacheable_prefix() {
    // OpenAI keys its prompt cache on the prefix and `prompt_cache_key`. An
    // effort change may only touch the `reasoning` field, never the routing
    // key, instructions, tools or input that make up the cached prefix.
    let input = [
        serde_json::json!({"role": "user", "content": "hello"}),
        serde_json::json!({"role": "assistant", "content": "hi"}),
    ];
    let tools = [serde_json::json!({"type": "function", "name": "bash"})];
    let build = |effort| {
        OpenAIProvider::build_response_request(
            "gpt-5.4",
            "system".to_string(),
            &input[..],
            &tools,
            false,
            Some(DEFAULT_MAX_OUTPUT_TOKENS),
            Some(effort),
            None,
            Some("session-a"),
            None,
            None,
        )
    };
    let mut low = build("low");
    let mut high = build("high");
    assert_ne!(low["reasoning"], high["reasoning"], "effort must be sent");
    low.as_object_mut().unwrap().remove("reasoning");
    high.as_object_mut().unwrap().remove("reasoning");
    assert_eq!(low, high, "only `reasoning` may differ between efforts");
    assert_eq!(high["prompt_cache_key"], "session-a");
}

#[test]
fn persistent_compacted_api_failover_keeps_tool_results_and_client_deadline() {
    let _guard = jcode_base::storage::lock_test_env();
    let model = "gpt-6.3-astra";
    let provider = OpenAIProvider::new(api_key_creds("sk-test-compacted"));
    provider.set_model(model).unwrap();
    provider.set_reasoning_effort("persistent").unwrap();
    let mut prompt = user_text("keep going");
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
        assistant_tool_use("call_1", "read", serde_json::json!({})),
        ChatMessage::tool_result("call_1", "already ran", false),
        user_text("retry interrupted execution"),
        prompt,
    ];
    let request = |history: &[ChatMessage]| {
        provider.response_request_for_model(model, history, &[], "instructions", false)
    };
    let first = request(&history);
    assert_eq!(first["reasoning"]["effort"], "max");
    assert!(!persistent_reasoning::enabled(&first));
    assert_eq!(first["tools"], serde_json::json!([]));
    let input = first["input"].as_array().unwrap();
    assert_eq!(input[1]["encrypted_content"], "opaque");
    assert_eq!(function_call_outputs(input, "call_1"), ["already ran"]);
    assert!(
        !input
            .iter()
            .any(|item| item["type"] == "configuration_update")
    );
    assert!(
        input[input.len() - 2]["content"]
            .as_str()
            .unwrap()
            .contains("2026-12-16T01:00:00")
    );
    history.push(assistant_tool_use("call_2", "read", serde_json::json!({})));
    history.push(ChatMessage::tool_result("call_2", "done", false));
    let next = request(&history);
    assert!(next["input"].as_array().unwrap().starts_with(input));
    assert_eq!(provider.reasoning_effort().as_deref(), Some("persistent"));
    provider.set_reasoning_effort("max").unwrap();
    let explicit_max = request(&history);
    assert_eq!(
        &explicit_max["input"].as_array().unwrap()[1..],
        build_responses_input(&history)
    );
}

#[tokio::test]
async fn persistent_switch_suspends_auto_compaction_only_for_clock_updates() {
    use serde_json::json;
    let _guard = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    set_test_snapcompact(home.path(), false);
    let model = "gpt-6.3-astra";
    let mut provider = OpenAIProvider::new(api_key_creds("sk-test-switch"));
    provider.native_compaction_mode = OpenAINativeCompactionMode::Auto;
    provider.native_compaction_threshold_tokens = 200_000;
    jcode_base::provider::populate_account_models_for_scope(
        &provider.catalog_scope(),
        vec![model.into()],
    );
    provider.set_model(model).unwrap();
    provider.set_reasoning_effort("persistent").unwrap();
    let mut history = vec![user_text("check")];
    let (fresh, _, _, _) = provider.response_request(&history, &[], "").await.unwrap();
    let auto = json!([{"type":"compaction", "compact_threshold":200_000}]);
    assert_eq!(fresh["context_management"], auto);
    assert_eq!(fresh["tools"], json!([{"type":"clock"}]));
    assert!(!provider.uses_jcode_compaction());

    // Switching a session with Opus output uses a tool update even without
    // an encrypted compaction item. The API rejects auto-compaction here.
    history.extend([
        assistant_tool_use("toolu_1", "read", json!({"file":"notes"})),
        ChatMessage::tool_result("toolu_1", "already read", false),
        user_text("keep going"),
    ]);
    let (switched, _, _, _) = provider.response_request(&history, &[], "").await.unwrap();
    assert!(switched.get("context_management").is_none());
    assert!(switched.get("reasoning").is_none());
    let input = switched["input"].as_array().unwrap();
    assert_eq!(function_call_outputs(input, "toolu_1"), ["already read"]);
    assert_eq!(
        input.last().unwrap(),
        &json!({
            "type":"configuration_update", "reasoning":fresh["reasoning"],
            "tools":{"add":[{"definition":{"type":"clock"}}]}
        })
    );
    assert!(provider.uses_jcode_compaction());
    assert!(!provider.fork().uses_jcode_compaction());
    let oauth = provider.response_request_for_model(model, &history, &[], "", true);
    assert_eq!(oauth["context_management"], auto);
    assert!(provider.uses_jcode_compaction()); // preview did not reset the foreground hint

    let deadline = json!({"type":"reasoning_deadline","id":"rd_1","deadline":"2026-12-16T01:00:00Z","reason":"activated"});
    history.push(ChatMessage {
        role: Role::Assistant,
        content: vec![ContentBlock::ProviderNative {
            provider: jcode_message_types::provider_native::PROVIDER_NATIVE_OPENAI.into(),
            item: deadline.clone(),
        }]
        .into(),
        timestamp: None,
        tool_duration_ms: None,
    });
    history.push(user_text("next"));
    let (replay, _, _, _) = provider.response_request(&history, &[], "").await.unwrap();
    assert!(replay.get("context_management").is_none());
    assert!(replay["input"].as_array().unwrap().starts_with(input));
    assert_eq!(replay["input"][input.len()], deadline);
    assert!(provider.uses_jcode_compaction());
    provider.set_reasoning_effort("max").unwrap();
    let (max, _, _, _) = provider.response_request(&history, &[], "").await.unwrap();
    assert_eq!(max["context_management"], auto);
    assert!(!provider.uses_jcode_compaction());
}

#[test]
fn persistent_direct_repair_preserves_the_original_prompt_budget_and_wire_settings() {
    let _guard = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    for snapcompact in [true, false] {
        set_test_snapcompact(home.path(), snapcompact);
        check_persistent_direct_repair(snapcompact);
    }
}

fn set_test_snapcompact(home: &std::path::Path, enabled: bool) {
    std::fs::write(
        home.join("config.toml"),
        format!("[compaction]\nsnapcompact = {enabled}\n"),
    )
    .unwrap();
    jcode_base::config::invalidate_config_cache();
}

fn check_persistent_direct_repair(snapcompact: bool) {
    let model = "gpt-6.3-astra";
    let mut provider = OpenAIProvider::new(api_key_creds("sk-test-repair"));
    provider.native_compaction_mode = OpenAINativeCompactionMode::Auto;
    provider.native_compaction_threshold_tokens = 123_456;
    provider.set_model(model).unwrap();
    provider.set_reasoning_effort("persistent").unwrap();
    let mut prompt = user_text("read this");
    prompt.timestamp = Some("2026-12-15T01:00:00Z".parse().unwrap());
    let history = [
        prompt,
        assistant_tool_use(
            "call_time",
            "clock",
            serde_json::json!({"action":"curr_time"}),
        ),
        ChatMessage::tool_result("call_time", "2026-12-15T01:00:01Z", false),
        assistant_tool_use("call_1", "read", serde_json::json!({})),
        ChatMessage::tool_result("call_1", "already ran", false),
    ];
    let (mut wire, repair) =
        provider.prepare_response_request(model, &history, &[], "instructions", false);
    assert!(persistent_reasoning::enabled(&wire));
    assert!(wire.get("context_management").is_none());
    assert_eq!(wire["input"][2]["name"], "jcode_local_clock");
    assert_eq!(wire["input"][3]["call_id"], "call_time");
    let mut expected = wire.clone();
    let (mut codex, state, codex_repair) =
        provider.response_request_with_tier(model, &history, &[], "instructions", true, None);
    let started_at = history[0].timestamp.unwrap();
    assert_eq!(
        state,
        Some(jcode_message_types::PersistentTurnState::Persistent {
            started_at,
            deadline: started_at + chrono::Duration::hours(24),
        })
    );
    assert!(codex_repair.is_some());
    expected["input"] = codex["input"].take();
    expected["reasoning"] = serde_json::json!({"effort":"max","summary":"auto"});
    if !snapcompact {
        expected["context_management"] =
            serde_json::json!([{"type":"compaction","compact_threshold":123_456}]);
    }
    repair.unwrap().apply(&mut wire);
    assert_eq!(wire, expected);
    assert_eq!(provider.reasoning_effort().as_deref(), Some("persistent"));
}

#[test]
fn persistent_client_budget_keeps_the_wire_prefix_across_notifications() {
    let _guard = jcode_base::storage::lock_test_env();
    let model = "gpt-6.3-astra";
    let provider = OpenAIProvider::new(api_key_creds("sk-test-notifications"));
    provider.set_model(model).unwrap();
    provider.set_reasoning_effort("persistent").unwrap();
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
        assistant_tool_use("old", "read", serde_json::json!({})),
        ChatMessage::tool_result("old", "done", false),
        ChatMessage::user(jcode_base::todo::SWARM_PARALLELISM_NUDGE_MESSAGE),
    ];
    for oauth in [false, true] {
        let input = |history: &[ChatMessage]| {
            let stamped = ChatMessage::with_timestamps(history);
            let mut request =
                provider.response_request_for_model(model, &stamped, &[], "sys", oauth);
            assert_eq!(
                request["reasoning"]["effort"],
                if oauth { "disabled" } else { "max" }
            );
            std::mem::take(request["input"].as_array_mut().unwrap())
        };
        history.truncate(4);
        let first = input(&history);
        assert_eq!(
            first,
            input(&history),
            "a retry must not read the wall clock"
        );
        assert_eq!(first.len(), 6);
        assert!(first[2]["content"].as_str().unwrap().contains("24 hours"));
        assert_eq!(first[3]["type"], "function_call");
        assert_eq!(first[4]["type"], "function_call_output");
        let mut result = ChatMessage::tool_result("shot", "captured", false);
        result.content.push(ContentBlock::Image {
            media_type: "image/png".into(),
            data: "YXNk".into(),
        });
        history.extend([
            assistant_tool_use("shot", "read", serde_json::json!({})),
            result,
            ChatMessage::user("DM from maple: ready"),
            ChatMessage::user("Cross-swarm DM from maple (swarm 'test'): ready"),
            ChatMessage::user("broadcast from maple: ready"),
            ChatMessage::user("#builds from maple: ready"),
            ChatMessage::user("<system-reminder>check progress</system-reminder>"),
            ChatMessage::user("[System reminder: your previous response ended before completion]"),
        ]);
        let next = input(&history);
        assert!(next.starts_with(&first));
        assert_eq!(
            next.len(),
            first.len() + 9,
            "tool media and context must not renew a deadline"
        );
        history.push(user_text("legacy prompt with no timestamp"));
        let legacy = input(&history);
        assert!(legacy.starts_with(&next));
        assert_eq!(legacy.len(), next.len() + 2);
        assert_eq!(legacy, input(&history));
    }
}

#[test]
fn persistent_client_budget_does_not_shift_onto_discarded_compaction() {
    use jcode_base::provider::openai_request::OPENAI_ENCRYPTED_CONTENT_SAFE_MAX_CHARS;

    let mut discarded = user_text("summary");
    discarded.content.push(ContentBlock::OpenAICompaction {
        encrypted_content: "x".repeat(OPENAI_ENCRYPTED_CONTENT_SAFE_MAX_CHARS + 1),
    });
    let mut prompt = ChatMessage::user("# Notes from today: review the diff");
    prompt.timestamp = Some("2026-12-15T03:00:00Z".parse().unwrap());
    let messages = [discarded, prompt];
    let prefix = build_responses_input(&messages[..1]);
    assert_eq!(prefix.len(), 2);
    let mut input = build_responses_input(&messages);
    persistent_reasoning::insert_client_budgets(&mut input, &messages);
    assert!(input.starts_with(&prefix));
    assert_eq!(input.len(), 4);
    assert!(
        input[2]["content"]
            .as_str()
            .unwrap()
            .contains("2026-12-16T03:00:00")
    );
    assert_eq!(input[3]["role"], "user");
}

#[test]
fn persistent_astra_requests_replace_effort_with_clock_and_deadline() {
    let _guard = jcode_base::storage::lock_test_env();
    let model = "gpt-6.3-astra";
    let provider = OpenAIProvider::new(CodexCredentials {
        access_token: "test".into(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    });
    provider.set_model(model).unwrap();
    provider.set_reasoning_effort("").unwrap();
    assert_eq!(provider.reasoning_effort().as_deref(), Some("persistent"));
    for oauth in [false, true] {
        let req = provider.response_request_for_model(model, &[], &[], "", oauth);
        if oauth {
            assert_eq!(req["reasoning"]["effort"], "disabled");
            assert!(req["reasoning"].get("experimental").is_none());
            assert!(
                req["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|t| t["type"] != "clock")
            );
            let mut user = ChatMessage::user("start");
            user.timestamp = Some("2026-01-01T00:00:00Z".parse().unwrap());
            let call = assistant_tool_use("call_time", "clock", serde_json::json!({}));
            let result = ChatMessage::tool_result("call_time", "noon", false);
            let req =
                provider.response_request_for_model(model, &[user, call, result], &[], "", oauth);
            assert!(
                req["input"][0]["content"]
                    .as_str()
                    .unwrap()
                    .contains("2026-01-02T00:00:00")
            );
            continue;
        }
        for mode in [
            OpenAITransportMode::Auto,
            OpenAITransportMode::WebSocket,
            OpenAITransportMode::HTTPS,
        ] {
            assert!(matches!(mode.for_request(&req), OpenAITransportMode::HTTPS));
            assert_eq!(
                mode.for_request(&serde_json::json!({"reasoning":{"effort":"max"}}))
                    .as_str(),
                mode.as_str()
            );
        }
        assert_eq!(
            req["reasoning"],
            serde_json::json!({"experimental":{"persistent":{"deadline":"24h"}}})
        );
        assert!(
            req["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["type"] == "clock")
        );
    }
    provider.set_reasoning_effort("low").unwrap();
    assert_eq!(provider.reasoning_effort().as_deref(), Some("low"));
    let req = provider.response_request_for_model(model, &[], &[], "", false);
    assert_eq!(req["reasoning"]["effort"], "low");
    provider.set_reasoning_effort("").unwrap();
    provider.set_model("gpt-6-astra").unwrap();
    assert_eq!(provider.reasoning_effort().as_deref(), Some("low"));
    assert_eq!(provider.effective_effort_for_model("gpt-5-pro"), None);
    assert!(provider.set_reasoning_effort("persistent").is_err());
}
