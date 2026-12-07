//! Stored memory injections are transcript rows, not client-only notices.

use super::*;

fn user(text: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text {
        text: text.to_string(),
        cache_control: None,
    }]
}

#[test]
fn a_stored_memory_injection_renders_before_the_message_it_preceded() {
    let mut session = Session::create_with_id("session_memory_render_rows".to_string(), None, None);
    session.add_message(Role::User, user("first prompt"));
    session.record_memory_injection(
        "🧠 auto-recalled 2 memories".to_string(),
        "- [fact] the build uses mold\n- [pref] terse replies".to_string(),
        2,
        5,
        Vec::new(),
        Vec::new(),
    );
    session.add_message(Role::User, user("second prompt"));

    let rendered = render_messages(&session);
    let rows: Vec<_> = rendered
        .iter()
        .map(|row| (row.role.as_str(), row.content.as_str()))
        .collect();
    let memory = rendered
        .iter()
        .position(|row| row.role == "memory")
        .expect("the injection is a transcript row");
    let second = rendered
        .iter()
        .position(|row| row.role == "user" && row.content == "second prompt")
        .expect("second prompt renders");
    assert!(
        memory < second,
        "the row stays where it was injected: {rows:?}"
    );
    assert_eq!(
        rendered[memory].content,
        "auto-recalled 2 memories\n\n- [fact] the build uses mold\n- [pref] terse replies"
    );
}

#[test]
fn stored_memory_entries_survive_reload_for_injections_and_tool_rows() {
    let item = |content: &str| jcode_session_types::MemoryDisplayItem {
        id: format!("mem_{}", content.len()),
        category: "fact".into(),
        content: content.into(),
        tags: Vec::new(),
        updated_at: None,
        scope: None,
        relevance: None,
    };
    let numbered = "Deploy order:\n1. build\n2. test";
    let mut session =
        Session::create_with_id("session_memory_render_items".to_string(), None, None);
    session.record_memory_injection(
        "summary".to_string(),
        format!("## Facts\n1. {numbered}\n2. Second"),
        2,
        0,
        Vec::new(),
        vec![item(numbered), item("Second")],
    );
    let recalled = jcode_session_types::MemoryDisplay {
        action: jcode_session_types::MemoryDisplayAction::Recalled,
        query: None,
        items: vec![item(numbered)],
    };
    session.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "recall".to_string(),
            name: "memory".to_string(),
            input: serde_json::json!({"action": "recall"}),
            thought_signature: None,
        }],
    );
    session.add_tool_result(
        vec![ContentBlock::ToolResult {
            tool_use_id: "recall".into(),
            content: format!("Recent memories:\n## Facts\n1. {numbered}"),
            is_error: None,
        }],
        1,
        None,
        None,
        Some(Box::new(recalled.clone())),
    );
    let rendered = render_messages(&session);
    let injection = rendered.iter().find(|row| row.role == "memory").unwrap();
    let injected = injection.memory.as_ref().expect("injection entries");
    assert_eq!(
        injected.action,
        jcode_session_types::MemoryDisplayAction::AutoRecalled
    );
    assert_eq!(injected.items.len(), 2);
    assert_eq!(injected.items[0].content, numbered);
    let tool_row = rendered.iter().find(|row| row.role == "tool").unwrap();
    assert_eq!(tool_row.memory.as_deref(), Some(&recalled));
    // Both survive the stored form a reload reads.
    let stored = session.messages.last().unwrap();
    let stored: jcode_session_types::StoredMessage =
        serde_json::from_value(serde_json::to_value(stored).unwrap()).unwrap();
    assert_eq!(stored.memory.as_deref(), Some(&recalled));
    let injection = &session.memory_injections[0];
    let injection: jcode_session_types::StoredMemoryInjection =
        serde_json::from_value(serde_json::to_value(injection).unwrap()).unwrap();
    assert_eq!(injection.items.len(), 2);
}

#[test]
fn an_injection_without_display_text_is_only_its_label() {
    let mut session =
        Session::create_with_id("session_memory_render_label".to_string(), None, None);
    session.record_memory_injection(
        "summary".to_string(),
        "   ".to_string(),
        1,
        0,
        Vec::new(),
        Vec::new(),
    );

    let rendered = render_messages(&session);
    assert_eq!(rendered.len(), 1);
    assert_eq!(rendered[0].role, "memory");
    assert_eq!(rendered[0].content, "auto-recalled 1 memory");
}

#[test]
fn injections_hidden_behind_the_compacted_window_are_not_resurrected() {
    let mut session =
        Session::create_with_id("session_memory_render_compacted".to_string(), None, None);
    session.record_memory_injection(
        "summary".to_string(),
        "- [fact] old".to_string(),
        1,
        0,
        Vec::new(),
        Vec::new(),
    );
    session.add_message(Role::User, user("old prompt"));
    session.add_message(Role::User, user("new prompt"));
    session.compaction = Some(
        StoredCompactionState {
            summary_text: "older turns".to_string(),
            plan_context: None,
            openai_encrypted_content: None,
            snapcompact: None,
            covers_up_to_turn: 1,
            original_turn_count: 2,
            compacted_count: 1,
        }
        .into(),
    );

    let (limited, _, _) = render_messages_and_images_with_compacted_history(&session, 0);
    assert!(
        limited.iter().all(|row| row.role != "memory"),
        "a window that starts after the injection must not show it: {limited:?}"
    );
}

/// Recall belongs to a human turn. Typed notification rows wake the model
/// without one, whatever their text says.
#[test]
fn only_typed_notification_rows_make_a_turn_notification_only() {
    use jcode_session_types::{StoredDisplayRole as Role_, WakeKind};

    let notice = |session: &mut Session, role: Role_, text: &str| {
        session.add_message_with_display_role(Role::User, user(text), Some(role));
    };
    let mut session = Session::create_with_id("session_notification_turn".to_string(), None, None);
    assert!(!session.ends_with_notification_only_turn(), "empty");
    notice(&mut session, Role_::System, "initial context");
    assert!(
        !session.ends_with_notification_only_turn(),
        "no model reply yet: nothing woke the model"
    );

    session.add_message(Role::User, user("human prompt"));
    assert!(!session.ends_with_notification_only_turn(), "human prompt");

    session.add_message(Role::Assistant, user("done"));
    for role in [
        Role_::System,
        Role_::BackgroundTask,
        Role_::FileActivity,
        Role_::AutomaticWake(WakeKind::WorkerReported.into()),
        Role_::AutomaticWake(WakeKind::TodoReminder.into()),
    ] {
        notice(
            &mut session,
            role,
            "<system-reminder>\nuntyped text\n</system-reminder>",
        );
        assert!(session.ends_with_notification_only_turn(), "{role:?}");
    }

    // The same words typed as a human row are a human turn.
    session.add_message(
        Role::User,
        user("Agent sauropod finished with status failed."),
    );
    assert!(!session.ends_with_notification_only_turn(), "human text");

    // A human row bundled with notifications keeps the turn human, in either order.
    session.add_message(Role::Assistant, user("ack"));
    notice(&mut session, Role_::System, "notice");
    session.add_message(Role::User, user("decide: ship it"));
    assert!(
        !session.ends_with_notification_only_turn(),
        "notice then human"
    );
    session.add_message(Role::Assistant, user("ack"));
    session.add_message(Role::User, user("decide: ship it"));
    notice(&mut session, Role_::System, "notice");
    assert!(
        !session.ends_with_notification_only_turn(),
        "human then notice"
    );

    // A notice injected after a tool result (the 06:57 background completion)
    // is still a wake: the result row carries no human text.
    session.add_message(Role::Assistant, user("ack"));
    session.add_message(
        Role::User,
        vec![ContentBlock::ToolResult {
            tool_use_id: "call_1".to_string(),
            content: "ok".to_string(),
            is_error: None,
        }],
    );
    assert!(
        !session.ends_with_notification_only_turn(),
        "bare tool result"
    );
    notice(
        &mut session,
        Role_::BackgroundTask,
        "**Background task** done",
    );
    assert!(
        session.ends_with_notification_only_turn(),
        "notice after tool result"
    );
    session.add_message(Role::User, user("decide: ship it"));
    assert!(
        !session.ends_with_notification_only_turn(),
        "human after tool result"
    );

    // A relayed human prompt is not a notification.
    session.add_message(Role::Assistant, user("ack"));
    notice(&mut session, Role_::JarvisUser, "relayed prompt");
    assert!(!session.ends_with_notification_only_turn(), "jarvis user");
}
