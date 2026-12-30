//! Comparison helper for tests that send a transcript through a session and
//! check what a provider received.
use crate::message::{ContentBlock, Message};

const IMAGE_ANNOTATION: &str = "Attached session images: ";

/// The transcript as authored, without the stable image-id notes the session
/// appends to provider messages. Those notes are a fork feature, so a test of
/// history forwarding must not read them as lost or altered content.
pub(crate) fn without_image_annotations(messages: &[Message]) -> Vec<Message> {
    let tool_result_note = format!("\n\n{IMAGE_ANNOTATION}");
    messages
        .iter()
        .map(|message| {
            let content: Vec<ContentBlock> = message
                .content
                .iter()
                .filter(|block| {
                    !matches!(block, ContentBlock::Text { text, .. } if text.starts_with(IMAGE_ANNOTATION))
                })
                .cloned()
                .map(|mut block| {
                    if let ContentBlock::ToolResult { content, .. } = &mut block
                        && let Some(at) = content.find(&tool_result_note)
                    {
                        content.truncate(at);
                    }
                    block
                })
                .collect();
            Message {
                content: content.into(),
                ..message.clone()
            }
        })
        .collect()
}

pub(crate) fn stored(
    id: impl Into<String>,
    role: crate::message::Role,
    content: Vec<ContentBlock>,
) -> crate::session::StoredMessage {
    crate::session::StoredMessage {
        id: id.into(),
        role,
        content: content.into(),
        author: None,
        memory: None,
        codemode: None,
        ask: None,
        attachment_data: None,
        display_role: None,
        timestamp: None,
        tool_started_at_ms: None,
        tool_duration_ms: None,
        attempts_without_usage: None,
        token_usage: None,
    }
}
