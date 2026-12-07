use super::*;
use crate::session::{StoredDisplayRole, is_visible_conversation_message};

fn text(value: &str) -> ContentBlock {
    ContentBlock::Text {
        text: value.into(),
        cache_control: None,
    }
}

fn session_with_skipped_tools() -> Session {
    let mut session = Session::create_with_id("interruption-notice".into(), None, None);
    session.add_message(Role::User, vec![text("run the tools")]);
    session.add_message(Role::Assistant, vec![text("working")]);
    session.add_message_with_display_role(
        Role::User,
        vec![text(&jcode_session_types::interruption_notice_text(2))],
        Some(StoredDisplayRole::InterruptionNotice),
    );
    session.add_message(Role::Assistant, vec![text("resumed")]);
    session
}

#[test]
fn interruption_notice_renders_as_its_own_role_not_a_user_turn() {
    let session = session_with_skipped_tools();
    let rows: Vec<(String, String)> = render_messages(&session)
        .into_iter()
        .map(|row| (row.role, row.content))
        .collect();
    assert_eq!(
        rows,
        [
            ("user".into(), "run the tools".into()),
            ("assistant".into(), "working".into()),
            (
                "interruption_notice".into(),
                jcode_session_types::interruption_notice_text(2)
            ),
            ("assistant".into(), "resumed".into()),
        ]
    );
}

#[test]
fn interruption_notice_keeps_the_provider_facing_user_record_unchanged() {
    let session = session_with_skipped_tools();
    let notice = &session.messages[2];
    assert_eq!(notice.role, Role::User);
    assert_eq!(
        notice.display_role,
        Some(StoredDisplayRole::InterruptionNotice)
    );
    assert!(
        matches!(&notice.content[..], [ContentBlock::Text { text, .. }]
            if text == &jcode_session_types::interruption_notice_text(2))
    );
    // Clients must not count the notice as a human turn.
    assert!(!is_visible_conversation_message(notice));
}
