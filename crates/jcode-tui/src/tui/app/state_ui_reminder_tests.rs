use super::*;

#[test]
fn stored_actionable_reminders_render_as_short_system_notices() {
    let prefix = "You have 1 incomplete todo. Continue working, or update the todo tool.\nActionable todos:\n- capture: \"Capture input\"";
    for suffix in [
        "",
        "\nLeave todos waiting on still-running background tasks alone until their dependencies finish. Leave todos marked Absolutely requires user action alone until the user performs the required action and the condition is cleared. Continue independent actionable work.",
        "\nLeave todos marked Completely blocked alone until the condition is cleared. Continue independent actionable work.",
    ] {
        let stored = crate::session::StoredMessage {
            memory: None,
            codemode: None,
            ask: None,
            attachment_data: None,
            id: "saved-reminder".into(),
            role: Role::User,
            content: vec![crate::message::ContentBlock::Text {
                text: format!("{prefix}{suffix}"),
                cache_control: None,
            }]
            .into(),
            display_role: None,
            timestamp: None,
            tool_duration_ms: None,
            token_usage: None,
        };
        let display = display_message_from_stored_message(&stored)
            .expect("restored reminder should have a compact notice");
        assert_eq!(display.role, DisplayMessage::system(String::new()).role);
        assert_eq!(display.content, "Auto-poking: incomplete todos...");
    }
}

#[test]
fn interruption_notices_never_display_as_user_prompts() {
    let stored = |display_role, text: String| crate::session::StoredMessage {
        memory: None,
        codemode: None,
        ask: None,
        attachment_data: None,
        id: "skip-notice".into(),
        role: Role::User,
        content: vec![crate::message::ContentBlock::Text {
            text,
            cache_control: None,
        }]
        .into(),
        display_role,
        timestamp: None,
        tool_duration_ms: None,
        token_usage: None,
    };
    let notice = jcode_session_types::interruption_notice_text(2);
    let typed = display_message_from_stored_message(&stored(
        Some(crate::session::StoredDisplayRole::InterruptionNotice),
        notice.clone(),
    ))
    .expect("typed notice renders");
    assert_eq!(typed.role, DisplayMessage::system(String::new()).role);
    assert_eq!(typed.content, notice);
    let legacy = display_message_from_stored_message(&stored(None, notice.clone()))
        .expect("legacy notice renders");
    assert_eq!(legacy.role, DisplayMessage::system(String::new()).role);
    assert_eq!(legacy.content, notice);
}
