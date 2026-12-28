use super::{ContentBlock, Message, Role};

fn is_fresh_user_text_message(message: &Message) -> bool {
    if message.role != Role::User {
        return false;
    }

    let mut saw_user_text = false;
    for block in &message.content {
        match block {
            ContentBlock::Text { text, .. } => {
                let trimmed = text.trim();
                if !trimmed.is_empty() && !trimmed.starts_with("<system-reminder>") {
                    saw_user_text = true;
                }
            }
            ContentBlock::Image { .. } | ContentBlock::Video { .. } => {}
            _ => return false,
        }
    }

    saw_user_text
}

fn dynamic_system_context_message(system_dynamic: &str) -> Option<Message> {
    let trimmed = system_dynamic.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(Message::user(&format!(
        "<system-reminder>\n{}\n</system-reminder>",
        trimmed
    )))
}

/// Insert dynamic system context after a stable user turn boundary. When the
/// operator prompt was compacted away, a wake immediately after compaction
/// can open the turn. Reminders arriving during tool rounds must not move it.
pub fn messages_with_dynamic_system_context(
    messages: &[Message],
    system_dynamic: &str,
) -> Vec<Message> {
    let Some(dynamic_message) = dynamic_system_context_message(system_dynamic) else {
        return messages.to_vec();
    };

    let is_compaction = |message: &Message| {
        message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::OpenAICompaction { .. }))
    };
    let insert_at = match messages
        .iter()
        .rposition(|message| is_fresh_user_text_message(message) || is_compaction(message))
    {
        Some(idx)
            if is_compaction(&messages[idx])
                && messages
                    .get(idx + 1)
                    .is_some_and(Message::is_internal_system_reminder) =>
        {
            idx + 2
        }
        Some(idx) => idx + 1,
        None => messages
            .iter()
            .position(Message::is_internal_system_reminder)
            .map_or(0, |idx| idx + 1),
    };
    let mut out = messages.to_vec();
    out.insert(insert_at, dynamic_message);
    out
}
