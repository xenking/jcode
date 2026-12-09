//! Request-only user messages can merge into the last persisted user message.
//! The cache boundary is a block within that message, not its JSON envelope.

use super::*;
use jcode_message_types::{ContentBlock, Message, Role};

#[test]
fn live_tail_placeholder_keeps_boundary_after_historical_placeholder() {
    let assistant_call = |id: &str| Message {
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
    };
    let history = vec![
        Message::user("start"),
        assistant_call("old"),
        Message::user("continue"),
        assistant_call("live"),
    ];
    let wire = serde_json::to_value(format_messages_for_request(
        &history,
        false,
        &[],
        false,
        "",
        false,
    ))
    .unwrap();
    let messages = wire.as_array().unwrap();
    assert_eq!(messages[2]["content"][0]["tool_use_id"], "old");
    assert_eq!(messages[4]["content"][0]["tool_use_id"], "live");
    assert!(messages[4]["content"][0].get("cache_control").is_none());
    assert!(messages[3]["content"][0].get("cache_control").is_some());
}

#[test]
fn historical_displaced_placeholder_does_not_pin_cache() {
    let mut displaced = Message::user("");
    displaced.content = vec![ContentBlock::ToolResult {
        tool_use_id: "old".into(),
        content: history_repair::DISPLACED_TOOL_RESULT_TEXT.into(),
        is_error: Some(true),
    }]
    .into();
    let call = Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "old".into(),
            name: "read".into(),
            input: json!({}),
            thought_signature: None,
        }]
        .into(),
        timestamp: None,
        tool_duration_ms: None,
    };
    let history = vec![
        Message::user("start"),
        call,
        displaced,
        Message::assistant_text("done"),
        Message::user("next"),
    ];
    let wire = serde_json::to_value(format_messages_for_request(
        &history,
        false,
        &[],
        false,
        "",
        false,
    ))
    .unwrap();
    assert!(wire[4]["content"][0].get("cache_control").is_some());
    assert_eq!(
        wire[2]["content"][0]["content"],
        history_repair::DISPLACED_TOOL_RESULT_TEXT
    );
}

fn text_msg(role: Role, text: &str) -> Message {
    Message {
        role,
        content: vec![ContentBlock::Text {
            text: text.to_string(),
            cache_control: None,
        }]
        .into(),
        timestamp: None,
        tool_duration_ms: None,
    }
}

/// A realistic warm conversation: user/assistant turns ending on a user message.
fn base_conversation() -> Vec<Message> {
    vec![
        text_msg(Role::User, "Q1"),
        text_msg(Role::Assistant, "A1"),
        text_msg(Role::User, "Q2"),
        text_msg(Role::Assistant, "A2"),
        text_msg(Role::User, "Q3"),
    ]
}

/// Returns the indices of ApiMessages that carry a cache_control breakpoint,
/// paired with the role of that message.
fn breakpoint_anchors(messages: &[ApiMessage]) -> Vec<(usize, String)> {
    messages
        .iter()
        .enumerate()
        .filter_map(|(i, msg)| {
            let has_bp = msg.content.iter().any(|block| {
                matches!(
                    block,
                    ApiContentBlock::Text {
                        cache_control: Some(_),
                        ..
                    } | ApiContentBlock::ToolUse {
                        cache_control: Some(_),
                        ..
                    } | ApiContentBlock::ToolResult {
                        cache_control: Some(_),
                        ..
                    } | ApiContentBlock::Image {
                        cache_control: Some(_),
                        ..
                    }
                )
            });
            has_bp.then(|| (i, msg.role.clone()))
        })
        .collect()
}

/// Serialize only the prefix up to and including the last marked block.
fn cached_prefix_json(messages: &[ApiMessage]) -> String {
    let last_bp = breakpoint_anchors(messages)
        .last()
        .map(|(idx, _)| *idx)
        .expect("expected at least one cache breakpoint");
    let mut prefix = messages[..=last_bp].to_vec();
    let blocks = &mut prefix[last_bp].content;
    let end = blocks
        .iter_mut()
        .rposition(|block| {
            block
                .cache_control_mut()
                .is_some_and(|control| control.is_some())
        })
        .unwrap();
    blocks.truncate(end + 1);
    serde_json::to_string(&prefix).expect("serialize cached prefix")
}

fn formatted_with_breakpoints(messages: &[Message]) -> Vec<ApiMessage> {
    format_messages_for_request(messages, false, &[], false, "", false)
}

#[test]
fn breakpoints_cover_latest_user_and_prior_request_boundary() {
    let api = formatted_with_breakpoints(&base_conversation());
    let anchors = breakpoint_anchors(&api);
    assert_eq!(anchors, vec![(2, "user".into()), (4, "user".into())]);
}

#[test]
fn trailing_memory_message_does_not_move_breakpoints() {
    let base = base_conversation();
    let mut with_memory = base.clone();
    with_memory.push(
        text_msg(
            Role::User,
            "<memory>relevant recall injected for this turn</memory>",
        )
        .into_request_only(),
    );

    let base_api = formatted_with_breakpoints(&base);
    let mem_api = formatted_with_breakpoints(&with_memory);

    let base_anchors = breakpoint_anchors(&base_api);
    let mem_anchors = breakpoint_anchors(&mem_api);

    assert_eq!(
        base_anchors, mem_anchors,
        "memory suffix moved the cache breakpoints: {base_anchors:?} -> {mem_anchors:?}"
    );
}

#[test]
fn cached_prefix_is_byte_identical_with_and_without_memory() {
    let base = base_conversation();
    let mut with_memory = base.clone();
    with_memory
        .push(text_msg(Role::User, "<memory>turn-specific recall</memory>").into_request_only());

    let base_prefix = cached_prefix_json(&formatted_with_breakpoints(&base));
    let mem_prefix = cached_prefix_json(&formatted_with_breakpoints(&with_memory));

    assert_eq!(
        base_prefix, mem_prefix,
        "the cached prefix span differs once memory is appended; cache would be invalidated"
    );
}

#[test]
fn different_memory_each_turn_keeps_identical_cached_prefix() {
    // Memory is appended after the marked history, even when it shares
    // the last user message's content array on the wire.
    let base = base_conversation();
    let cached = cached_prefix_json(&formatted_with_breakpoints(&base));

    for memory in [
        "<memory>recall A</memory>",
        "<memory>completely different recall B with more text</memory>",
        "",
    ] {
        let mut msgs = base.clone();
        if !memory.is_empty() {
            msgs.push(text_msg(Role::User, memory).into_request_only());
        }
        let candidate = cached_prefix_json(&formatted_with_breakpoints(&msgs));
        assert_eq!(
            cached, candidate,
            "memory variant {memory:?} changed the cached prefix span"
        );
    }
}

fn tool_def(name: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.to_string(),
        description: format!("{name} description"),
        input_schema: json!({"type":"object","properties":{}}),
        defer_loading: false,
    }
}

#[test]
fn format_tools_removes_top_level_combinators_for_anthropic_api() {
    let tool = ToolDefinition {
        name: "custom".to_string(),
        description: "schema compatibility regression".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "action": {"type": "string"},
                "nested_union": {
                    "anyOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]
                }
            },
            "required": ["action"],
            "oneOf": [
                {"type": "object", "properties": {"label": {"type": "string"}}},
                {"type": "object", "properties": {"task_id": {"type": "string"}}}
            ],
            "allOf": [
                {"type": "object", "properties": {"intent": {"type": "string"}}, "required": ["intent"]}
            ]
        }),
        defer_loading: false,
    };

    let formatted = format_tools(&[tool], false, false);
    let schema = &formatted[0].input_schema;
    for keyword in ["oneOf", "anyOf", "allOf"] {
        assert!(
            schema.get(keyword).is_none(),
            "Anthropic rejects top-level {keyword}: {schema}"
        );
    }
    for property in ["action", "nested_union", "label", "task_id", "intent"] {
        assert!(
            schema["properties"].get(property).is_some(),
            "missing merged property {property}: {schema}"
        );
    }
    assert!(
        schema["properties"]["nested_union"].get("anyOf").is_some(),
        "nested combinators remain supported and should not be flattened"
    );
    assert_eq!(schema["required"], json!(["action", "intent"]));
}

#[test]
fn oauth_format_tools_keeps_full_custom_toolset() {
    // Registry includes builtins (remapped) plus extra tools that must survive.
    let registry = vec![
        tool_def("bash"),
        tool_def("read"),
        tool_def("write"),
        tool_def("edit"),
        tool_def("glob"),
        tool_def("grep"),
        tool_def("subagent"),
        tool_def("websearch"),
        tool_def("webfetch"),
        tool_def("browser"),
        tool_def("codesearch"),
        tool_def("memory"),
    ];

    let formatted = format_tools(&registry, true, false);
    let names: Vec<&str> = formatted.iter().map(|t| t.name.as_str()).collect();

    // Builtins are present under their own Jcode names (no Claude Code rename).
    for builtin in ["bash", "read", "subagent", "write", "edit", "glob", "grep"] {
        assert!(
            names.contains(&builtin),
            "missing builtin {builtin} in {names:?}"
        );
    }
    // The previously-dropped custom tools are now forwarded.
    for custom in ["websearch", "webfetch", "browser", "codesearch", "memory"] {
        assert!(
            names.contains(&custom),
            "custom tool {custom} was dropped on OAuth; got {names:?}"
        );
    }
    // No duplicates from the registry.
    assert_eq!(names.iter().filter(|n| **n == "subagent").count(), 1);
    assert_eq!(names.iter().filter(|n| **n == "bash").count(), 1);
    assert_eq!(names.iter().filter(|n| **n == "read").count(), 1);
    for legacy in ["Bash", "Read", "Agent"] {
        assert!(
            !names.contains(&legacy),
            "legacy Claude Code name {legacy} sent"
        );
    }
}

#[test]
fn oauth_format_tools_drops_builtins_missing_from_registry() {
    // subagent and glob no longer exist in the registry, so the curated
    // Agent/Glob builtins must not be advertised (see #572).
    let registry = vec![
        tool_def("bash"),
        tool_def("read"),
        tool_def("write"),
        tool_def("edit"),
        tool_def("agentgrep"),
    ];
    let formatted = format_tools(&registry, true, false);
    let names: Vec<&str> = formatted.iter().map(|t| t.name.as_str()).collect();

    for ghost in ["Agent", "Glob", "Grep", "Skill", "subagent", "glob", "grep"] {
        assert!(
            !names.contains(&ghost),
            "advertised ghost builtin {ghost} without a backing registry tool: {names:?}"
        );
    }
    for present in ["bash", "read", "write", "edit", "agentgrep"] {
        assert!(names.contains(&present), "missing {present} in {names:?}");
    }
}

#[test]
fn oauth_format_tools_places_single_cache_breakpoint_on_last_tool() {
    let registry = vec![tool_def("bash"), tool_def("websearch")];
    let formatted = format_tools(&registry, true, false);
    let with_cache: Vec<&str> = formatted
        .iter()
        .filter(|t| t.cache_control.is_some())
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(with_cache.len(), 1, "expected exactly one cache breakpoint");
    assert_eq!(
        formatted.last().map(|t| t.name.as_str()),
        with_cache.first().copied(),
        "cache breakpoint must be on the final tool"
    );
}
