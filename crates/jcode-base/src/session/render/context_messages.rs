use crate::message::{ContentBlock, Role};

pub(super) fn is_internal_system_reminder(msg: &crate::session::StoredMessage) -> bool {
    msg.content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.trim_start()),
            _ => None,
        })
        .is_some_and(|text| text.starts_with("<system-reminder>"))
}

/// True when a stored user message is a synthetic auto-poke continuation
/// (incomplete-todos poke or todo confidence summary). These are persisted as
/// `Role::User` so the model treats them as a normal continuation turn, but
/// the live UI never shows them as user prompts (it shows an "Auto-poking..."
/// notice instead). Re-rendered history must not resurrect them as the user's
/// "last prompt" after a reload/resume/remote attach, so they render with the
/// system role.
pub(super) fn is_auto_poke_user_message(msg: &crate::session::StoredMessage) -> bool {
    matches!(msg.role, Role::User)
        && msg.display_role.is_none()
        && msg
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .is_some_and(jcode_todo_policy::is_auto_poke_message)
}

/// Short user-facing stand-in for a synthetic gate continuation, when one
/// exists. `None` means render the stored text as-is.
pub(super) fn auto_poke_user_message_display_summary(
    msg: &crate::session::StoredMessage,
) -> Option<&'static str> {
    if !is_auto_poke_user_message(msg) {
        return None;
    }
    msg.content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .and_then(jcode_todo_policy::auto_poke_display_summary)
}
