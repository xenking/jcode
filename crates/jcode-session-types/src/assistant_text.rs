use crate::StoredMessage;
use jcode_message_types::{ContentBlock, Role};
use serde::{Deserialize, Serialize};

/// Attachment-independent identity and position of text in a daemon turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AssistantTextFrame {
    /// The bytes come from the accompanying legacy TextDelta.
    Append {
        message_id: String,
        offset: usize,
    },
    Replace {
        message_id: String,
        text: String,
    },
    /// Late attachments recover missed bytes from the absolute final text.
    Complete {
        message_id: String,
        text: String,
    },
}

/// The tool that shows an answer as a Desktop card instead of assistant text.
pub const USER_RESPONSE_TOOL: &str = "user_response";

/// The result the model sees once Desktop showed a `user_response` answer.
/// Desktop renders the call's input, so the Markdown never re-enters the
/// context. Fixed text, so history can tell a shown answer from any other
/// result.
pub const USER_RESPONSE_SHOWN: &str = "Shown to the user.";

/// The Markdown a `user_response` call carries.
pub fn user_response_content(block: &ContentBlock) -> Option<&str> {
    match block {
        ContentBlock::ToolUse { name, input, .. } if name == USER_RESPONSE_TOOL => {
            input.get("content")?.as_str()
        }
        _ => None,
    }
}

/// The answer of a turn that ended on a shown `user_response`: the last
/// assistant message in `messages` makes only that call, and the next message
/// holds its receipt. Such a turn has no closing assistant text, so readers of
/// a turn's answer check this first.
pub fn shown_user_response(messages: &[StoredMessage]) -> Option<&str> {
    let index = messages
        .iter()
        .rposition(|message| message.role == Role::Assistant)?;
    let mut calls = messages[index]
        .content
        .iter()
        .filter(|block| matches!(block, ContentBlock::ToolUse { .. }));
    let call = calls.next()?;
    let (ContentBlock::ToolUse { id, .. }, None) = (call, calls.next()) else {
        return None;
    };
    let shown = messages.get(index + 1)?.content.iter().any(|block| {
        matches!(block, ContentBlock::ToolResult { tool_use_id, content, is_error }
            if tool_use_id == id && content == USER_RESPONSE_SHOWN && *is_error != Some(true))
    });
    shown.then(|| user_response_content(call)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message(role: Role, content: Vec<ContentBlock>) -> StoredMessage {
        StoredMessage {
            id: String::new(),
            role,
            content: content.into(),
            attachment_data: None,
            display_role: None,
            author: None,
            timestamp: None,
            tool_started_at_ms: None,
            tool_duration_ms: None,
            attempts_without_usage: None,
            token_usage: None,
            codemode: None,
            ask: None,
            memory: None,
        }
    }

    fn call(id: &str, name: &str, content: &str) -> ContentBlock {
        ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input: json!({"content": content}),
            thought_signature: None,
        }
    }

    fn result(id: &str, content: &str, is_error: Option<bool>) -> ContentBlock {
        ContentBlock::ToolResult {
            tool_use_id: id.into(),
            content: content.into(),
            is_error,
        }
    }

    #[test]
    fn only_a_lone_shown_call_answers_the_turn() {
        let answered = [
            message(
                Role::User,
                vec![ContentBlock::Text {
                    text: "Q".into(),
                    cache_control: None,
                }],
            ),
            message(Role::Assistant, vec![call("a", USER_RESPONSE_TOOL, "# A")]),
            message(Role::User, vec![result("a", USER_RESPONSE_SHOWN, None)]),
        ];
        assert_eq!(shown_user_response(&answered), Some("# A"));
        assert_eq!(answered[1].content_preview(), "# A");

        let cases: [(&str, Vec<StoredMessage>); 4] = [
            (
                "mixed",
                vec![
                    message(
                        Role::Assistant,
                        vec![call("a", USER_RESPONSE_TOOL, "# A"), call("b", "read", "")],
                    ),
                    message(
                        Role::User,
                        vec![
                            result("a", USER_RESPONSE_SHOWN, None),
                            result("b", "ok", None),
                        ],
                    ),
                ],
            ),
            (
                "failed",
                vec![
                    message(Role::Assistant, vec![call("a", USER_RESPONSE_TOOL, "# A")]),
                    message(
                        Role::User,
                        vec![result("a", USER_RESPONSE_SHOWN, Some(true))],
                    ),
                ],
            ),
            (
                "disconnected",
                vec![
                    message(Role::Assistant, vec![call("a", USER_RESPONSE_TOOL, "# A")]),
                    message(
                        Role::User,
                        vec![result("a", "Desktop is disconnected. # A", None)],
                    ),
                ],
            ),
            (
                "later text reply",
                vec![
                    message(Role::Assistant, vec![call("a", USER_RESPONSE_TOOL, "# A")]),
                    message(Role::User, vec![result("a", USER_RESPONSE_SHOWN, None)]),
                    message(
                        Role::Assistant,
                        vec![ContentBlock::Text {
                            text: "B".into(),
                            cache_control: None,
                        }],
                    ),
                ],
            ),
        ];
        for (case, history) in cases {
            assert_eq!(shown_user_response(&history), None, "{case}");
        }
    }
}
