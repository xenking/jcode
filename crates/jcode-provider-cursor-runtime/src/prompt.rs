use jcode_message_types::{ContentBlock, Message, Role};
use serde_json::{Value, json};

const MAX_PROMPT_CHARS: usize = 120_000;

pub(super) fn canonical_input_payload(model: &str, system: &str, prompt: &str) -> Value {
    json!({
        "model": model,
        "system": (!system.trim().is_empty()).then_some(system),
        "prompt": prompt,
    })
}

/// Images sent to Cursor per request. Every turn is a fresh Cursor
/// conversation carrying the whole flattened history, so only the newest
/// images travel as bytes and older ones stay as text markers.
const MAX_ATTACHED_IMAGES: usize = 8;

/// An image for `UserMessage.selected_context.selected_images`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CursorImage {
    pub(crate) mime_type: String,
    pub(crate) data: Vec<u8>,
}

/// The flattened conversation text plus the image bytes its markers refer to.
pub(crate) struct CursorPrompt {
    pub(crate) text: String,
    pub(crate) images: Vec<CursorImage>,
}

fn is_attachable_mime(media_type: &str) -> bool {
    // Cursor's agent accepts only these formats.
    matches!(
        media_type,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

fn decode_attachable_image(media_type: &str, data: &str) -> Option<CursorImage> {
    use base64::Engine as _;
    if !is_attachable_mime(media_type) {
        return None;
    }
    let Ok(data) = base64::engine::general_purpose::STANDARD.decode(data.trim()) else {
        jcode_base::logging::debug("Skipping Cursor image with invalid base64");
        return None;
    };
    Some(CursorImage {
        mime_type: media_type.to_string(),
        data,
    })
}

pub(super) fn build_cli_prompt(system: &str, messages: &[Message]) -> CursorPrompt {
    let total_images = messages
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| {
            matches!(block, ContentBlock::Image { media_type, .. } if is_attachable_mime(media_type))
        })
        .count();
    let first_attached = total_images.saturating_sub(MAX_ATTACHED_IMAGES);
    let mut image_index = 0usize;
    let mut images = Vec::new();
    let mut out = String::new();

    if !system.trim().is_empty() {
        out.push_str("System:\n");
        out.push_str(system.trim());
        out.push_str("\n\n");
    }

    out.push_str("Conversation:\n");

    for message in messages {
        let role = match message.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
        };
        out.push_str(role);
        out.push_str(":\n");

        for block in &message.content {
            match block {
                ContentBlock::Text { text, .. } => {
                    out.push_str(text);
                    out.push('\n');
                }
                ContentBlock::Reasoning { .. }
                | ContentBlock::ReasoningTrace { .. }
                | ContentBlock::AnthropicThinking { .. }
                | ContentBlock::OpenAIReasoning { .. } => {}
                ContentBlock::ToolUse { name, input, .. } => {
                    out.push_str("[tool_use ");
                    out.push_str(name);
                    out.push_str(" input=");
                    out.push_str(&input.to_string());
                    out.push_str("]\n");
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    out.push_str("[tool_result ");
                    out.push_str(tool_use_id);
                    out.push_str(" is_error=");
                    out.push_str(if is_error.unwrap_or(false) {
                        "true"
                    } else {
                        "false"
                    });
                    out.push_str("]\n");
                    out.push_str(content);
                    out.push('\n');
                }
                ContentBlock::Image { media_type, data } => {
                    let candidate = is_attachable_mime(media_type);
                    let attached = (candidate && image_index >= first_attached)
                        .then(|| decode_attachable_image(media_type, data))
                        .flatten();
                    if candidate {
                        image_index += 1;
                    }
                    match attached {
                        Some(image) => {
                            images.push(image);
                            out.push_str(&format!(
                                "[image {}: attached to this request]\n",
                                images.len()
                            ));
                        }
                        None if candidate && image_index <= first_attached => {
                            out.push_str(&format!(
                            "[image not attached: only the newest {MAX_ATTACHED_IMAGES} images are sent]\n"
                        ))
                        }
                        None => out.push_str(&format!(
                            "[image not attached: unsupported or unreadable {media_type}]\n"
                        )),
                    }
                }
                ContentBlock::Video { .. } => {
                    out.push_str("[video]\n");
                }
                ContentBlock::OpenAICompaction { .. } => {
                    out.push_str("[openai native compaction]\n");
                }
                ContentBlock::ToolReference { .. }
                | ContentBlock::ProviderNative { .. }
                | ContentBlock::Unknown => {}
            }
        }
        out.push('\n');
    }

    out.push_str("Assistant:\n");

    if out.chars().count() <= MAX_PROMPT_CHARS {
        return CursorPrompt { text: out, images };
    }

    let mut kept = out.chars().rev().take(MAX_PROMPT_CHARS).collect::<Vec<_>>();
    kept.reverse();
    let tail: String = kept.into_iter().collect();
    CursorPrompt {
        text: format!(
            "[Earlier conversation truncated to fit prompt limits]\n\n{}",
            tail
        ),
        images,
    }
}

#[cfg(test)]
mod canonical_input_tests {
    use super::*;
    use jcode_provider_core::fingerprint::stable_hash_json;

    #[test]
    fn prompt_sends_newest_screenshots_as_bytes_and_marks_the_rest() {
        use base64::Engine as _;
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let mut messages = (0..MAX_ATTACHED_IMAGES as u8)
            .map(|n| Message::user_with_images("shot", vec![("image/png".into(), encode(&[n]))]))
            .collect::<Vec<_>>();
        messages.insert(
            0,
            Message::user_with_images("old", vec![("image/png".into(), encode(b"old"))]),
        );
        messages.push(Message::user_with_images(
            "tiff",
            vec![("image/tiff".into(), encode(b"tiff"))],
        ));

        let prompt = build_cli_prompt("", &messages);

        let sent = prompt
            .images
            .iter()
            .map(|i| i.data.clone())
            .collect::<Vec<_>>();
        let newest = (0..MAX_ATTACHED_IMAGES as u8)
            .map(|n| vec![n])
            .collect::<Vec<_>>();
        assert_eq!(sent, newest);
        assert!(prompt.text.contains("[image 1: attached to this request]"));
        assert!(
            prompt
                .text
                .contains(&format!("[image {MAX_ATTACHED_IMAGES}: attached"))
        );
        assert!(prompt.text.contains("only the newest"));
        assert!(prompt.text.contains("unsupported or unreadable image/tiff"));
    }

    #[test]
    fn unreadable_image_keeps_a_marker_without_sending_bytes() {
        let message = Message::user_with_images("shot", vec![("image/png".into(), "%".into())]);
        let prompt = build_cli_prompt("", &[message]);
        assert!(prompt.images.is_empty());
        assert!(prompt.text.contains("unsupported or unreadable image/png"));
    }

    #[test]
    fn borrowed_cursor_fingerprint_matches_legacy_payload() {
        for system in ["", " \t\n", "  系統 🦀\nkeep whitespace  "] {
            let model = "cursor-test-model";
            let prompt = build_cli_prompt(system, &[]).text;
            let original_prompt = prompt.clone();
            let original_ptr = prompt.as_ptr();
            let legacy_items = vec![Value::String(prompt.clone())];
            let legacy_system =
                (!system.trim().is_empty()).then(|| Value::String(system.to_string()));
            let legacy_payload = json!({
                "model": model,
                "system": legacy_system.as_ref(),
                "prompt": &prompt,
            });
            let payload = canonical_input_payload(model, system, &prompt);
            let items = std::slice::from_ref(payload.get("prompt").unwrap());
            let system_value = payload.get("system").filter(|value| !value.is_null());

            assert_eq!(payload.as_object().unwrap().len(), 3);
            assert_eq!(payload, legacy_payload);
            assert_eq!(
                serde_json::to_vec(&payload).unwrap(),
                serde_json::to_vec(&legacy_payload).unwrap()
            );
            assert_eq!(
                stable_hash_json(&payload),
                stable_hash_json(&legacy_payload)
            );
            assert_eq!(items.len(), 1);
            assert!(std::ptr::eq(&items[0], &payload["prompt"]));
            assert_eq!(items, legacy_items);
            assert_eq!(stable_hash_json(items), stable_hash_json(&legacy_items));
            assert_eq!(
                stable_hash_json(&items[0]),
                stable_hash_json(&legacy_items[0])
            );
            assert_eq!(system_value, legacy_system.as_ref());
            assert_eq!(
                system_value.map(stable_hash_json),
                legacy_system.as_ref().map(stable_hash_json)
            );
            assert_eq!(payload["system"].is_null(), system.trim().is_empty());
            assert_eq!(payload["prompt"].as_str(), Some(original_prompt.as_str()));
            assert_eq!(prompt, original_prompt);
            assert_eq!(prompt.as_ptr(), original_ptr);
            // Like the CLI task, the caller can still move the original allocation.
            let moved_prompt = prompt;
            assert_eq!(moved_prompt.as_ptr(), original_ptr);
        }
    }
}
