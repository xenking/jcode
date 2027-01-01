use super::{ContentBlock, Message, Role};
use crate::provider::openai_request::openai_encrypted_content_fallback_summary;
use crate::session::{StoredDisplayRole, StoredMessage};
use jcode_compaction_core::truncate_str_boundary;
use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
};

pub const MISSING_NATIVE_SUMMARY: &str = "This provider cannot read the OpenAI compaction checkpoint, and no readable summary or original compacted history was available. Earlier context may be incomplete.";

const RECENT_USER_TEXT_BYTES: usize = 12 * 1024;
const PLAN_BYTES: usize = 4 * 1024;
const PLAN_PREFIX: &str = "<system-reminder>\n## Plan status at the compaction checkpoint\n\nThis is the recorded todo state when history was compacted. Later todo results supersede it. Do not redo completed items or resume cancelled items.\n";
const CURRENT_PLAN_PREFIX: &str = "<system-reminder>\n## Current todo plan\n\nThis is the current recorded todo state and supersedes the checkpoint. Do not redo completed items or resume cancelled items.\n";

pub fn openai_native_replay_route(provider: &str, model: &str) -> bool {
    provider.eq_ignore_ascii_case("openai")
        && model.trim() != jcode_provider_core::CHATGPT_WEB_MODEL
}

pub fn oversized_native_summary(encrypted_content_len: usize, readable: Option<String>) -> String {
    let warning = openai_encrypted_content_fallback_summary(encrypted_content_len);
    match readable {
        Some(text) => format!("{warning}\n\n{text}"),
        None => warning,
    }
}

pub fn format_compaction_plan(session_id: &str) -> anyhow::Result<String> {
    let todos = crate::todo::load_todos(session_id)?;
    if todos.is_empty() {
        return Ok(String::new());
    }
    let mut text = PLAN_PREFIX.to_string();
    let plan = crate::todo::load_plan(session_id).unwrap_or_else(|error| {
        crate::logging::warn(&format!(
            "Could not load todo plan for compaction of {session_id}: {error:#}"
        ));
        Default::default()
    });
    if let Some(intent) = plan
        .user_intention
        .as_deref()
        .filter(|intent| !intent.trim().is_empty())
    {
        writeln!(text, "User intent: {}", truncate_str_boundary(intent, 512))?;
    }
    const OMITTED: &str = "- … (additional todo entries omitted)\n";
    const END: &str = "</system-reminder>";
    // Closed work is counted, never listed. A long plan's completed items would
    // otherwise spend the whole reminder budget on rows no reader may redo.
    let mut completed = 0usize;
    let mut cancelled = 0usize;
    for todo in todos
        .iter()
        .filter(|item| !crate::todo::is_incomplete_todo(item))
    {
        if crate::todo::todo_status_is_cancelled(&todo.status) {
            cancelled += 1;
        } else {
            completed += 1;
        }
    }
    let mut closed = Vec::new();
    if completed > 0 {
        closed.push(format!("{completed} completed"));
    }
    if cancelled > 0 {
        closed.push(format!("{cancelled} cancelled"));
    }
    let closed_line =
        (!closed.is_empty()).then(|| format!("- {} (not listed)\n", closed.join(", ")));
    let closed_len = closed_line.as_ref().map_or(0, String::len);
    for todo in todos
        .iter()
        .filter(|item| crate::todo::is_incomplete_todo(item))
    {
        let status = match todo.status.as_str() {
            "in_progress" => "[>]",
            _ => "[ ]",
        };
        let group = todo.group.as_deref().unwrap_or_default();
        let remaining =
            PLAN_BYTES.saturating_sub(text.len() + OMITTED.len() + END.len() + closed_len);
        if remaining < 32 {
            text.push_str(OMITTED);
            break;
        }
        let group = truncate_str_boundary(group, 128.min(remaining / 4));
        let limit = 768.min(remaining.saturating_sub(group.len() + 36));
        let content = truncate_str_boundary(&todo.content, limit);
        let ellipsis = if content.len() < todo.content.len() {
            "…"
        } else {
            ""
        };
        write!(text, "- {status} ")?;
        if let Some(phase) = todo.stage {
            write!(text, "Phase {phase} ")?;
        }
        if !group.is_empty() {
            write!(text, "({group}) ")?;
        }
        writeln!(text, "{content}{ellipsis}")?;
    }
    if let Some(closed_line) = closed_line {
        text.push_str(&closed_line);
    }
    let goals = crate::todo::load_goals(session_id).unwrap_or_else(|error| {
        crate::logging::warn(&format!(
            "Could not load todo goals for compaction of {session_id}: {error:#}"
        ));
        Vec::new()
    });
    for goal in goals {
        let Some(check) = goal
            .feedback_loop
            .as_deref()
            .filter(|check| !check.trim().is_empty())
        else {
            continue;
        };
        let remaining = PLAN_BYTES.saturating_sub(text.len() + END.len());
        if remaining < 64 {
            break;
        }
        let group = truncate_str_boundary(
            goal.group.as_deref().unwrap_or("plan"),
            128.min(remaining / 4),
        );
        let check =
            truncate_str_boundary(check, 512.min(remaining.saturating_sub(group.len() + 16)));
        writeln!(text, "Goal ({group}): {check}")?;
    }
    text.push_str(END);
    Ok(text)
}

pub(super) fn current_plan_update(
    plan: &str,
    checkpoint: &str,
    latest: Option<&str>,
) -> Option<Message> {
    if latest.is_none() && checkpoint == plan {
        return None;
    }
    let content = plan
        .strip_prefix(PLAN_PREFIX)
        .unwrap_or("The todo plan is now empty.\n</system-reminder>");
    (latest != Some(content)).then(|| checkpoint_text(&format!("{CURRENT_PLAN_PREFIX}{content}")))
}

pub(super) fn stored_plan_update(message: &StoredMessage) -> Option<&str> {
    match (
        &message.role,
        message.display_role,
        message.content.as_ref(),
    ) {
        (Role::User, Some(StoredDisplayRole::System), [ContentBlock::Text { text, .. }]) => {
            text.strip_prefix(CURRENT_PLAN_PREFIX)
        }
        _ => None,
    }
}

pub(super) fn project_append_only_plan_updates<'a>(
    messages: &mut [Message],
    checkpoint: Option<&str>,
    active: impl Iterator<Item = &'a StoredMessage>,
) {
    let updates: HashMap<_, _> = active
        .filter_map(|row| {
            let body = stored_plan_update(row)?;
            Some(((row.timestamp, body), body))
        })
        .collect();
    let mut previous = checkpoint.and_then(|plan| plan.strip_prefix(PLAN_PREFIX));
    for message in messages {
        let (Role::User, [ContentBlock::Text { text, .. }]) =
            (&message.role, message.content.as_ref())
        else {
            continue;
        };
        let Some(projected) = text.strip_prefix(CURRENT_PLAN_PREFIX) else {
            continue;
        };
        let Some(&stored) = updates.get(&(message.timestamp, projected)) else {
            continue;
        };
        // Derive this row from the checkpoint and earlier stored rows only.
        // Reloads and later edits must not change a previously sent item.
        if let Some(delta) = previous.and_then(|old| plan_delta(old, stored, text.len()))
            && let [ContentBlock::Text { text, .. }] = message.content.as_mut()
        {
            *text = delta;
        }
        previous = Some(stored);
    }
}

fn plan_delta(old: &str, new: &str, full_len: usize) -> Option<String> {
    const START: &str = "<system-reminder>\n## Todo plan changes\n\nApply this diff to the previous todo plan body.\n";
    const END: &str = "</system-reminder>";
    let diff = similar::TextDiff::from_lines(
        old.strip_suffix(END).unwrap_or(old),
        new.strip_suffix(END).unwrap_or(new),
    );
    let patch = diff.unified_diff().context_radius(0).to_string();
    (!patch.is_empty() && START.len() + patch.len() + END.len() < full_len)
        .then(|| format!("{START}{patch}{END}"))
}

pub(super) fn project_current_plan<'a>(
    messages: &mut Vec<Message>,
    checkpoint_index: Option<usize>,
    active: impl Iterator<Item = &'a StoredMessage>,
) {
    let updates: HashSet<_> = active
        .filter_map(|row| Some((row.timestamp, stored_plan_update(row)?)))
        .collect();
    let mut index = 0;
    let mut latest = None;
    messages.retain(|message| {
        let is_update = matches!(
            (&message.role, message.content.as_ref()),
            (Role::User, [ContentBlock::Text { text, .. }])
                if text.strip_prefix(CURRENT_PLAN_PREFIX)
                    .is_some_and(|body| updates.contains(&(message.timestamp, body)))
        );
        let is_plan = checkpoint_index == Some(index) || is_update;
        index += 1;
        if is_plan {
            latest = Some(message.clone());
        }
        !is_plan
    });
    if let Some(plan) = latest {
        use jcode_message_types::provider_native as native;
        let paused_native = messages.last().is_some_and(|message| {
            message.role == Role::Assistant
                && matches!(message.content.last(), Some(ContentBlock::ProviderNative { provider, item })
                    if provider == native::PROVIDER_NATIVE_ANTHROPIC
                        && item.get("type").and_then(|kind| kind.as_str())
                            .is_some_and(native::is_anthropic_server_tool_block))
        });
        if paused_native {
            // Anthropic must receive the paused assistant message last.
            messages.insert(messages.len() - 1, plan);
        } else {
            messages.push(plan.into_request_only());
        }
    }
}

pub(super) fn checkpoint_text(text: &str) -> Message {
    Message {
        timestamp: None,
        ..Message::user(text)
    }
}

pub(super) fn retained_checkpoint_messages(
    mut compacted: std::slice::Iter<'_, StoredMessage>,
) -> Vec<Message> {
    let mut budget = RECENT_USER_TEXT_BYTES;
    let mut recent = Vec::new();
    for message in compacted.clone().rev() {
        if message.role != Role::User || !crate::session::is_visible_conversation_message(message) {
            continue;
        }
        if message.content.iter().any(|block| {
            !matches!(
                block,
                ContentBlock::Text { .. } | ContentBlock::Image { .. }
            )
        }) {
            continue;
        }
        let bytes = message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.len()),
                _ => None,
            })
            .sum::<usize>();
        if bytes == 0 || bytes + 32 > budget {
            continue;
        }
        budget -= bytes + 32;
        recent.push(Message {
            role: Role::User,
            content: message
                .content
                .iter()
                .filter(|block| matches!(block, ContentBlock::Text { .. }))
                .cloned()
                .collect::<Vec<_>>()
                .into(),
            timestamp: None,
            tool_duration_ms: None,
        });
    }
    recent.reverse();
    let environment = compacted.find_map(|message| {
        if message.display_role != Some(StoredDisplayRole::System) {
            return None;
        }
        message.content.iter().find_map(|block| match block {
            ContentBlock::Text { text, .. }
                if text.starts_with(crate::session::SESSION_CONTEXT_PREFIX) =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
    });
    if let Some(environment) = environment {
        recent.insert(0, checkpoint_text(environment));
    }
    recent
}

/// Native compaction is opaque. Keep extractive recovery notes, not a claim
/// that we can decode the checkpoint or reproduce its model-written summary.
pub fn native_compaction_transcript_summary(messages: &[Message]) -> Option<String> {
    const MAX_BYTES: usize = 12 * 1024;
    const MAX_EXCERPT: usize = 1_024;
    let mut budget = MAX_BYTES;
    let mut excerpts = Vec::new();
    'history: for message in messages.iter().rev() {
        if message.is_internal_system_reminder() {
            continue;
        }
        for block in message.content.iter().rev() {
            let (label, text) = match block {
                ContentBlock::Text { text, .. } => (
                    if message.role == Role::User {
                        "User"
                    } else {
                        "Assistant"
                    },
                    text,
                ),
                ContentBlock::ToolResult { content, .. } => ("Tool result", content),
                _ => continue,
            };
            if text.trim().is_empty() {
                continue;
            }
            if budget < 128 {
                break 'history;
            }
            let excerpt = truncate_str_boundary(text, MAX_EXCERPT.min(budget - 32));
            budget -= excerpt.len() + 32;
            let ellipsis = if excerpt.len() < text.len() {
                "…"
            } else {
                ""
            };
            excerpts.push(format!("{label}: {excerpt}{ellipsis}"));
        }
    }
    if excerpts.is_empty() {
        return None;
    }
    excerpts.reverse();
    Some(format!(
        "OpenAI's native checkpoint is provider-specific. These recent excerpts recover part of the compacted history; consult session_search for exact earlier details.\n\n{}",
        excerpts.join("\n\n")
    ))
}
