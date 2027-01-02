#[test]
fn run_turn_tool_call_detection_only_looks_at_new_messages() {
    use crate::message::{ContentBlock, Role};
    let stored = |content: Vec<ContentBlock>| crate::session::StoredMessage {
        memory: None,
        codemode: None,
        ask: None,
        attachment_data: None,
        id: "m".into(),
        role: Role::Assistant,
        content: content.into(),
        display_role: None,
        author: None,
        timestamp: None,
        tool_started_at_ms: None,
        tool_duration_ms: None,
        attempts_without_usage: None,
        token_usage: None,
    };
    let text = || ContentBlock::Text {
        text: "nothing to do".into(),
        cache_control: None,
    };
    let tool = || ContentBlock::ToolUse {
        id: "t".into(),
        name: "bash".into(),
        input: serde_json::json!({}),
        thought_signature: None,
    };
    let history = vec![stored(vec![tool()]), stored(vec![text()])];
    assert!(!todo_followup::run_turn_had_tool_calls(history.get(2..)));
    let mut with_tool = history.clone();
    with_tool.push(stored(vec![tool()]));
    assert!(todo_followup::run_turn_had_tool_calls(with_tool.get(2..)));
    assert!(todo_followup::run_turn_had_tool_calls(history.get(9..)));
    // A turn whose only call was its `user_response` answer made no progress.
    let answer = ContentBlock::ToolUse {
        id: "a".into(),
        name: "user_response".into(),
        input: serde_json::json!({"content": "done"}),
        thought_signature: None,
    };
    let answered = [stored(vec![answer])];
    assert!(!todo_followup::run_turn_had_tool_calls(answered.get(0..)));
}
