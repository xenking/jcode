#[cfg(test)]
mod client_ask_tests;
mod context_messages;
#[cfg(test)]
mod image_context_tests;
#[cfg(test)]
mod interruption_notice_tests;
mod owner_prompts;
#[cfg(test)]
mod prompt_count_tests;
mod response_stats;
#[cfg(test)]
mod setting_rows_tests;
pub use owner_prompts::{OwnerPrompt, is_owner_prompt_row};
pub(super) mod todo_receipt;

use super::{Session, StoredDisplayRole, StoredMemoryInjection};
use crate::message::{ContentBlock, Role, ToolCall};
use context_messages::{
    auto_poke_user_message_display_summary, is_auto_poke_user_message, is_internal_system_reminder,
};
use jcode_config_types::ReasoningDisplayMode;
pub use jcode_session_types::{
    RenderedCompactedHistoryInfo, RenderedImage, RenderedImageAnchor, RenderedImageSource,
    RenderedMessage,
};
use std::collections::HashMap;
pub use todo_receipt::tool_result_for_display;
mod user_setting_change;
use user_setting_change::is_user_setting_change;

fn display_replay_rows(
    session: &Session,
    start: usize,
) -> Vec<(chrono::DateTime<chrono::Utc>, RenderedMessage)> {
    let first_prompt = session
        .messages
        .iter()
        .find(|msg| stored_message_is_user_turn(msg));
    let boundary = if start == 0 {
        None
    } else {
        session.messages.get(start).and_then(|msg| msg.timestamp)
    };
    let mut rows: Vec<_> = session
        .replay_events
        .iter()
        .filter_map(|event| {
            let super::StoredReplayEventKind::DisplayMessage { role, content, .. } = &event.kind
            else {
                return None;
            };
            if !matches!(
                role.as_str(),
                "error" | "swarm_worker_notice" | "setting_change"
            ) || boundary.is_some_and(|start| event.timestamp < start)
            {
                return None;
            }
            let mut timestamp = event.timestamp;
            if role == "setting_change" {
                // A move made while the first turn starts lands after that
                // prompt; a fresh session shows no settings before it.
                if is_user_setting_change(content) {
                    return None;
                }
                let prompt_at = first_prompt?.timestamp;
                timestamp = prompt_at.map_or(timestamp, |at| timestamp.max(at));
            }
            Some((
                timestamp,
                RenderedMessage {
                    memory: None,
                    role: role.clone(),
                    content: content.clone(),
                    ..Default::default()
                },
            ))
        })
        .collect();
    rows.sort_by_key(|(timestamp, _)| *timestamp);
    rows
}
/// Number of compacted historical messages shown by default in the UI.
///
/// Compaction still keeps older history out of the active model context, but
/// the transcript should retain recent continuity instead of replacing the
/// entire compacted prefix with a marker.
pub const DEFAULT_VISIBLE_COMPACTED_HISTORY_MESSAGES: usize = 64;

/// Format persisted reasoning/thinking text into the dim+italic markdown used
/// by the live streaming path. Each line is wrapped via the shared `reasoning_line_markup` so resumed
/// sessions render reasoning identically to how it streamed, terminated by a
/// blank line so following answer text renders as a normal paragraph.
///
/// Honors the active `reasoning_display` mode so re-rendered history (reload,
/// resume, remote sync, compaction-window expand) matches the live behavior:
/// - `Off`: persisted reasoning is hidden entirely.
/// - `Current`: only the *live* reasoning block is ever shown, so historical
///   reasoning is hidden on re-render (the live block already streamed and was
///   discarded once the model answered), matching the ephemeral live behavior.
/// - `Full`: every reasoning line is shown (classic behavior).
fn format_reasoning_markup(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    let mode = crate::config::config().display.reasoning_display();
    match mode {
        // In both `Off` and `Current` modes persisted reasoning is not re-rendered:
        // `Current` only ever shows the live block, which is discarded once the
        // model answers, so reloaded history shows no past reasoning.
        ReasoningDisplayMode::Off | ReasoningDisplayMode::Current => return String::new(),
        ReasoningDisplayMode::Full => {}
    }
    let mut out = String::new();
    for line in text.split('\n') {
        out.push_str(&jcode_render_core::reasoning_line_markup(line));
    }
    out.push_str(&jcode_render_core::reasoning_line_markup(
        jcode_render_core::REASONING_PART_BOUNDARY,
    ));
    out.push('\n');
    out
}

fn auto_poke_summary(msg: &super::StoredMessage, tagged: bool) -> Option<&str> {
    if !tagged && msg.display_role.is_none() {
        return auto_poke_user_message_display_summary(msg);
    }
    if !matches!(msg.role, Role::User)
        || !matches!(msg.display_role, None | Some(StoredDisplayRole::System))
    {
        return None;
    }
    let text = msg.content.iter().find_map(|block| match block {
        ContentBlock::Text { text, .. } => Some(text.as_str()),
        _ => None,
    })?;
    jcode_todo_policy::auto_poke_display_summary(text).or_else(|| {
        (tagged && jcode_todo_policy::is_auto_poke_message(text))
            .then(|| jcode_todo_policy::unwrap_auto_poke_reminder(text))
    })
}

fn stored_message_renders_visible_message(msg: &super::StoredMessage) -> bool {
    if is_internal_system_reminder(msg) && auto_poke_summary(msg, true).is_none() {
        return false;
    }

    msg.content.iter().any(|block| match block {
        ContentBlock::Text { text, .. } => !text.is_empty(),
        ContentBlock::ToolResult { .. } => true,
        _ => false,
    })
}

/// A compacted prefix is only truncated when it is genuinely large. Below this
/// many renderable messages we always show the whole prefix, even if the
/// `requested_visible` window is smaller, so short histories stay intact.
const COMPACTED_HISTORY_MIN_RENDERABLE_TO_TRUNCATE: usize = 80;

/// We never truncate a compacted prefix that contains this many user turns or
/// fewer. This guarantees a single very long turn (1 turn, possibly hundreds of
/// tool messages) is never cut off, and short multi-turn histories stay whole.
const COMPACTED_HISTORY_MIN_TURNS_TO_TRUNCATE: usize = 5;

/// A relayed wait is stored as a standalone user text block. Restore its
/// display role before counting prompt ordinals for images and turn footers.
fn is_hosted_swarm_wait(msg: &super::StoredMessage) -> bool {
    msg.role == Role::User
        && msg.display_role.is_none()
        && matches!(
            msg.content.as_slice(),
            [ContentBlock::Text { text, .. }]
                if crate::message::hosted_swarm_wait_outcome(text).is_some()
        )
}

fn stored_message_is_user_turn(msg: &super::StoredMessage) -> bool {
    if !matches!(msg.role, Role::User)
        || msg
            .author
            .as_ref()
            .and_then(jcode_session_types::MessageAuthor::label)
            .is_some()
        || msg.has_context_display_role()
        || is_auto_poke_user_message(msg)
        || super::is_scheduled_task_message(msg)
        || is_internal_system_reminder(msg)
    {
        return false;
    }
    // Tool results use the provider's user role, but render as tool cards,
    // not prompts. Join the visible text just as the renderer does, then use
    // the same legacy-wake classification as DisplayMessage::effective_role.
    let text: String = msg
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } if !is_attached_image_label_text(text) => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    !text.is_empty() && !crate::message::is_background_task_notification_content(&text)
}

fn stored_user_turn_count(
    msg: &super::StoredMessage,
    ask_ids: &std::collections::HashSet<&str>,
) -> usize {
    let prompt = usize::from(stored_message_is_user_turn(msg));
    if !matches!(msg.role, Role::User) || msg.display_role.is_some() {
        return prompt;
    }
    prompt
        + msg
            .content
            .iter()
            .filter(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    *is_error != Some(true)
                        && ask_ids.contains(tool_use_id.as_str())
                        && jcode_session_types::AskRecord::resolve(msg.ask.as_deref(), content)
                            .is_some()
                }
                _ => false,
            })
            .count()
}

fn compacted_history_render_window(
    messages: &[super::StoredMessage],
    compacted_count: usize,
    requested_visible: usize,
) -> (usize, RenderedCompactedHistoryInfo) {
    let compacted_count = compacted_count.min(messages.len());
    let compacted_prefix = &messages[..compacted_count];
    let ask_ids: std::collections::HashSet<&str> = messages
        .iter()
        .flat_map(|msg| msg.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, name, .. }
                if jcode_session_types::is_ask_tool(name) && !id.is_empty() =>
            {
                Some(id.as_str())
            }
            _ => None,
        })
        .collect();
    let total_renderable = compacted_prefix
        .iter()
        .filter(|msg| stored_message_renders_visible_message(msg))
        .count();
    let total_turns = compacted_prefix
        .iter()
        .map(|msg| stored_user_turn_count(msg, &ask_ids))
        .sum::<usize>();

    // Guardrails: only truncate when the prefix is BOTH very long AND has more
    // than a handful of turns. Otherwise show everything. This avoids cutting a
    // single long turn or a short multi-turn history.
    let must_show_all = total_renderable < COMPACTED_HISTORY_MIN_RENDERABLE_TO_TRUNCATE
        || total_turns <= COMPACTED_HISTORY_MIN_TURNS_TO_TRUNCATE;

    let visible_renderable = if must_show_all {
        total_renderable
    } else {
        requested_visible.min(total_renderable)
    };
    let remaining_renderable = total_renderable.saturating_sub(visible_renderable);

    let mut render_start_idx = if visible_renderable == 0 {
        compacted_count
    } else if remaining_renderable == 0 {
        0
    } else {
        let mut seen = 0usize;
        let mut start_idx = compacted_count;
        for (idx, msg) in compacted_prefix.iter().enumerate().rev() {
            if stored_message_renders_visible_message(msg) {
                seen += 1;
                if seen >= visible_renderable {
                    start_idx = idx;
                    break;
                }
            }
        }
        start_idx
    };

    // Snap the start back to a user-turn boundary so the visible window begins
    // at the start of a prompt. This keeps prompt numbering and turn grouping
    // coherent (we never render a half turn at the top).
    if render_start_idx > 0 && render_start_idx < compacted_count {
        let mut boundary = render_start_idx;
        while boundary > 0 && !stored_message_is_user_turn(&compacted_prefix[boundary]) {
            boundary -= 1;
        }
        if stored_message_is_user_turn(&compacted_prefix[boundary]) {
            render_start_idx = boundary;
        }
    }

    // Recompute visible/remaining/hidden after snapping so the reported counts
    // match what is actually rendered.
    let visible_renderable = compacted_prefix[render_start_idx..]
        .iter()
        .filter(|msg| stored_message_renders_visible_message(msg))
        .count();
    let remaining_renderable = total_renderable.saturating_sub(visible_renderable);
    let hidden_user_prompts = compacted_prefix[..render_start_idx]
        .iter()
        .map(|msg| stored_user_turn_count(msg, &ask_ids))
        .sum();

    (
        render_start_idx,
        RenderedCompactedHistoryInfo {
            total_messages: total_renderable,
            visible_messages: visible_renderable,
            remaining_messages: remaining_renderable,
            hidden_user_prompts,
        },
    )
}

fn image_source_for_message(role: Role, tool: Option<&ToolCall>) -> RenderedImageSource {
    if let Some(tool) = tool {
        return RenderedImageSource::ToolResult {
            tool_name: tool.name.clone(),
        };
    }

    match role {
        Role::User => RenderedImageSource::UserInput,
        Role::Assistant => RenderedImageSource::Other {
            role: "assistant".to_string(),
        },
    }
}

fn image_anchor_for_message(
    rendered_role: &str,
    tool: Option<&ToolCall>,
    user_prompt_ordinal: usize,
) -> Option<RenderedImageAnchor> {
    if let Some(tool) = tool {
        return Some(RenderedImageAnchor::ToolCall {
            id: tool.id.clone(),
        });
    }
    if matches!(rendered_role, "user" | "jarvis_user") {
        return Some(RenderedImageAnchor::UserPrompt {
            ordinal: user_prompt_ordinal,
        });
    }
    None
}

fn fallback_image_label_for_tool(tool: &ToolCall) -> Option<String> {
    tool.input
        .get("file_path")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn parse_attached_image_label(text: &str) -> Option<String> {
    let prefix = "[Attached image associated with the preceding tool result: ";
    let suffix = "]";
    text.trim()
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(suffix))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// True when `text` is exactly an attached-image label message (the synthetic
/// "[Attached image associated with the preceding tool result: ...]" text that
/// follows tool-result images). UIs use this to keep user-prompt ordinals
/// consistent between live transcripts (which never show these) and rendered
/// history (which does).
pub fn is_attached_image_label_text(text: &str) -> bool {
    parse_attached_image_label(text).is_some()
}

pub fn render_images(session: &Session) -> Vec<RenderedImage> {
    render_messages_and_images(session).1
}

pub fn has_rendered_images(session: &Session) -> bool {
    session.iter_messages().any(|msg| {
        msg.content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. }))
    })
}

pub fn summarize_tool_calls(
    session: &Session,
    limit: usize,
) -> Vec<crate::protocol::ToolCallSummary> {
    let mut calls: Vec<_> = session
        .iter_messages()
        .rev()
        .flat_map(|msg| newest_message_tool_calls(msg).take(limit))
        .take(limit)
        .collect();
    calls.reverse();
    calls
}

pub fn summarize_message_tool_calls(
    msg: &super::StoredMessage,
    limit: usize,
) -> Vec<crate::protocol::ToolCallSummary> {
    let mut calls: Vec<_> = newest_message_tool_calls(msg).take(limit).collect();
    calls.reverse();
    calls
}

fn newest_message_tool_calls(
    msg: &super::StoredMessage,
) -> impl Iterator<Item = crate::protocol::ToolCallSummary> + '_ {
    let mut brief = None::<Option<String>>;
    msg.content.iter().rev().filter_map(move |block| {
        let ContentBlock::ToolUse { name, input, .. } = block else {
            return None;
        };
        let text = brief.get_or_insert_with(|| {
            msg.content.iter().find_map(|block| match block {
                ContentBlock::Text { text, .. } if !text.trim().is_empty() => {
                    Some(crate::util::truncate_str(text, 200).to_string())
                }
                ContentBlock::OpenAICompaction { .. } => Some("[OpenAI native compaction]".into()),
                _ => None,
            })
        });
        Some(crate::protocol::ToolCallSummary {
            tool_name: crate::util::truncate_str(name, 200).to_string(),
            brief_output: text
                .clone()
                .unwrap_or_else(|| crate::util::truncate_str(&input.to_string(), 200).to_string()),
            timestamp_secs: msg.timestamp.map(|ts| ts.timestamp().max(0) as u64),
        })
    })
}

/// Convert stored session messages into renderable messages (including tool output).
pub fn render_messages(session: &Session) -> Vec<RenderedMessage> {
    render_messages_and_images(session).0
}

pub fn render_messages_and_images(session: &Session) -> (Vec<RenderedMessage>, Vec<RenderedImage>) {
    let (messages, images, _) = render_messages_and_images_with_compacted_history(
        session,
        DEFAULT_VISIBLE_COMPACTED_HISTORY_MESSAGES,
    );
    (messages, images)
}

pub fn render_messages_and_images_with_compacted_history(
    session: &Session,
    compacted_history_visible: usize,
) -> (
    Vec<RenderedMessage>,
    Vec<RenderedImage>,
    Option<RenderedCompactedHistoryInfo>,
) {
    let (messages, images, info, _) =
        render_messages_and_images_internal(session, compacted_history_visible, false);
    (messages, images, info)
}

/// Render history together with the stable identity of each rendered image.
pub fn render_messages_and_images_with_ids(
    session: &Session,
    compacted_history_visible: usize,
) -> (
    Vec<RenderedMessage>,
    Vec<RenderedImage>,
    Option<RenderedCompactedHistoryInfo>,
    Vec<String>,
) {
    render_messages_and_images_internal(session, compacted_history_visible, true)
}

fn render_messages_and_images_internal(
    session: &Session,
    compacted_history_visible: usize,
    include_archived: bool,
) -> (
    Vec<RenderedMessage>,
    Vec<RenderedImage>,
    Option<RenderedCompactedHistoryInfo>,
    Vec<String>,
) {
    let mut rendered: Vec<RenderedMessage> = Vec::new();
    let mut image_ids = Vec::new();
    let image_index = session.image_index();
    let mut images: Vec<RenderedImage> = Vec::new();
    let mut tool_map: HashMap<String, ToolCall> = HashMap::new();
    let mut open_ask_history = None;
    let mut settled_opens = owner_prompts::SettledOpens::default();
    // 0-based ordinal of the next rendered user prompt, used to anchor pasted
    // user images to their prompt in the transcript.
    let mut user_prompt_count = 0usize;
    let compacted_count = session
        .compaction
        .as_ref()
        .map(|state| state.compacted_count.min(session.messages.len()))
        .unwrap_or(0);
    let (render_start_idx, compacted_info) = compacted_history_render_window(
        &session.messages,
        compacted_count,
        compacted_history_visible,
    );
    let compacted_info = (compacted_count > 0).then_some(compacted_info);

    if compacted_count > 0 {
        let visible_compacted = compacted_info
            .as_ref()
            .map(|info| info.visible_messages)
            .unwrap_or(0);
        let remaining_compacted = compacted_info
            .as_ref()
            .map(|info| info.remaining_messages)
            .unwrap_or(0);
        let total_compacted = compacted_info
            .as_ref()
            .map(|info| info.total_messages)
            .unwrap_or(0);
        let mut content = if remaining_compacted == 0 {
            format!(
                "Earlier conversation compacted - showing all {} compacted historical messages. Redraw may be slower while this view is open.",
                total_compacted
            )
        } else if visible_compacted == 0 {
            format!(
                "Earlier conversation compacted - {} historical messages hidden from the UI. Scroll to the top to load older history.",
                remaining_compacted
            )
        } else {
            format!(
                "Earlier conversation compacted - {} older historical messages hidden. Showing {} of {} compacted messages. Scroll to the top to load more.",
                remaining_compacted, visible_compacted, total_compacted
            )
        };
        // History can hydrate a remote client with only a metadata stub. Carry
        // the authoritative prompt offset alongside the existing lazy-window
        // marker rather than asking that client to count its stale local copy.
        if let Some(info) = &compacted_info {
            content.push_str(&format!(
                " Hidden user prompts: {}.",
                info.hidden_user_prompts
            ));
        }
        rendered.push(RenderedMessage {
            role: "system".to_string(),
            content,
            ..Default::default()
        });
    }

    // Error replay records are display-only: never turn provider diagnostics
    // into assistant/user context. Merge them at their original turn boundary
    // so a reconnect shows the failure beneath its wake, not at the latest turn.
    //
    // Completed compactions ride the same channel: they are transcript rows for
    // humans only, and deriving them from the stored session is what makes the
    // divider survive reloads instead of living in one client's memory.
    let mut replay_rows = display_replay_rows(session, render_start_idx)
        .into_iter()
        .peekable();
    // Automatic memory injections are transcript rows for humans only, exactly
    // like errors: the recalled text reached the model as a system reminder, so
    // re-rendering it here must not turn it into user context. Deriving the row
    // from the stored session is what lets a reload show the same
    // "auto-recalled …" line the live client painted.
    // An injection recorded inside the compacted prefix was folded into the
    // summary with the turns around it. Rebuilding the compacted window must
    // not resurrect a stale recall row, even when the guardrail chooses to
    // paint the old messages themselves.
    let compacted_boundary = session
        .compaction
        .as_ref()
        .map(|state| state.compacted_count.min(session.messages.len()))
        .unwrap_or(0);
    let mut memory_rows: Vec<&StoredMemoryInjection> = session
        .memory_injections
        .iter()
        .filter(|injection| {
            injection
                .before_message
                .is_none_or(|before| before >= render_start_idx)
                && (compacted_boundary == 0
                    || injection
                        .before_message
                        .is_none_or(|before| before > compacted_boundary))
        })
        .collect();
    memory_rows.sort_by_key(|injection| injection.before_message.unwrap_or(usize::MAX));
    let mut memory_rows = memory_rows.into_iter().peekable();
    let mut previous_mode = session.messages[..render_start_idx]
        .iter()
        .rev()
        .find_map(Session::mode_notice)
        .and_then(Session::mode_feed_label);

    for (stored_index, msg) in session.messages.iter().enumerate().skip(render_start_idx) {
        while memory_rows.peek().is_some_and(|injection| {
            injection
                .before_message
                .is_none_or(|before| before <= stored_index)
        }) {
            if let Some(injection) = memory_rows.next() {
                rendered.push(memory_injection_row(injection));
            }
        }
        while replay_rows
            .peek()
            .is_some_and(|(timestamp, _)| msg.timestamp.is_some_and(|next| *timestamp < next))
        {
            if let Some((_, row)) = replay_rows.next() {
                rendered.push(row);
            }
        }
        if let Some(reminder) = Session::mode_notice(msg) {
            let label = Session::mode_feed_label(reminder);
            if label != previous_mode {
                if let Some(content) = &label {
                    rendered.push(RenderedMessage {
                        role: "mode_notice".into(),
                        content: content.clone(),
                        stored_index: Some(stored_index),
                        timestamp_ms: msg.timestamp.map(|at| at.timestamp_millis()),
                        ..Default::default()
                    });
                }
                previous_mode = label;
            }
            continue;
        }
        let internal_reminder = is_internal_system_reminder(msg);
        let auto_poke = auto_poke_summary(msg, internal_reminder);
        if internal_reminder && auto_poke.is_none() {
            continue;
        }
        let msg_timestamp_ms = msg.timestamp.map(|at| at.timestamp_millis());

        let swarm_delivery = msg.display_role == Some(StoredDisplayRole::Swarm);
        let wake_role;
        let role = match msg.display_role {
            Some(StoredDisplayRole::AutomaticWake(kinds)) => {
                wake_role = kinds.display_role();
                &wake_role
            }
            Some(role) => role.rendered_role(),
            None if is_hosted_swarm_wait(msg) => "background_task",
            None if is_auto_poke_user_message(msg) => "system",
            None if super::is_scheduled_task_message(msg) => "system",
            None => match msg.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            },
        };
        // Gate continuations are model-facing instructions naming specific
        // todos and fields. In the transcript the user only wants to know a
        // check happened, so replace the body with a one-liner.
        if let Some(summary) = auto_poke {
            rendered.push(RenderedMessage {
                role: "system".to_string(),
                content: summary.to_string(),
                stored_index: Some(stored_index),
                timestamp_ms: msg_timestamp_ms,
                ..Default::default()
            });
            continue;
        }
        let message_role = msg.role.clone();
        let mut text = String::new();
        let mut text_boundaries = Vec::new();
        // Reasoning is accumulated separately so it can be rendered *before* the
        // answer text, matching the live streaming order. Providers persist the
        // assistant turn as `[Text, ReasoningTrace, ToolUse]`, so appending
        // reasoning into `text` in block order would otherwise show the thinking
        // *after* the answer on resume/re-render.
        let mut reasoning = String::new();
        let mut tool_calls: Vec<String> = Vec::new();
        // Keep the owning row, not a second copy of its potentially large input.
        // Native result rows intentionally do not replace this association.
        let mut current_tool: Option<usize> = None;
        let mut last_image_idx: Option<usize> = None;
        // Images from blocks with no owning tool result (e.g. a pasted user
        // screenshot). Their user-prompt ordinal is only known once we know the
        // message actually renders a user prompt, so patch them afterwards.
        let mut pending_prompt_image_indices: Vec<usize> = Vec::new();
        let mut image_ordinal = 0usize;

        for (block_index, block) in msg.content.iter().enumerate() {
            match block {
                ContentBlock::Text { text: t, .. } => {
                    if super::images::image_blobs::is_unavailable_placeholder(t) {
                        image_ordinal += 1;
                    }
                    if super::images::is_archive_marker(t) {
                        let id = super::images::image_id(&session.id, &msg.id, image_ordinal);
                        image_ordinal += 1;
                        let session_image = image_index.reference(&id);
                        if session_image
                            .as_ref()
                            .is_some_and(|image| image.image_id != id)
                        {
                            last_image_idx = None;
                            continue;
                        }
                        if include_archived
                            && let Some(media_type) =
                                super::images::archived_image_media_type(t, &id)
                        {
                            image_ids.push(id.clone());
                            let current_tool =
                                current_tool.and_then(|index| rendered[index].tool_data.as_ref());
                            let anchor =
                                image_anchor_for_message(role, current_tool, user_prompt_count);
                            let is_pending_prompt_anchor = current_tool.is_none() && role == "user";
                            images.push(RenderedImage {
                                session_image,
                                history_message_index: (swarm_delivery || current_tool.is_some())
                                    .then_some(rendered.len()),
                                media_type,
                                data: format!("jcode-lazy:{id}"),
                                label: current_tool.and_then(fallback_image_label_for_tool),
                                source: image_source_for_message(
                                    message_role.clone(),
                                    current_tool,
                                ),
                                anchor,
                            });
                            last_image_idx = Some(images.len() - 1);
                            if is_pending_prompt_anchor {
                                pending_prompt_image_indices.push(images.len() - 1);
                            }
                            continue;
                        }
                    }
                    // The `[Attached image associated with the preceding tool
                    // result: ...]` block is synthetic metadata jcode injects so
                    // the model can associate a label with the image. It lives in
                    // the same (user) turn as the tool result, so if we rendered
                    // it as message text it would surface as a bogus user prompt
                    // (showing up as the "last prompt" instead of the user's real
                    // message). Consume it into the image label and never display
                    // it.
                    if let Some(label) = parse_attached_image_label(t) {
                        if let Some(last_idx) = last_image_idx
                            && let Some(image) = images.get_mut(last_idx)
                        {
                            image.label = Some(label);
                        }
                        continue;
                    }
                    if (role == "user" || swarm_delivery)
                        && super::images::is_image_annotation(t)
                        && t.split_once(": ").is_some_and(|(_, markers)| {
                            markers.split(", ").all(|marker| text.contains(marker))
                        })
                    {
                        // The positioned references already name these images.
                        // The provider annotation is not another transcript line.
                        continue;
                    }
                    let body = super::strip_reload_interruption_marker(t);
                    if role == "assistant" && !text.is_empty() && !body.is_empty() {
                        text_boundaries.push(text.len());
                    }
                    let next_is_image = msg.content.get(block_index + 1).is_some_and(|next| {
                        matches!(next, ContentBlock::Image { .. })
                            || matches!(next, ContentBlock::Text { text, .. } if super::images::is_archive_marker(text))
                    });
                    if (role == "user" || swarm_delivery)
                        && next_is_image
                        && let Some(source) = super::image_catalog::trailing_marker(body)
                    {
                        let local = super::images::image_id(&session.id, &msg.id, image_ordinal);
                        text.push_str(&body[..body.len() - source.len() - 3]);
                        text.push_str(&format!("[#{local}]"));
                    } else {
                        text.push_str(body);
                    }
                }
                ContentBlock::ToolUse {
                    id,
                    name,
                    input,
                    thought_signature,
                } => {
                    let tool_call = ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                        intent: ToolCall::intent_from_input(input),
                        thought_signature: thought_signature.clone(),
                    };
                    tool_map.insert(id.clone(), tool_call);
                    tool_calls.push(name.clone());
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    let combined = format!("{}{}", reasoning, text);
                    if !combined.is_empty() {
                        let reasoning_len = reasoning.len();
                        if matches!(role, "user" | "jarvis_user")
                            && !is_attached_image_label_text(&text)
                        {
                            user_prompt_count += 1;
                        }
                        text.clear();
                        reasoning.clear();
                        push_text_rows(
                            &mut rendered,
                            &mut text_boundaries,
                            reasoning_len,
                            RenderedMessage {
                                role: role.to_string(),
                                content: combined,
                                tool_calls: tool_calls.clone(),
                                stored_index: Some(stored_index),
                                timestamp_ms: msg_timestamp_ms,
                                ..Default::default()
                            },
                        );
                    }

                    let tool = tool_map
                        .get(tool_use_id)
                        .cloned()
                        .unwrap_or_else(|| ToolCall {
                            id: tool_use_id.clone(),
                            name: "tool".to_string(),
                            input: serde_json::Value::Null,
                            intent: None,
                            thought_signature: None,
                        });
                    current_tool = Some(rendered.len());

                    // This is a durable recovery marker, not an answer. The
                    // original ask is re-presented after reconnect and its
                    // result replaces the marker in the stored conversation.
                    if is_error.unwrap_or(false)
                        && jcode_session_types::is_ask_tool(&tool.name)
                        && content.starts_with("[Tool 'ask' interrupted by server reload after ")
                    {
                        continue;
                    }

                    let open_record = (jcode_session_types::is_ask_tool(&tool.name)
                        && tool.input["action"] == "open")
                        .then_some(&tool)
                        .and_then(|tool| {
                            open_ask_history
                                .get_or_insert_with(|| {
                                    super::open_ask_history::load(&session.id).unwrap_or_else(
                                        |error| {
                                            crate::logging::warn(&format!(
                                                "Could not load open decisions: {error}"
                                            ));
                                            Default::default()
                                        },
                                    )
                                })
                                .get(&tool.id)
                                .cloned()
                        });
                    let ask_receipt = settled_opens.classify(
                        &tool.name,
                        &tool.input,
                        content,
                        open_record.is_some(),
                    );
                    rendered.push(RenderedMessage {
                        codemode: msg.codemode.clone().or_else(|| {
                            if !jcode_session_types::is_receipted_wrapper(&tool.name) {
                                return None;
                            }
                            super::background_receipts::load(&session.id, tool_use_id, content)
                                .unwrap_or_else(|error| {
                                    crate::logging::warn(&format!(
                                        "Could not load background tool receipts: {error}"
                                    ));
                                    None
                                })
                        }),
                        ask: open_record.or_else(|| msg.ask.clone()),
                        ask_receipt,
                        memory: msg.memory.clone(),
                        tool_duration_ms: msg.tool_duration_ms,
                        is_error: is_error.unwrap_or(false),
                        role: "tool".to_string(),
                        content: if is_error.unwrap_or(false) {
                            content.clone()
                        } else {
                            tool_result_for_display(&session.id, &tool.name, &tool.input, content)
                                .into_owned()
                        },
                        tool_data: Some(tool),
                        stored_index: Some(stored_index),
                        timestamp_ms: msg_timestamp_ms,
                        ..Default::default()
                    });
                }
                ContentBlock::Reasoning { text: t } | ContentBlock::ReasoningTrace { text: t } => {
                    reasoning.push_str(&format_reasoning_markup(t));
                }
                ContentBlock::AnthropicThinking { .. } | ContentBlock::OpenAIReasoning { .. } => {}
                ContentBlock::Video { .. } => {
                    // Do not send video bytes to image renderers. Keep attachment-only
                    // turns visible even when the submitting client had no marker.
                    if current_tool.is_none() && !msg.content.iter().any(|b| matches!(b, ContentBlock::Text {text, ..} if text.contains("[video "))) {
                        text.push_str("[Video] ");
                    }
                }
                ContentBlock::Image { media_type, data } => {
                    let id = super::images::image_id(&session.id, &msg.id, image_ordinal);
                    image_ordinal += 1;
                    let session_image = image_index.reference(&id);
                    if session_image
                        .as_ref()
                        .is_some_and(|image| image.image_id != id)
                    {
                        last_image_idx = None;
                        continue;
                    }
                    image_ids.push(id);
                    let current_tool =
                        current_tool.and_then(|index| rendered[index].tool_data.as_ref());
                    let anchor = image_anchor_for_message(role, current_tool, user_prompt_count);
                    let is_pending_prompt_anchor =
                        current_tool.is_none() && matches!(role, "user" | "jarvis_user");
                    images.push(RenderedImage {
                        session_image,
                        history_message_index: (swarm_delivery || current_tool.is_some())
                            .then_some(rendered.len()),
                        media_type: media_type.clone(),
                        data: data.clone(),
                        label: current_tool.and_then(fallback_image_label_for_tool),
                        source: image_source_for_message(message_role.clone(), current_tool),
                        anchor,
                    });
                    last_image_idx = Some(images.len().saturating_sub(1));
                    if is_pending_prompt_anchor {
                        pending_prompt_image_indices.push(images.len() - 1);
                    }
                }
                ContentBlock::ProviderNative { provider, item } => {
                    use jcode_message_types::provider_native::provider_native_display;
                    let Some(display) = provider_native_display(provider, item) else {
                        continue;
                    };
                    let Some(output) = display.output else {
                        // Call start: remember the input for the result row.
                        let input = display.input.unwrap_or(serde_json::Value::Null);
                        tool_map.insert(
                            display.id.clone(),
                            ToolCall {
                                intent: ToolCall::intent_from_input(&input),
                                id: display.id,
                                name: display.name,
                                input,
                                thought_signature: None,
                            },
                        );
                        continue;
                    };
                    // Flush text streamed before the search so order matches live.
                    let combined = format!("{}{}", reasoning, text);
                    if !combined.is_empty() {
                        let reasoning_len = reasoning.len();
                        text.clear();
                        reasoning.clear();
                        push_text_rows(
                            &mut rendered,
                            &mut text_boundaries,
                            reasoning_len,
                            RenderedMessage {
                                role: role.to_string(),
                                content: combined,
                                tool_calls: std::mem::take(&mut tool_calls),
                                stored_index: Some(stored_index),
                                timestamp_ms: msg_timestamp_ms,
                                ..Default::default()
                            },
                        );
                    }
                    let tool_data = tool_map.get(&display.id).cloned().unwrap_or_else(|| {
                        let input = display.input.clone().unwrap_or(serde_json::Value::Null);
                        ToolCall {
                            intent: ToolCall::intent_from_input(&input),
                            id: display.id.clone(),
                            name: display.name.clone(),
                            input,
                            thought_signature: None,
                        }
                    });
                    rendered.push(RenderedMessage {
                        role: "tool".to_string(),
                        content: output,
                        tool_data: Some(tool_data),
                        stored_index: Some(stored_index),
                        timestamp_ms: msg_timestamp_ms,
                        ..Default::default()
                    });
                }
                ContentBlock::OpenAICompaction { .. }
                | ContentBlock::ToolReference { .. }
                | ContentBlock::Unknown => {}
            }
        }

        if !reasoning.is_empty() || !text.is_empty() || msg.attachment_data.is_some() {
            if matches!(role, "user" | "jarvis_user") && !is_attached_image_label_text(&text) {
                user_prompt_count += 1;
            }
            // At EOF the buffers are no longer reused. Move the sole nonempty
            // buffer rather than copying it into a new allocation.
            let reasoning_len = reasoning.len();
            let combined = if let Some(metadata) = &msg.attachment_data {
                text_boundaries.clear();
                metadata.display_content.clone()
            } else if reasoning.is_empty() {
                text
            } else if text.is_empty() {
                reasoning
            } else {
                format!("{}{}", reasoning, text)
            };
            push_text_rows(
                &mut rendered,
                &mut text_boundaries,
                reasoning_len,
                RenderedMessage {
                    // A client-opened ask's record rides on its own decision row.
                    ask: msg.ask.clone().filter(|record| record.opened_by.is_some()),
                    attachments: msg
                        .attachment_data
                        .as_ref()
                        .map(|metadata| metadata.items.clone())
                        .unwrap_or_default(),
                    author: msg.author.clone(),
                    role: role.to_string(),
                    content: combined,
                    tool_calls,
                    stored_index: Some(stored_index),
                    timestamp_ms: msg_timestamp_ms,
                    ..Default::default()
                },
            );
        } else if !pending_prompt_image_indices.is_empty() {
            // The message carried images but produced no rendered user prompt;
            // drop the anchor so these images fall back to the transcript tail
            // instead of pointing at the wrong prompt.
            for idx in pending_prompt_image_indices {
                if let Some(image) = images.get_mut(idx) {
                    image.anchor = None;
                }
            }
        }
    }

    // Injections recorded after the last stored message (and those whose
    // position was never recorded) close the transcript.
    for injection in memory_rows {
        rendered.push(memory_injection_row(injection));
    }
    rendered.extend(replay_rows.map(|(_, row)| row));
    insert_compaction_rows(session, &mut rendered, render_start_idx);
    // A row's identity is the durable stored message it came from plus its
    // ordinal among that message's rendered rows. Both survive reload,
    // restart and compaction, while rendered indices do not. Rows with no
    // stored message origin keep `id: None`.
    let mut row_ordinals: HashMap<usize, usize> = HashMap::new();
    for row in &mut rendered {
        let Some(stored_index) = row.stored_index else {
            continue;
        };
        let Some(message) = session.messages.get(stored_index) else {
            continue;
        };
        let ordinal = row_ordinals.entry(stored_index).or_default();
        row.id = Some(format!("{}:{}:{}", session.id, message.id, *ordinal));
        *ordinal += 1;
    }
    response_stats::attach(&session.messages, &mut rendered);
    (rendered, images, compacted_info, image_ids)
}

fn push_text_rows(
    rendered: &mut Vec<RenderedMessage>,
    boundaries: &mut Vec<usize>,
    reasoning_len: usize,
    mut row: RenderedMessage,
) {
    if !boundaries.is_empty() {
        let content = std::mem::take(&mut row.content);
        let mut start = 0;
        for end in boundaries.drain(..).map(|offset| reasoning_len + offset) {
            rendered.push(RenderedMessage {
                content: content[start..end].to_owned(),
                tool_calls: Vec::new(),
                ..row.clone()
            });
            start = end;
        }
        row.content = content[start..].to_owned();
    }
    rendered.push(row);
}

/// One stored memory injection as a transcript row.
///
/// The body is the shared label-plus-display text, so the reloaded row and the
/// live `memory_injected` event a client received cannot disagree about what was
/// recalled.
fn memory_injection_row(injection: &StoredMemoryInjection) -> RenderedMessage {
    RenderedMessage {
        memory: jcode_session_types::MemoryDisplay::auto_recalled(&injection.items),
        role: "memory".to_string(),
        content: jcode_session_types::memory_injection_content(
            injection.count as usize,
            &injection.content,
        ),
        timestamp_ms: Some(injection.timestamp.timestamp_millis()),
        ..Default::default()
    }
}

/// Divider method for a request sent on an expired prompt cache with nothing
/// trimmed. It is a notice, not a compaction.
pub const CACHE_COLD_DIVIDER_METHOD: &str = "cache_cold";

/// The transcript divider body for a compaction: `label` + blank line + detail.
///
/// The label is what a collapsed divider shows (`compacted · snapcompact ·
/// 180k→26k · 12s`); the detail is what a click or expand reveals. Live clients
/// call this for the divider they paint when a compaction completes, and the
/// stored-session renderer calls it for the row that survives reload, so the two
/// can never drift apart.
#[allow(clippy::too_many_arguments)]
pub fn compaction_divider_content(
    method: Option<&str>,
    trigger: Option<&str>,
    pre_tokens: Option<u64>,
    post_tokens: Option<u64>,
    duration_ms: Option<u64>,
    messages_compacted: Option<usize>,
    messages_dropped: Option<usize>,
    active_messages: Option<usize>,
    summary: Option<&str>,
    idle: bool,
) -> String {
    // String writes cannot fail, and these format arguments are only built-in
    // strings and integers, whose Display implementations cannot return Err.
    use std::fmt::Write as _;
    let method = method.unwrap_or("summary");
    if method == CACHE_COLD_DIVIDER_METHOD {
        let size = pre_tokens.map(compact_token_count);
        let label = match &size {
            Some(size) => format!("cache cold · ~{size} prompt"),
            None => "cache cold".to_string(),
        };
        return format!(
            "{label}\n\nThe prompt cache was expected to be cold. The size is an estimate \
             from before the request. Cache writes are not confirmed. Nothing was removed \
             from the conversation."
        );
    }
    let mut parts: Vec<String> = Vec::new();
    if idle {
        parts.push("compacted while waiting".to_string());
    } else {
        parts.push("compacted".to_string());
    }
    parts.push(method.replace('_', " "));
    match (pre_tokens, post_tokens) {
        (Some(pre), Some(post)) => parts.push(format!(
            "{}→{}",
            compact_token_count(pre),
            compact_token_count(post)
        )),
        (Some(pre), None) => parts.push(format!("{}→?", compact_token_count(pre))),
        _ => {}
    }
    if let Some(duration_ms) = duration_ms {
        parts.push(compaction_duration_label(duration_ms));
    }
    let label = parts.join(" · ");

    let mut detail = String::new();
    if let Some(trigger) = trigger {
        let _ = writeln!(detail, "trigger: {trigger}");
    }
    let _ = writeln!(detail, "method: {method}");
    if let Some(pre) = pre_tokens {
        let _ = writeln!(detail, "tokens: {pre} before");
    }
    if let Some(post) = post_tokens {
        let _ = writeln!(detail, "tokens: {post} after");
    }
    if let Some(count) = messages_compacted {
        match method {
            "shake" => {
                let _ = writeln!(detail, "regions elided: {count}");
            }
            "snapcompact" => {
                let _ = writeln!(detail, "messages archived: {count}");
            }
            _ => {
                let _ = writeln!(detail, "messages summarized: {count}");
            }
        }
    }
    if let Some(count) = messages_dropped {
        let _ = writeln!(detail, "messages dropped: {count}");
    }
    if let Some(count) = active_messages {
        let _ = writeln!(detail, "messages kept verbatim: {count}");
    }
    // Snapcompact's summary is a reading guide for the model, not a recap.
    if method == "snapcompact" {
        detail.push_str("\nScroll up to read earlier messages.");
    } else if method != "shake"
        && let Some(summary) = summary.map(str::trim).filter(|summary| !summary.is_empty())
    {
        detail.push('\n');
        detail.push_str(summary);
    }
    if detail.trim().is_empty() {
        label
    } else {
        format!("{label}\n\n{detail}")
    }
}

#[test]
fn snapcompact_divider_explains_how_to_read_older_messages_without_model_instructions() {
    let content = compaction_divider_content(
        Some("snapcompact"),
        Some("automatic"),
        Some(524_000),
        Some(100_000),
        None,
        Some(89),
        None,
        Some(10),
        Some(
            "Resume prior conversation.\n\nArchived transcript scopes:\n\nReading HISTORY:\n\nHISTORY\n===================\n",
        ),
        false,
    );
    let (label, detail) = content.split_once("\n\n").unwrap();
    assert_eq!(label, "compacted · snapcompact · 524k→100k");
    assert!(detail.contains("tokens: 524000 before"), "{detail}");
    assert!(detail.contains("messages archived: 89"), "{detail}");
    assert!(
        detail.contains("Scroll up to read earlier messages."),
        "{detail}"
    );
    assert!(
        !detail.contains("Resume prior conversation") && !detail.contains("HISTORY"),
        "{detail}"
    );
}

#[test]
fn shake_divider_reports_regions_without_an_old_summary() {
    let content = compaction_divider_content(
        Some("shake"),
        Some("shake_cache_expiry"),
        Some(194_793),
        Some(138_332),
        None,
        Some(3),
        None,
        None,
        Some("Old unrelated summary"),
        false,
    );
    assert!(content.contains("regions elided: 3"), "{content}");
    assert!(!content.contains("messages summarized"), "{content}");
    assert!(!content.contains("Old unrelated summary"), "{content}");
}

#[test]
fn summary_divider_still_shows_the_conversation_recap() {
    let content = compaction_divider_content(
        Some("summary"),
        None,
        None,
        None,
        None,
        Some(2),
        None,
        None,
        Some("The user chose the smaller build."),
        false,
    );
    assert!(content.contains("messages summarized: 2"), "{content}");
    assert!(
        content.ends_with("The user chose the smaller build."),
        "{content}"
    );
}

/// Insert one divider row per persisted compaction at its original timestamp.
///
/// The row body is `label` + blank line + `detail`, the same split both clients
/// use: the label is what a collapsed divider shows, and the detail is what a
/// click reveals. Keeping the composition here means the TUI and Desktop can
/// never disagree about what a compaction says.
mod compaction_rows;
use compaction_rows::insert_compaction_rows;

/// `180k`-style token count for compact labels.
fn compact_token_count(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

/// `12s` / `12.4s` / `2m14s` for compact labels.
fn compaction_duration_label(duration_ms: u64) -> String {
    if duration_ms >= 60_000 {
        format!(
            "{}m{}s",
            duration_ms / 60_000,
            (duration_ms % 60_000) / 1_000
        )
    } else if duration_ms >= 10_000 {
        format!("{}s", duration_ms / 1_000)
    } else {
        format!("{:.1}s", duration_ms as f64 / 1_000.0)
    }
}
