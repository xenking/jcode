use crate::logging;
use base64::Engine as _;
use jcode_background_types::{
    BackgroundTaskCompleted, BackgroundTaskProgressEvent, BackgroundTaskStatus,
};
use regex::Regex;
use std::path::Path;
use std::sync::OnceLock;

pub use jcode_message_types::{
    CacheControl, CacheWriteTtls, ConnectionPhase, ContentBlock, Estimator, InputShellResult,
    Message, Role, SharedContent, StreamEvent, TOOL_OUTPUT_MISSING_TEXT, TokenFamily, ToolCall,
    ToolDefinition, cache_relevant_message_hashes, cache_relevant_message_value,
    cache_relevant_messages, ends_with_fresh_user_turn, estimate_text, extend_stable_hash,
    messages_with_dynamic_system_context, provider_native, replace_text_suffix, sanitize_tool_id,
    stable_message_hash,
};

mod notifications;
pub mod video;

pub use notifications::{
    ParsedBackgroundTaskNotification, ParsedBackgroundTaskProgressNotification,
    ParsedBackgroundTaskStartedNotification, SHELL_COMMAND_NOT_FOUND,
    background_task_display_label, background_task_status_notice,
    format_background_task_notification_markdown, format_background_task_progress_markdown,
    format_background_task_stalled_markdown, format_input_shell_result_markdown,
    format_model_refresh_progress_markdown, input_shell_status_notice,
    parse_background_task_notification_markdown,
    parse_background_task_progress_notification_markdown,
    parse_background_task_started_notification_markdown, strip_ansi_escape_sequences,
};

pub use jcode_session_types::transcript::hosted_swarm_wait_outcome;

/// For old relays without typed delivery metadata only. New deliveries retain
/// their source independently of the provider-facing user role.
pub fn legacy_display_role(text: &str) -> Option<crate::session::StoredDisplayRole> {
    jcode_session_types::transcript::legacy_display_role(text).or_else(|| {
        crate::todo::is_auto_poke_message(text).then_some(crate::session::StoredDisplayRole::System)
    })
}

/// Legacy persisted wakes can retain the provider's user role even though
/// their display role is a background notification, never a human prompt.
/// Whether `provider_name` names Anthropic, whose thinking blocks carry
/// signatures that must be replayed as stored.
pub(crate) fn is_anthropic_reasoning_provider(provider_name: &str) -> bool {
    provider_name.eq_ignore_ascii_case("anthropic") || provider_name.eq_ignore_ascii_case("claude")
}

pub fn is_background_task_notification_content(content: &str) -> bool {
    let trimmed = content.trim_start();
    if trimmed.starts_with("🐝 **Swarm await finished**")
        || hosted_swarm_wait_outcome(trimmed).is_some()
    {
        return true;
    }
    if !trimmed.starts_with("**Background task") {
        return false;
    }
    parse_background_task_notification_markdown(content).is_some()
        || parse_background_task_progress_notification_markdown(content).is_some()
}

use jcode_logging::redact::compile_static_regex;
pub use jcode_logging::redact::{redact_preview_secrets, redact_secrets};

pub const GENERATED_IMAGE_TOOL_NAME: &str = "image_generation";
pub const GENERATED_IMAGE_MAX_AUTO_VISION_BYTES: u64 = 20 * 1024 * 1024;

fn is_anthropic(provider: &str) -> bool {
    provider.eq_ignore_ascii_case("anthropic") || provider.eq_ignore_ascii_case("claude")
}

/// Per-attempt reasoning. Keep the full text for guardrail and partial-output
/// checks, but only persist each Claude summary with its own signature.
pub struct StreamedReasoning<'a> {
    provider: &'a str,
    replay: bool,
    text: String,
    signature: String,
    recorded: usize,
}

impl<'a> StreamedReasoning<'a> {
    pub fn new(provider: &'a str, replay: bool) -> Self {
        Self {
            provider,
            replay,
            text: String::new(),
            signature: String::new(),
            recorded: 0,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn push_text(&mut self, delta: &str) {
        self.text.push_str(delta);
    }

    pub fn push_signature(&mut self, delta: &str) {
        if self.replay && is_anthropic(self.provider) {
            self.signature.push_str(delta);
        }
    }

    pub fn end_block(&mut self, text_len: usize, items: &mut provider_native::ProviderNativeItems) {
        if self.replay && is_anthropic(self.provider) {
            items.push_anthropic_thinking(
                text_len,
                &self.text[self.recorded..],
                std::mem::take(&mut self.signature),
            );
            self.recorded = self.text.len();
        }
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.signature.clear();
        self.recorded = 0;
    }

    /// Other providers still store their turn-level trace. Don't replay a
    /// partial Claude signature if the stream ended inside a thinking block.
    pub fn append_remaining(&self, blocks: &mut Vec<ContentBlock>) {
        push_reasoning_blocks(
            blocks,
            self.provider,
            &self.text[self.recorded..],
            None,
            self.replay,
        );
    }
}

/// Persist the model's reasoning for an assistant turn.
///
/// This always keeps a readable, history-only copy of the reasoning in the
/// transcript (`ContentBlock::ReasoningTrace`) so the thinking can be recalled
/// or debugged later. When `store_replay_context` is set, it *additionally*
/// stores the provider-specific replay block (`AnthropicThinking` /
/// `Reasoning`) that the provider needs echoed back on subsequent turns. To
/// avoid storing the same readable text twice, the history trace is skipped
/// when the replay block already captured the identical readable reasoning.
pub fn push_reasoning_blocks(
    blocks: &mut Vec<ContentBlock>,
    provider_name: &str,
    reasoning_content: &str,
    reasoning_signature: Option<&str>,
    store_replay_context: bool,
) {
    let anthropic = is_anthropic_reasoning_provider(provider_name);
    if store_replay_context
        && anthropic
        && let Some(signature) = reasoning_signature.filter(|s| !s.is_empty())
    {
        blocks.insert(
            0,
            ContentBlock::AnthropicThinking {
                thinking: reasoning_content.to_string(),
                signature: signature.to_string(),
            },
        );
        return;
    }

    if reasoning_content.is_empty() {
        return;
    }

    let text = reasoning_content.to_string();
    // OpenAI replay items carry encrypted content, not the readable trace.
    blocks.push(
        if store_replay_context && !anthropic && !provider_name.eq_ignore_ascii_case("openai") {
            ContentBlock::Reasoning { text }
        } else {
            ContentBlock::ReasoningTrace { text }
        },
    );
}

/// Reasoning captured during one stream attempt. Completed signed blocks move
/// into the ordered response, leaving only non-replayed text in the history trace.
pub struct TurnReasoning<'a> {
    provider_name: &'a str,
    store_replay_context: bool,
    replay_anthropic: bool,
    trace: String,
    trace_boundaries: Vec<usize>,
    signature: String,
    block_start: usize,
    signed_text_len: usize,
    signed_has_text: bool,
}

impl<'a> TurnReasoning<'a> {
    pub fn new(provider_name: &'a str, store_replay_context: bool) -> Self {
        Self {
            provider_name,
            store_replay_context,
            replay_anthropic: store_replay_context
                && is_anthropic_reasoning_provider(provider_name),
            trace: String::new(),
            trace_boundaries: Vec::new(),
            signature: String::new(),
            block_start: 0,
            signed_text_len: 0,
            signed_has_text: false,
        }
    }

    pub fn push_text(&mut self, delta: &str) {
        self.trace.push_str(delta);
    }

    pub fn push_signature(&mut self, delta: &str) {
        if self.replay_anthropic {
            self.signature.push_str(delta);
        }
    }

    pub fn finish_block(
        &mut self,
        items: &mut provider_native::ProviderNativeItems,
        text_len: usize,
    ) {
        if !self.signature.is_empty() {
            let thinking = if self.block_start == 0 {
                std::mem::take(&mut self.trace)
            } else {
                self.trace.split_off(self.block_start)
            };
            self.signed_text_len += thinking.len();
            self.signed_has_text |= !thinking.trim().is_empty();
            items.push_anthropic_thinking(text_len, thinking, std::mem::take(&mut self.signature));
        } else if self.block_start != self.trace.len() {
            self.trace_boundaries.push(self.trace.len());
        }
        self.block_start = self.trace.len();
    }

    pub fn text_len(&self) -> usize {
        self.signed_text_len + self.trace.len()
    }

    pub fn has_text(&self) -> bool {
        self.signed_has_text || !self.trace.trim().is_empty()
    }

    pub fn clear(&mut self) {
        *self = Self::new(self.provider_name, self.store_replay_context);
    }

    pub fn append_history(&self, blocks: &mut Vec<ContentBlock>) {
        let mut start = 0;
        for end in self
            .trace_boundaries
            .iter()
            .copied()
            .chain([self.trace.len()])
        {
            push_reasoning_blocks(
                blocks,
                self.provider_name,
                &self.trace[start..end],
                None,
                self.store_replay_context,
            );
            start = end;
        }
    }
}

pub fn generated_image_tool_input(
    path: &str,
    metadata_path: Option<&str>,
    output_format: &str,
    revised_prompt: Option<&str>,
) -> serde_json::Value {
    logging::debug(&format!(
        "building generated image tool input path={path} format={output_format} has_metadata={} has_revised_prompt={}",
        metadata_path.is_some(),
        revised_prompt.is_some()
    ));
    serde_json::json!({
        "path": path,
        "metadata_path": metadata_path,
        "output_format": output_format,
        "revised_prompt": revised_prompt,
    })
}

pub fn generated_image_summary(
    path: &str,
    metadata_path: Option<&str>,
    output_format: &str,
    revised_prompt: Option<&str>,
) -> String {
    logging::debug(&format!(
        "building generated image summary path={path} format={output_format} has_metadata={} has_revised_prompt={}",
        metadata_path.is_some(),
        revised_prompt.is_some()
    ));
    let mut summary = format!("Generated image ({}) saved to `{}`.", output_format, path);
    if let Some(metadata_path) = metadata_path {
        summary.push_str(&format!("\nMetadata saved to `{}`.", metadata_path));
    }
    if let Some(revised_prompt) = revised_prompt.filter(|prompt| !prompt.trim().is_empty()) {
        summary.push_str("\n\nRevised prompt:\n");
        summary.push_str(revised_prompt.trim());
    }
    summary
}

pub fn generated_image_visual_context_blocks(
    path: &str,
    metadata_path: Option<&str>,
    output_format: &str,
    revised_prompt: Option<&str>,
) -> Option<Vec<ContentBlock>> {
    logging::debug(&format!(
        "building generated image visual context path={path} format={output_format}"
    ));
    let (media_type, data_b64) = generated_image_payload(path, output_format)?;
    let mut reminder = format!(
        "<system-reminder>\nA provider-native image generation call created `{}`. Jcode attached the image pixels as visual context for future turns because the active provider supports image input and the file is under the safe {} MB limit.\nFormat: {}",
        path,
        GENERATED_IMAGE_MAX_AUTO_VISION_BYTES / 1024 / 1024,
        output_format,
    );
    if let Some(metadata_path) = metadata_path.filter(|value| !value.trim().is_empty()) {
        reminder.push_str(&format!("\nMetadata: {}", metadata_path));
    }
    if let Some(revised_prompt) = revised_prompt.filter(|value| !value.trim().is_empty()) {
        reminder.push_str("\nRevised prompt:\n");
        reminder.push_str(revised_prompt.trim());
    }
    reminder.push_str("\n</system-reminder>");

    Some(vec![
        ContentBlock::Text {
            text: reminder,
            cache_control: None,
        },
        ContentBlock::Image {
            media_type,
            data: data_b64,
        },
    ])
}

/// Convert a provider-native generated image into the same rendered-image
/// representation used by image-producing tools. The tool-call anchor keeps
/// the image beside the synthetic `image_generation` row in the transcript.
pub fn generated_image_rendered_image(
    id: &str,
    path: &str,
    output_format: &str,
) -> Option<jcode_session_types::RenderedImage> {
    let (media_type, data) = generated_image_payload(path, output_format)?;
    Some(jcode_session_types::RenderedImage {
        session_image: None,
        history_message_index: None,
        media_type,
        data,
        label: Some(path.to_string()),
        source: jcode_session_types::RenderedImageSource::ToolResult {
            tool_name: GENERATED_IMAGE_TOOL_NAME.to_string(),
        },
        anchor: Some(jcode_session_types::RenderedImageAnchor::ToolCall { id: id.to_string() }),
    })
}

fn generated_image_payload(path: &str, output_format: &str) -> Option<(String, String)> {
    let path_ref = Path::new(path);
    let metadata = std::fs::metadata(path_ref).ok()?;
    if !metadata.is_file() || metadata.len() > GENERATED_IMAGE_MAX_AUTO_VISION_BYTES {
        logging::warn(&format!(
            "skipping generated image payload path={path} is_file={} bytes={} limit={}",
            metadata.is_file(),
            metadata.len(),
            GENERATED_IMAGE_MAX_AUTO_VISION_BYTES
        ));
        return None;
    }

    let data = match std::fs::read(path_ref) {
        Ok(data) => data,
        Err(err) => {
            logging::error(&format!(
                "failed to read generated image path={path}: {err}"
            ));
            return None;
        }
    };
    // The media type comes from the bytes, not the extension or the requested
    // output format, and non-provider formats are converted (#1712).
    let image = match crate::image_normalize::normalize_image_bytes(data) {
        Ok(image) => image,
        Err(reason) => {
            logging::warn(&format!(
                "skipping generated image payload path={path} format={output_format}: {reason}"
            ));
            return None;
        }
    };
    let data_b64 = base64::engine::general_purpose::STANDARD.encode(&image.data);
    Some((image.media_type.to_string(), data_b64))
}

#[cfg(test)]
mod tests;
