#![cfg_attr(not(test), deny(unsafe_code))]
use jcode_message_types::{
    ContentBlock, Message, Role, TOOL_OUTPUT_MISSING_TEXT, ToolDefinition, sanitize_tool_id,
};
use jcode_provider_core::anthropic_map_tool_name_for_oauth as map_tool_name_for_oauth;
use serde::Serialize;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

mod history_repair;
use history_repair::*;

pub mod effort_controls;

/// Claude Code billing attribution text observed in the official CLI's system
/// prompt blocks.
///
/// On Claude subscription (OAuth) requests this is sent as the first system
/// block, as plain text, not as an HTTP header despite the name. Anthropic
/// strips it server-side before the model sees it: on 2026-11-05 adding it
/// changed `usage.input_tokens` by 0, while the identity sentence below added
/// 16, and the model reported no `cc_version`/`cch` in its context.
///
/// This block alone is what gets larger models (Opus, Sonnet) accepted on the
/// OAuth path. Live probes on 2026-11-05 (Opus 4.5 x3, Sonnet 4.5) showed:
/// - billing block only: accepted
/// - "Claude Agent SDK" identity sentence only: accepted
/// - both: accepted
/// - neither: rejected with HTTP 429 `rate_limit_error` every time
/// - Haiku 4.5 accepted all variants, so it is not a useful probe model.
///
/// We therefore send only the billing block and no identity sentence. The
/// identity sentence ("You are a Claude agent, built on Anthropic's Claude
/// Agent SDK.") was added in 96cdd995b and removed on 2026-11-05 because it
/// made the model tell users that Jcode is built on the Claude Agent SDK,
/// which is false. Do not add an identity sentence back unless a fresh probe
/// shows the billing block alone is rejected. If you change this, re-run
/// `scripts/anthropic_oauth_identity_probe.py claude-opus-4-5` (not Haiku).
/// Full write-up: docs/ANTHROPIC_OAUTH_IDENTITY_PROBE_2026_11_05.md
pub const OAUTH_BILLING_HEADER: &str = "cc_version=2.1.280; cc_entrypoint=sdk-cli; cch=33f85;";

/// Minimal user turn appended when a formatted conversation would otherwise end
/// on an assistant message, which Anthropic rejects on non-prefill models.
pub const CONTINUATION_USER_TURN: &str = "Continue.";

pub fn format_messages(messages: &[Message], is_oauth: bool) -> Vec<ApiMessage> {
    format_messages_with_tools(messages, is_oauth, &[])
}

/// Like [`format_messages`], rendering `ContentBlock::ToolReference` blocks as
/// native `tool_reference` blocks for tools present in `api_tools`.
///
/// A reference to a tool missing from the request's `tools` array is a hard
/// 400, so references to tools that are no longer available (server
/// disconnected, session resumed elsewhere) are dropped and the tool result
/// keeps its plain text.
pub fn format_messages_with_tools(
    messages: &[Message],
    is_oauth: bool,
    api_tools: &[ApiTool],
) -> Vec<ApiMessage> {
    format_messages_with_native(messages, is_oauth, api_tools, false)
}

/// Like [`format_messages_with_tools`], additionally controlling how stored
/// provider-native blocks ([`ContentBlock::ProviderNative`]) are sent.
///
/// With `native_replay`, Anthropic server tool blocks (`server_tool_use`,
/// `web_search_tool_result`) are replayed verbatim, which the API requires for
/// their encrypted payloads. Without it (the server tool is not attached to this
/// request, or the block came from another provider) they are downgraded to a
/// plain-text summary so the conversation stays valid.
pub fn format_messages_with_native(
    messages: &[Message],
    is_oauth: bool,
    api_tools: &[ApiTool],
    native_replay: bool,
) -> Vec<ApiMessage> {
    use std::collections::HashSet;
    let available: HashSet<&str> = api_tools.iter().map(|tool| tool.name.as_str()).collect();
    // Anthropic rejects duplicate tool results; prefer the real result over a recovery placeholder.
    // Repair persisted provider-native Anthropic server-tool history before replay.
    // Ordinary ToolUse blocks already have a synthetic-result repair below, but
    // server_tool_use / web_search_tool_result pairs are stored as ProviderNative
    // blocks and therefore need their own recovery path.
    let repaired_messages = repair_dangling_anthropic_server_tools(messages);
    // A duplicated run of history (for example a journal replayed on top of a
    // snapshot that already contained it, #1632) repeats `tool_use` ids. Only
    // the first copy can be answered, so drop the repeats before results are
    // deduplicated; otherwise the second copy is sent with no result after it.
    let repaired_messages = dedupe_tool_uses(&repaired_messages);
    let messages = &dedupe_tool_results(&repaired_messages);
    // Anthropic requires every tool_use to be answered in the very next
    // message. A tool whose result was persisted later (after another turn was
    // written in between, e.g. a reload or a scheduled-task wake-up while tools
    // were still running) leaves the call unanswered where it matters and its
    // result stranded later on, and the request 400s permanently. Move such
    // results up to directly follow their call.
    let messages = &hoist_late_tool_results(messages);

    // First pass: collect all tool_use IDs and tool_result IDs
    let mut tool_use_ids: HashSet<String> = HashSet::new();
    let mut tool_result_ids: HashSet<String> = HashSet::new();

    for msg in messages {
        for block in &msg.content {
            match block {
                ContentBlock::ToolUse { id, .. } => {
                    tool_use_ids.insert(id.clone());
                }
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    tool_result_ids.insert(tool_use_id.clone());
                }
                _ => {}
            }
        }
    }

    // Find dangling tool_uses (no matching tool_result)
    let dangling: HashSet<_> = tool_use_ids.difference(&tool_result_ids).cloned().collect();
    if !dangling.is_empty() {
        jcode_logging::info(&format!(
            "[anthropic] Repairing {} dangling tool_use(s) by injecting synthetic tool_results",
            dangling.len()
        ));
    }

    // Second pass: build messages, injecting synthetic tool_results after assistant messages
    // that have dangling tool_uses
    let mut result: Vec<ApiMessage> = Vec::new();

    for msg in messages {
        if let Some(effort) = effort_controls::control_slot_effort(msg) {
            result.push(ApiMessage::effort_control(effort));
            continue;
        }
        let role = match msg.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };

        let mut content = format_content_blocks_with_native(&msg.content, is_oauth, native_replay);
        apply_tool_references(&mut content, &msg.content, is_oauth, &available);

        if !content.is_empty() {
            result.push(ApiMessage {
                role: role.to_string(),
                content,
            });
        }

        // If this is an assistant message with dangling tool_uses, inject synthetic results
        if matches!(msg.role, Role::Assistant) {
            let mut synthetic_results: Vec<ApiContentBlock> = Vec::new();
            for block in &msg.content {
                if let ContentBlock::ToolUse { id, .. } = block
                    && dangling.contains(id)
                {
                    synthetic_results.push(ApiContentBlock::ToolResult {
                        tool_use_id: sanitize_tool_id(id),
                        content: ToolResultContent::Text(
                            "[Session interrupted before tool execution completed]".to_string(),
                        ),
                        is_error: true,
                        cache_control: None,
                    });
                }
            }
            if !synthetic_results.is_empty() {
                result.push(ApiMessage {
                    role: "user".to_string(),
                    content: synthetic_results,
                });
            }
        }
    }

    // Third pass: merge consecutive messages of the same role
    // Anthropic API requires strictly alternating user/assistant messages
    let pre_merge_count = result.len();
    let mut merged: Vec<ApiMessage> = Vec::new();
    for msg in result {
        if let Some(last) = merged.last_mut()
            && last.role == msg.role
        {
            last.content.extend(msg.content);
            continue;
        }
        merged.push(msg);
    }

    if merged.len() != pre_merge_count {
        jcode_logging::info(&format!(
            "[anthropic] Merged {} consecutive same-role messages",
            pre_merge_count - merged.len()
        ));
    }

    // Anthropic requires every tool_result answering the previous assistant
    // turn to lead the user message. Merging separate tool-result messages can
    // interleave sibling text (for example text moved out of a tool_result by
    // `apply_tool_references` for parallel tool_search calls), which makes the
    // API report later tool_use ids as missing their tool_result. Stable
    // partition so tool_results come first and other blocks keep their order.
    for msg in merged.iter_mut().filter(|m| m.role == "user") {
        let first_non_result = msg
            .content
            .iter()
            .position(|b| !matches!(b, ApiContentBlock::ToolResult { .. }));
        let needs_reorder = first_non_result.is_some_and(|start| {
            msg.content[start..]
                .iter()
                .any(|b| matches!(b, ApiContentBlock::ToolResult { .. }))
        });
        if needs_reorder {
            let (results, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut msg.content)
                .into_iter()
                .partition(|b| matches!(b, ApiContentBlock::ToolResult { .. }));
            msg.content = results;
            msg.content.extend(rest);
        }
    }

    rewrite_orphaned_tool_results(&mut merged);
    answer_unpaired_tool_uses(&mut merged);

    // A trailing assistant message is a prefill continuation: the model keeps
    // generating from its own interrupted text with no user turn added. Models
    // without prefill reject it with a 400, which the transport repairs with
    // [`repair_trailing_assistant`] and retries. A turn that stopped with
    // `pause_turn` mid server-tool use is resent exactly as-is.

    // Validate: check each assistant message with tool_use has matching tool_result in next user message
    for (i, msg) in merged.iter().enumerate() {
        if msg.role == "assistant" {
            let tool_uses: Vec<&String> = msg
                .content
                .iter()
                .filter_map(|b| {
                    if let ApiContentBlock::ToolUse { id, .. } = b {
                        Some(id)
                    } else {
                        None
                    }
                })
                .collect();

            if !tool_uses.is_empty() {
                // Check next message
                if let Some(next) = merged.get(i + 1) {
                    if next.role != "user" {
                        jcode_logging::warn(&format!(
                            "[anthropic] Message {} has tool_use but next message is {} (should be user)",
                            i, next.role
                        ));
                    } else {
                        let tool_results: std::collections::HashSet<&String> = next
                            .content
                            .iter()
                            .filter_map(|b| {
                                if let ApiContentBlock::ToolResult { tool_use_id, .. } = b {
                                    Some(tool_use_id)
                                } else {
                                    None
                                }
                            })
                            .collect();

                        for tu_id in &tool_uses {
                            if !tool_results.contains(*tu_id) {
                                jcode_logging::warn(&format!(
                                    "[anthropic] Message {} has tool_use {} but no matching tool_result in message {}",
                                    i,
                                    tu_id,
                                    i + 1
                                ));
                            }
                        }
                    }
                } else {
                    jcode_logging::warn(&format!(
                        "[anthropic] Message {} has tool_use but no next message",
                        i
                    ));
                }
            }
        }
    }

    merged
}

/// True when a formatted conversation ends on an assistant turn that Anthropic
/// will continue as a prefill instead of rejecting.
pub fn ends_with_assistant_prefill(messages: &[ApiMessage]) -> bool {
    messages
        .last()
        .is_some_and(|last| last.role == "assistant" && !is_paused_server_tool_turn(last))
}

/// Append the minimal continuation user turn for models that reject assistant
/// prefill. Returns false when the conversation does not need it.
pub fn repair_trailing_assistant(messages: &mut Vec<ApiMessage>) -> bool {
    if !ends_with_assistant_prefill(messages) {
        return false;
    }
    jcode_logging::warn(
        "[anthropic] Model rejected assistant prefill; appending a continuation \
         user turn and retrying",
    );
    messages.push(ApiMessage {
        role: "user".to_string(),
        content: vec![ApiContentBlock::Text {
            text: CONTINUATION_USER_TURN.to_string(),
            cache_control: None,
        }],
    });
    true
}

/// True when Anthropic rejected replayed server tool payloads, e.g.
/// "Invalid `encrypted_content` in `search_result` block". This happens when
/// history produced under one account (or org) is sent from another, such as a
/// forked session or an account switch.
pub fn is_invalid_native_replay_error(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("encrypted_content")
        && (error.contains("invalid") || error.contains("search_result"))
}

/// Replace every replayed server tool block in `messages` with its plain-text
/// summary. Used to recover from [`is_invalid_native_replay_error`]. Returns
/// true when anything changed.
pub fn downgrade_native_replay(messages: &mut [ApiMessage]) -> bool {
    use jcode_message_types::provider_native;
    let mut changed = false;
    for message in messages.iter_mut() {
        let mut call_inputs: std::collections::HashMap<String, Value> =
            std::collections::HashMap::new();
        let mut out = Vec::with_capacity(message.content.len());
        for block in message.content.drain(..) {
            let ApiContentBlock::Raw(item) = &block else {
                out.push(block);
                continue;
            };
            changed = true;
            let provider = provider_native::PROVIDER_NATIVE_ANTHROPIC;
            let mut display = provider_native::provider_native_display(provider, item);
            if let Some(display) = &mut display
                && display.output.is_none()
                && let Some(input) = display.input.take()
            {
                call_inputs.insert(display.id.clone(), input);
            }
            if let Some(display) = &display
                && let Some(text) = provider_native::provider_native_display_text_fallback(
                    display,
                    call_inputs.get(&display.id),
                )
            {
                out.push(ApiContentBlock::Text {
                    text,
                    cache_control: None,
                });
            }
        }
        if out.is_empty() {
            out.push(ApiContentBlock::Text {
                text: "[earlier provider-side search]".to_string(),
                cache_control: None,
            });
        }
        message.content = out;
    }
    changed
}

/// Convert our ContentBlock to Anthropic API format
pub fn format_content_blocks(blocks: &[ContentBlock], is_oauth: bool) -> Vec<ApiContentBlock> {
    format_content_blocks_with_native(blocks, is_oauth, false)
}

/// A trailing server-tool block is the provider's `pause_turn` resume shape.
fn is_paused_server_tool_turn(message: &ApiMessage) -> bool {
    matches!(message.content.last(), Some(ApiContentBlock::Raw(_)))
}

/// See [`format_messages_with_native`] for the meaning of `native_replay`.
pub fn format_content_blocks_with_native(
    blocks: &[ContentBlock],
    is_oauth: bool,
    native_replay: bool,
) -> Vec<ApiContentBlock> {
    let mut result: Vec<ApiContentBlock> = Vec::new();
    // Inputs of server tool calls seen so far, so a downgraded result can name
    // the query that produced it. Raw replay inputs borrow the source blocks,
    // while synthesized cross-provider inputs stay owned by this local map.
    let mut native_call_inputs: std::collections::HashMap<String, std::borrow::Cow<'_, Value>> =
        std::collections::HashMap::new();
    for block in blocks {
        match block {
            ContentBlock::ProviderNative { provider, item } => {
                use jcode_message_types::provider_native;
                let block_type = item.get("type").and_then(Value::as_str);
                let anthropic = provider == provider_native::PROVIDER_NATIVE_ANTHROPIC;
                if anthropic
                    && block_type == Some("redacted_thinking")
                    && let Some(data) = item.get("data").and_then(Value::as_str)
                {
                    result.push(ApiContentBlock::RedactedThinking {
                        data: data.to_owned(),
                    });
                    continue;
                }
                let replay = native_replay
                    && anthropic
                    && block_type.is_some_and(provider_native::is_anthropic_server_tool_block);
                if replay {
                    if block_type == Some("server_tool_use")
                        && let Some(id) = item.get("id").and_then(Value::as_str)
                    {
                        native_call_inputs.insert(
                            id.to_string(),
                            std::borrow::Cow::Borrowed(item.get("input").unwrap_or(&Value::Null)),
                        );
                    }
                    result.push(ApiContentBlock::Raw(item.clone()));
                    continue;
                }
                let mut display = provider_native::provider_native_display(provider, item);
                if let Some(display) = &mut display
                    && display.output.is_none()
                    && let Some(input) = display.input.take()
                {
                    native_call_inputs.insert(
                        std::mem::take(&mut display.id),
                        std::borrow::Cow::Owned(input),
                    );
                    // A call start has no fallback output. Its id and input can
                    // move into the map instead of cloning an otherwise unused id.
                    continue;
                }
                if let Some(display) = &display
                    && let Some(text) = provider_native::provider_native_display_text_fallback(
                        display,
                        native_call_inputs
                            .get(&display.id)
                            .map(|input| input.as_ref()),
                    )
                {
                    result.push(ApiContentBlock::Text {
                        text,
                        cache_control: None,
                    });
                }
            }
            ContentBlock::Text { text, .. } => {
                // A text block that immediately follows an image-bearing tool_result is the
                // "[Attached image associated with the preceding tool result: ...]" label
                // emitted alongside image tool outputs. The Anthropic API requires every
                // tool_result for a parallel tool-call turn to be contiguous in the next user
                // message; a sibling text block wedged between tool_results makes the API
                // report later tool_use ids as missing their tool_result. Fold the label into
                // the tool_result's content blocks so the tool_results stay contiguous.
                if let Some(ApiContentBlock::ToolResult {
                    content: ToolResultContent::Blocks(blocks),
                    ..
                }) = result.last_mut()
                    && blocks
                        .iter()
                        .any(|b| matches!(b, ToolResultContentBlock::Image { .. }))
                {
                    blocks.push(ToolResultContentBlock::Text { text: text.clone() });
                } else {
                    result.push(ApiContentBlock::Text {
                        text: text.clone(),
                        cache_control: None,
                    });
                }
            }
            ContentBlock::AnthropicThinking {
                thinking,
                signature,
            } => {
                result.push(ApiContentBlock::Thinking {
                    thinking: thinking.clone(),
                    signature: signature.clone(),
                });
            }
            ContentBlock::ToolUse {
                id, name, input, ..
            } => {
                result.push(ApiContentBlock::ToolUse {
                    id: sanitize_tool_id(id),
                    name: if is_oauth {
                        map_tool_name_for_oauth(name)
                    } else {
                        name.clone()
                    },
                    input: if input.is_object() {
                        input.clone()
                    } else {
                        serde_json::json!({})
                    },
                    cache_control: None,
                });
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                result.push(ApiContentBlock::ToolResult {
                    tool_use_id: sanitize_tool_id(tool_use_id),
                    content: ToolResultContent::Text(content.clone()),
                    is_error: is_error.unwrap_or(false),
                    cache_control: None,
                });
            }
            ContentBlock::Image { media_type, data } => {
                let img_block = ToolResultContentBlock::Image {
                    source: ApiImageSource {
                        kind: "base64".to_string(),
                        media_type: media_type.clone(),
                        data: data.clone(),
                    },
                };
                if let Some(ApiContentBlock::ToolResult { content, .. }) = result.last_mut() {
                    match content {
                        ToolResultContent::Text(text) => {
                            let text_block = ToolResultContentBlock::Text {
                                text: std::mem::take(text),
                            };
                            *content = ToolResultContent::Blocks(vec![text_block, img_block]);
                        }
                        ToolResultContent::Blocks(blocks) => {
                            blocks.push(img_block);
                        }
                    }
                } else {
                    result.push(ApiContentBlock::Image {
                        source: ApiImageSource {
                            kind: "base64".to_string(),
                            media_type: media_type.clone(),
                            data: data.clone(),
                        },
                        cache_control: None,
                    });
                }
            }
            _ => {}
        }
    }
    result
}

#[path = "lib_tool_schema.rs"]
mod tool_schema;
pub use tool_schema::format_tools;

#[derive(Serialize, Clone)]
pub struct ApiRequest {
    pub model: String,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<ApiSystem>,
    pub messages: Vec<ApiMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ApiToolParam>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ApiToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<ApiMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ApiThinking>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<ApiOutputConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<&'static str>,
    pub stream: bool,
    /// Local effort replay metadata, emitted with the response but absent from the request.
    #[serde(skip)]
    pub effort_record: Option<Value>,
}

#[derive(Serialize, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApiToolChoice {
    None,
}

#[derive(Serialize, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApiThinking {
    Adaptive {
        #[serde(skip_serializing_if = "Option::is_none")]
        display: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        block_binding: Option<ApiThinkingBlockBinding>,
    },
    Enabled {
        budget_tokens: u32,
    },
}

/// Permit the API to discard stale signed reasoning after compaction or a
/// changed system prompt/tool schema instead of rejecting the whole request.
#[derive(Serialize, Clone)]
pub struct ApiThinkingBlockBinding {
    pub prefix_mismatch_behavior: &'static str,
}

#[derive(Serialize, Clone)]
pub struct ApiOutputConfig {
    pub effort: String,
}

#[derive(Serialize, Clone)]
pub struct ApiMetadata {
    pub user_id: String,
}

#[derive(Serialize, Clone)]
#[serde(untagged)]
pub enum ApiSystem {
    Blocks(Vec<ApiSystemBlock>),
}

/// Cache control for prompt caching
#[derive(Serialize, Clone)]
pub struct CacheControlParam {
    #[serde(rename = "type")]
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl: Option<&'static str>,
}

impl CacheControlParam {
    fn ephemeral(cache_ttl_1h: bool) -> Self {
        if cache_ttl_1h {
            Self::ephemeral_1h()
        } else {
            Self {
                kind: "ephemeral",
                ttl: None,
            }
        }
    }

    fn ephemeral_1h() -> Self {
        Self {
            kind: "ephemeral",
            ttl: Some("1h"),
        }
    }
}

#[derive(Serialize, Clone)]
pub struct ApiSystemBlock {
    #[serde(rename = "type")]
    pub block_type: &'static str,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControlParam>,
}

pub fn build_system_param(system: &str, is_oauth: bool, cache_ttl_1h: bool) -> Option<ApiSystem> {
    let mut blocks = Vec::new();
    if is_oauth {
        // Billing attribution block. Required for OAuth acceptance on larger
        // models. Intentionally no identity sentence, see OAUTH_BILLING_HEADER.
        blocks.push(ApiSystemBlock {
            block_type: "text",
            text: format!("x-anthropic-billing-header: {}", OAUTH_BILLING_HEADER),
            cache_control: None,
        });
    }
    if !system.is_empty() {
        blocks.push(ApiSystemBlock {
            block_type: "text",
            text: system.to_string(),
            cache_control: Some(CacheControlParam::ephemeral(cache_ttl_1h)),
        });
    }
    (!blocks.is_empty()).then_some(ApiSystem::Blocks(blocks))
}

pub fn format_messages_for_request(
    messages: &[Message],
    is_oauth: bool,
    api_tools: &[ApiTool],
    native_replay: bool,
    dynamic_context: &str,
    cache_ttl_1h: bool,
) -> Vec<ApiMessage> {
    format_messages_for_request_with_boundary(
        messages,
        is_oauth,
        api_tools,
        native_replay,
        dynamic_context,
        cache_ttl_1h,
    )
    .0
}

/// The second result locates the end of the durable history before request-only
/// messages are appended or merged into its final user message.
pub fn format_messages_for_request_with_boundary(
    messages: &[Message],
    is_oauth: bool,
    api_tools: &[ApiTool],
    native_replay: bool,
    dynamic_context: &str,
    cache_ttl_1h: bool,
) -> (Vec<ApiMessage>, (usize, usize)) {
    let stable_end = messages
        .iter()
        .position(Message::is_request_only)
        .unwrap_or(messages.len());
    let (history, suffix) = messages.split_at(stable_end);
    let mut out = format_messages_with_native(history, is_oauth, api_tools, native_replay);
    add_message_cache_breakpoint(&mut out, cache_ttl_1h);
    let boundary = (
        out.len(),
        out.last().map_or(0, |message| message.content.len()),
    );

    for message in format_messages_with_native(suffix, is_oauth, api_tools, native_replay) {
        append_request_message(&mut out, message);
    }
    // A native pause_turn must be continued with the assistant message last.
    if !dynamic_context.trim().is_empty() && !out.last().is_some_and(is_paused_server_tool_turn) {
        append_request_message(
            &mut out,
            ApiMessage {
                role: "user".to_string(),
                content: vec![ApiContentBlock::Text {
                    text: format!(
                        "<system-reminder>\n{}\n</system-reminder>",
                        dynamic_context.trim()
                    ),
                    cache_control: None,
                }],
            },
        );
    }
    (out, boundary)
}

fn append_request_message(messages: &mut Vec<ApiMessage>, message: ApiMessage) {
    if message.role == "user"
        && let Some(last) = messages.last_mut()
        && last.role == "user"
    {
        last.content.extend(message.content);
    } else {
        messages.push(message);
    }
}

/// Anchor the latest reusable block and the stable boundary before the newest
/// assistant message. The latter is normally the prior request's tail, and is
/// explicit even when a large tool round puts it outside the API's lookback.
/// Tools and system reserve one slot each and share the same TTL with messages.
pub fn add_message_cache_breakpoint(messages: &mut [ApiMessage], cache_ttl_1h: bool) {
    // A placeholder in the live tail may still be replaced by a real result.
    // Once another assistant turn follows it, it is part of historical request
    // content and must not permanently pin both cache markers to that point.
    let provisional_start = messages.last().and_then(|message| {
        (message.role == "user")
            .then(|| {
                message
                    .content
                    .iter()
                    .position(ApiContentBlock::is_provisional_tool_result)
                    .map(|j| (messages.len() - 1, j))
            })
            .flatten()
    });
    let stable_len = provisional_start.map_or(messages.len(), |(i, _)| i + 1);

    let (mut tail, mut previous) = (false, false);
    for (idx, message) in messages[..stable_len].iter_mut().enumerate().rev() {
        if !tail || previous {
            let len = match provisional_start {
                Some((i, j)) if idx == i => j,
                _ => message.content.len(),
            };
            let blocks = &mut message.content[..len];
            if let Some(cache_control) = blocks
                .iter_mut()
                .rev()
                .find_map(ApiContentBlock::cache_control_mut)
            {
                *cache_control = Some(CacheControlParam::ephemeral(cache_ttl_1h));
                jcode_logging::info(&format!(
                    "Conversation caching: breakpoint at message {idx}"
                ));
                if tail {
                    break;
                }
                tail = true;
            }
        }
        if tail && message.role == "assistant" {
            previous = true;
        }
    }
}

#[derive(Clone)]
pub struct ApiMessage {
    pub role: String,
    pub content: Vec<ApiContentBlock>,
}

impl ApiMessage {
    /// A mid-conversation effort control: `{"role": "system", "content": [],
    /// "output_config": {"effort": ...}}`.
    pub fn effort_control(effort: &str) -> Self {
        Self {
            role: "system".to_string(),
            content: vec![ApiContentBlock::EffortControl(effort.to_string())],
        }
    }

    /// The effort this message sets, when it is an effort control.
    pub fn control_effort(&self) -> Option<&str> {
        if self.role != "system" || self.content.is_empty() {
            return None;
        }
        let mut effort = None;
        for block in &self.content {
            let ApiContentBlock::EffortControl(value) = block else {
                return None;
            };
            effort = Some(value.as_str());
        }
        effort
    }

    pub fn is_effort_control(&self) -> bool {
        self.control_effort().is_some()
    }
}

impl Serialize for ApiMessage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        if let Some(effort) = self.control_effort() {
            let mut state = serializer.serialize_struct("ApiMessage", 3)?;
            state.serialize_field("role", "system")?;
            state.serialize_field("content", &[] as &[ApiContentBlock])?;
            state.serialize_field(
                "output_config",
                &ApiOutputConfig {
                    effort: effort.to_string(),
                },
            )?;
            return state.end();
        }
        let mut state = serializer.serialize_struct("ApiMessage", 2)?;
        state.serialize_field("role", &self.role)?;
        state.serialize_field("content", &self.content)?;
        state.end()
    }
}

#[derive(Serialize, Clone)]
#[serde(tag = "type")]
pub enum ApiContentBlock {
    #[serde(rename = "text")]
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControlParam>,
    },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControlParam>,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: ToolResultContent,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControlParam>,
    },
    #[serde(rename = "thinking")]
    Thinking { thinking: String, signature: String },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
    #[serde(rename = "image")]
    Image {
        source: ApiImageSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControlParam>,
    },
    /// Effort carried by a mid-conversation control message. Only valid as the
    /// content of an [`ApiMessage::effort_control`], which serializes it as
    /// the message's `output_config` instead of a content block.
    #[serde(skip)]
    EffortControl(String),
    /// Provider-native block sent back exactly as the API produced it
    /// (`server_tool_use`, `web_search_tool_result`). Its own `type` field is
    /// kept, and its encrypted payloads must not be touched.
    #[serde(untagged)]
    Raw(Value),
}

impl ApiContentBlock {
    fn cache_control_mut(&mut self) -> Option<&mut Option<CacheControlParam>> {
        match self {
            Self::Text { cache_control, .. }
            | Self::ToolUse { cache_control, .. }
            | Self::ToolResult { cache_control, .. }
            | Self::Image { cache_control, .. } => Some(cache_control),
            Self::Thinking { .. }
            | Self::RedactedThinking { .. }
            | Self::EffortControl(_)
            | Self::Raw(_) => None,
        }
    }

    fn is_provisional_tool_result(&self) -> bool {
        matches!(self, Self::ToolResult { content: ToolResultContent::Text(text), is_error: true, .. }
            if history_repair::is_placeholder_tool_result(text, Some(true))
                || text == history_repair::DISPLACED_TOOL_RESULT_TEXT)
    }
}

#[derive(Serialize, Clone)]
#[serde(untagged)]
pub enum ToolResultContent {
    Text(String),
    Blocks(Vec<ToolResultContentBlock>),
}

#[derive(Serialize, Clone)]
#[serde(tag = "type")]
pub enum ToolResultContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image")]
    Image { source: ApiImageSource },
    /// Loads a deferred tool definition (`defer_loading: true`) into context.
    /// The API rejects a tool_result mixing references with other content.
    #[serde(rename = "tool_reference")]
    ToolReference { tool_name: String },
}

#[derive(Serialize, Clone)]
pub struct ApiImageSource {
    #[serde(rename = "type")]
    pub kind: String,
    pub media_type: String,
    pub data: String,
}

#[derive(Serialize, Clone)]
pub struct ApiTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControlParam>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub defer_loading: bool,
}

/// One entry of the request `tools` array: a client tool jcode executes, or an
/// Anthropic server tool (e.g. `web_search_20250305`) the API executes itself.
#[derive(Serialize, Clone)]
#[serde(untagged)]
pub enum ApiToolParam {
    Custom(ApiTool),
    Server(Value),
}

/// Build the request `tools` array. Server tools go right after the eager client
/// tools (behind the tool-cache breakpoint) and before any deferred tools, so
/// loading or unloading deferred tools never shifts them. Returns `None` when
/// there are no tools at all.
pub fn request_tools(custom: Vec<ApiTool>, server: Vec<Value>) -> Option<Vec<ApiToolParam>> {
    let (eager, deferred): (Vec<ApiTool>, Vec<ApiTool>) =
        custom.into_iter().partition(|tool| !tool.defer_loading);
    let mut out: Vec<ApiToolParam> = eager.into_iter().map(ApiToolParam::Custom).collect();
    out.extend(server.into_iter().map(ApiToolParam::Server));
    out.extend(deferred.into_iter().map(ApiToolParam::Custom));
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
#[path = "cache_prefix_invariant_tests.rs"]
mod cache_prefix_invariant_tests;

#[cfg(test)]
#[path = "oauth_tool_schema_tests.rs"]
mod oauth_tool_schema_tests;

#[cfg(test)]
#[path = "trailing_assistant_repair_tests.rs"]
mod trailing_assistant_repair_tests;

#[cfg(test)]
#[path = "duplicate_tool_result_tests.rs"]
mod duplicate_tool_result_tests;

#[cfg(test)]
#[path = "wedge_fixture_check.rs"]
mod wedge_fixture_check;

#[cfg(test)]
#[path = "native_web_search_repair_tests.rs"]
mod native_web_search_repair_tests;

#[cfg(test)]
#[path = "deferred_tools_tests.rs"]
mod deferred_tools_tests;

#[cfg(test)]
mod native_display_accepted;
#[cfg(test)]
mod native_display_legacy;
#[cfg(test)]
mod native_display_probe;
