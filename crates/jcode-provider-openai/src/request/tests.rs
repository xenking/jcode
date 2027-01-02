use super::*;
use jcode_message_types::ToolDefinition;
use serde_json::json;

fn tool_call(id: &str) -> ChatMessage {
    ChatMessage {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: id.into(),
            name: "read".into(),
            input: json!({}),
            thought_signature: None,
        }]
        .into(),
        timestamp: None,
        tool_duration_ms: None,
    }
}

fn assert_responses_rounds_keep_dynamic_prefix(mut history: Vec<ChatMessage>) {
    use jcode_message_types::messages_with_dynamic_system_context;

    let input = |history: &[ChatMessage]| {
        build_responses_input(&messages_with_dynamic_system_context(
            history,
            "stable screen context",
        ))
    };
    let boundary = history.len();
    let mut previous = input(&history);
    assert!(
        previous[boundary]["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("stable screen context"))
    );
    for call_id in ["first", "second", "third"] {
        history.push(tool_call(call_id));
        history.push(ChatMessage::tool_result(call_id, "ok", false));
        let next = input(&history);
        assert_eq!(next.len(), previous.len() + 2);
        assert_eq!(
            serde_json::to_vec(&next[..previous.len()]).unwrap(),
            serde_json::to_vec(&previous).unwrap(),
        );
        previous = next;
    }
}

fn compacted_history() -> Vec<ChatMessage> {
    vec![ChatMessage {
        role: Role::User,
        content: vec![ContentBlock::OpenAICompaction {
            encrypted_content: "opaque".into(),
        }]
        .into(),
        timestamp: None,
        tool_duration_ms: None,
    }]
}

#[test]
fn responses_dynamic_context_after_native_compaction() {
    assert_responses_rounds_keep_dynamic_prefix(compacted_history());
}

#[test]
fn responses_dynamic_context_after_background_wake() {
    for mut history in [compacted_history(), Vec::new()] {
        history.push(ChatMessage::user(
            "<system-reminder>Background task finished.</system-reminder>",
        ));
        assert_responses_rounds_keep_dynamic_prefix(history);
    }
}

#[test]
fn relocated_outputs_are_not_logged_as_duplicates() {
    for messages in [
        vec![tool_call("a"), ChatMessage::tool_result("a", "real", false)],
        vec![tool_call("a")],
        vec![ChatMessage::tool_result("a", "real", false), tool_call("a")],
        vec![
            tool_call("a"),
            tool_call("b"),
            ChatMessage::tool_result("b", "second", false),
            ChatMessage::tool_result("a", "first", false),
        ],
    ] {
        let mut logs = Vec::new();
        let items = build_responses_input_with_logger(&messages, |_, message| {
            logs.push(message.to_string());
        });
        assert!(
            !logs.iter().any(|log| log.contains("duplicate tool output")),
            "{logs:?}"
        );
        let calls = messages
            .iter()
            .filter(|msg| msg.role == Role::Assistant)
            .count();
        assert_eq!(items.len(), calls * 2);
        let (pairs, remainder) = items.as_chunks::<2>();
        assert!(remainder.is_empty());
        for [call, output] in pairs {
            assert_eq!(call["type"], "function_call");
            assert_eq!(output["type"], "function_call_output");
            assert_eq!(call["call_id"], output["call_id"]);
        }
    }
}

#[test]
fn sanitized_call_ids_keep_distinct_outputs_and_do_not_renumber_history() {
    let mut messages = vec![
        tool_call("a.b"),
        ChatMessage::tool_result("a.b", "first", false),
        tool_call("a_b"),
        ChatMessage::tool_result("a_b", "second", false),
    ];
    let prefix = build_responses_input(&messages);
    messages.extend([
        tool_call("a_b_1"),
        ChatMessage::tool_result("a_b_1", "third", false),
    ]);
    let items = build_responses_input(&messages);
    assert_eq!(&items[..4], prefix.as_slice());
    assert_eq!(items.len(), 6);
    let mut seen = HashSet::new();
    for (pair, output) in items
        .as_chunks::<2>()
        .0
        .iter()
        .zip(["first", "second", "third"])
    {
        let id = pair[0]["call_id"].as_str().unwrap();
        assert!(seen.insert(id));
        assert_eq!(sanitize_tool_id(id), id);
        assert_eq!(pair[1]["call_id"], id);
        assert_eq!(pair[1]["output"], output);
    }
}

#[test]
fn repeated_tool_result_is_filtered_before_reordering_without_changing_input() {
    let mut messages = vec![
        ChatMessage::user("Run the tool"),
        tool_call("call_1"),
        ChatMessage::tool_result("call_1", "original", false),
    ];
    let first = build_responses_input(&messages);
    messages.push(ChatMessage::tool_result("call_1", "duplicate", false));
    let mut logs = Vec::new();
    let second = build_responses_input_with_logger(&messages, |_, message| {
        logs.push(message.to_string());
    });
    assert_eq!(
        serde_json::to_vec(&first).unwrap(),
        serde_json::to_vec(&second).unwrap(),
    );
    assert!(
        logs.iter()
            .any(|message| message.contains("Filtered 1 orphaned tool result"))
    );
    assert!(
        !logs
            .iter()
            .any(|message| message.contains("duplicate tool output"))
    );
}

#[test]
fn build_tools_flattens_allof_schema_for_openai() {
    let defs = vec![ToolDefinition {
        name: "read".to_string(),
        description: "Read params".to_string(),
        input_schema: json!({
            "allOf": [
                {
                    "type": "object",
                    "properties": {
                        "file_path": { "type": "string" }
                    },
                    "required": ["file_path"]
                },
                {
                    "type": "object",
                    "properties": {
                        "start_line": { "type": "integer" }
                    }
                }
            ]
        }),
        defer_loading: false,
    }];

    let api_tools = build_tools(&defs);
    let parameters = &api_tools[0]["parameters"];

    assert!(parameters.get("allOf").is_none());
    assert_eq!(parameters["type"], json!("object"));
    assert_eq!(
        parameters["properties"]["file_path"]["type"],
        json!("string")
    );
    assert_eq!(
        parameters["properties"]["start_line"]["type"],
        json!(["integer", "null"])
    );
}

#[test]
fn build_responses_input_logs_oversized_native_compaction() {
    let oversized = "x".repeat(OPENAI_ENCRYPTED_CONTENT_SAFE_MAX_CHARS + 1);
    let messages = vec![ChatMessage {
        role: Role::User,
        content: vec![ContentBlock::OpenAICompaction {
            encrypted_content: oversized,
        }]
        .into(),
        timestamp: None,
        tool_duration_ms: None,
    }];
    let mut logs = Vec::new();

    let items = build_responses_input_with_logger(&messages, |level, message| {
        logs.push((level, message.to_string()));
    });

    assert!(items.iter().any(|item| {
        item.get("type").and_then(|v| v.as_str()) == Some("message")
            && item.get("role").and_then(|v| v.as_str()) == Some("user")
    }));
    assert!(logs.iter().any(|(level, message)| {
        *level == OpenAiRequestLogLevel::Warn
            && message.contains("Dropping oversized native compaction payload")
    }));
}

#[test]
fn build_responses_input_replays_openai_reasoning_without_output_only_status() {
    let messages = vec![ChatMessage {
        role: Role::Assistant,
        content: vec![ContentBlock::OpenAIReasoning {
            id: "rs_123".to_string(),
            summary: vec!["Checked constraints.".to_string()],
            encrypted_content: Some("enc_reasoning".to_string()),
            status: Some("completed".to_string()),
        }]
        .into(),
        timestamp: None,
        tool_duration_ms: None,
    }];

    let items = build_responses_input(&messages);

    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["type"], json!("reasoning"));
    assert_eq!(items[0]["id"], json!("rs_123"));
    assert_eq!(items[0]["encrypted_content"], json!("enc_reasoning"));
    assert!(items[0].get("status").is_none());
    assert_eq!(
        items[0]["summary"],
        json!([{ "type": "summary_text", "text": "Checked constraints." }])
    );
}

#[test]
fn build_responses_input_replays_web_search_calls_and_downgrades_foreign_items() {
    let web_search_call = json!({
        "type": "web_search_call", "id": "ws_1", "status": "completed",
        "action": {"type": "search", "query": "jcode"}
    });
    let messages = vec![ChatMessage {
        role: Role::Assistant,
        content: vec![
            ContentBlock::ProviderNative {
                provider: "openai".to_string(),
                item: web_search_call.clone(),
            },
            ContentBlock::ProviderNative {
                provider: "anthropic".to_string(),
                item: json!({"type": "web_search_tool_result", "tool_use_id": "s", "content": [
                    {"type": "web_search_result", "url": "https://a.example", "title": "A", "encrypted_content": "ENC"}
                ]}),
            },
        ].into(),
        timestamp: None,
        tool_duration_ms: None,
    }];

    let items = build_responses_input(&messages);

    assert_eq!(items.len(), 2);
    assert_eq!(items[0], web_search_call);
    assert_eq!(items[1]["type"], json!("message"));
    let text = items[1]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("https://a.example"), "{text}");
    assert!(!text.contains("ENC"));
}

/// Integration-level regression test for issue #687: the payload actually
/// sent to OpenAI must not carry `uniqueItems`.
///
/// The schema-level tests in `jcode-provider-core` cover normalization, but
/// the bug was that this whole request got rejected, so the guarantee is
/// worth asserting on the real tool payload, including after the strict
/// pass runs on top.
#[test]
fn build_tools_strips_unique_items_from_the_request_payload() {
    // The reporter's MCP schema (@tubealfred/mcp youtube_*_batch).
    let defs = vec![ToolDefinition {
        name: "mcp__tubealfred__youtube_channels_batch".to_string(),
        description: "Batch fetch channels".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": 1,
                    "maxItems": 50,
                    "uniqueItems": true
                },
                "fields": { "type": ["string", "null"] }
            },
            "required": ["ids"]
        }),
        defer_loading: false,
    }];

    let api_tools = build_tools(&defs);
    let payload = serde_json::to_string(&api_tools).expect("serialize tools");
    assert!(
        !payload.contains("uniqueItems"),
        "the serialized request must not contain a keyword OpenAI rejects: {payload}"
    );

    // The tool is still usable: the parameter and its supported
    // constraints survive, so stripping did not gut the schema.
    let parameters = &api_tools[0]["parameters"];
    assert_eq!(parameters["properties"]["ids"]["type"], json!("array"));
    assert_eq!(
        parameters["properties"]["ids"]["items"]["type"],
        json!("string")
    );
    assert_eq!(parameters["properties"]["ids"]["minItems"], json!(1));
    assert_eq!(parameters["properties"]["ids"]["maxItems"], json!(50));
    assert!(
        parameters["required"]
            .as_array()
            .expect("required array")
            .contains(&json!("ids")),
        "ids must stay required"
    );
}

fn deferred_def(name: &str) -> ToolDefinition {
    ToolDefinition::new(name, "d", json!({"type":"object","properties":{}})).deferred()
}

fn msg(role: Role, content: Vec<ContentBlock>) -> ChatMessage {
    ChatMessage {
        role,
        content: content.into(),
        timestamp: None,
        tool_duration_ms: None,
    }
}

#[test]
fn build_tools_omits_deferred_definitions() {
    let defs = vec![
        ToolDefinition::new("bash", "b", json!({"type":"object","properties":{}})),
        deferred_def("mcp__weather__forecast"),
    ];
    let tools = build_tools(&defs);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], json!("bash"));
}

#[test]
fn tool_reference_inserts_additional_tools_after_its_output() {
    let messages = vec![
        tool_call("call.1"),
        ChatMessage::tool_result("call.1", "other", false),
        msg(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "mcp_search".into(),
                input: json!({"query": "weather"}),
                thought_signature: None,
            }],
        ),
        msg(
            Role::User,
            vec![
                ContentBlock::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: "found".into(),
                    is_error: None,
                },
                ContentBlock::ToolReference {
                    tool_use_id: "call_1".into(),
                    tool_name: "mcp__weather__forecast".into(),
                },
                ContentBlock::ToolReference {
                    tool_use_id: "call_1".into(),
                    tool_name: "mcp__gone__tool".into(),
                },
            ],
        ),
        msg(
            Role::User,
            vec![ContentBlock::Text {
                text: "go".into(),
                cache_control: None,
            }],
        ),
    ];
    let tools = vec![deferred_def("mcp__weather__forecast")];
    let mut input = build_responses_input(&messages);
    let before = input.clone();
    insert_additional_tools(&mut input, &messages, &tools);

    assert_eq!(input.len(), before.len() + 1);
    let pos = input
        .iter()
        .position(|item| item["type"] == json!("additional_tools"))
        .expect("additional_tools item");
    assert_eq!(input[pos - 1]["type"], json!("function_call_output"));
    assert_eq!(input[pos - 1]["output"], "found");
    assert_eq!(input[pos]["role"], json!("developer"));
    let loaded: Vec<&str> = input[pos]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(loaded, vec!["mcp__weather__forecast"]);
    assert_eq!(&input[..pos], &before[..pos]);
}

#[test]
fn responses_input_replays_persisted_deferred_schema() {
    let name = "mcp__weather__forecast";
    let original = deferred_def(name);
    let mut updated = original.clone();
    updated.description = "A different schema on reconnection".into();
    updated.input_schema = json!({"type":"object","properties":{"new_arg":{"type":"string"}}});
    let mut result = ChatMessage::tool_result("call_1", "found", false);
    result.content.push(ContentBlock::ToolReference {
        tool_use_id: "call_1".into(),
        tool_name: name.into(),
    });
    let mut blocks = result.content.to_vec();
    freeze_deferred_tools(&mut blocks, std::slice::from_ref(&original));
    result.content = blocks.into();
    let responses = |messages: &[ChatMessage], tools: &[ToolDefinition]| {
        let mut items = build_responses_input(messages);
        insert_additional_tools(&mut items, messages, tools);
        items
    };
    let history = vec![tool_call("call_1"), result];
    let first = responses(&history, &[original]);
    assert_eq!(first[2]["type"], "additional_tools");
    let mut restored: Vec<ChatMessage> =
        serde_json::from_slice(&serde_json::to_vec(&history).unwrap()).unwrap();
    restored.push(tool_call("call_2"));
    restored.push(ChatMessage::tool_result("call_2", "ok", false));
    for live in [vec![], vec![updated]] {
        let replay = responses(&restored, &live);
        assert_eq!(replay.len(), first.len() + 2);
        assert_eq!(
            serde_json::to_vec(&replay[..first.len()]).unwrap(),
            serde_json::to_vec(&first).unwrap(),
        );
    }
}

#[test]
fn tool_reference_without_deferred_definition_is_ignored() {
    let messages = vec![msg(
        Role::User,
        vec![ContentBlock::ToolReference {
            tool_use_id: "call_1".into(),
            tool_name: "mcp__weather__forecast".into(),
        }],
    )];
    let mut input = build_responses_input(&messages);
    let before = input.clone();
    insert_additional_tools(&mut input, &messages, &[]);
    assert_eq!(input, before);
}
