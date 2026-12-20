use super::*;

pub(super) fn insert_compaction_rows(
    session: &Session,
    rendered: &mut Vec<RenderedMessage>,
    render_start_idx: usize,
) {
    let window_start = session
        .messages
        .get(render_start_idx)
        .and_then(|msg| msg.timestamp);
    let mut rows: Vec<(i64, RenderedMessage)> = session
        .replay_events
        .iter()
        .filter_map(|event| match &event.kind {
            crate::session::StoredReplayEventKind::Compaction {
                method,
                trigger,
                pre_tokens,
                post_tokens,
                duration_ms,
                messages_compacted,
                messages_dropped,
                active_messages,
                summary,
                idle,
            } => {
                if window_start.is_some_and(|start| event.timestamp < start) {
                    return None;
                }
                Some((
                    event.timestamp.timestamp_millis(),
                    compaction_divider_row(
                        method.as_deref(),
                        trigger.as_deref(),
                        *pre_tokens,
                        *post_tokens,
                        *duration_ms,
                        *messages_compacted,
                        *messages_dropped,
                        *active_messages,
                        summary.as_deref(),
                        *idle,
                    ),
                ))
            }
            _ => None,
        })
        .collect();
    rows.sort_by_key(|(at, _)| *at);
    for (at, mut row) in rows {
        // Divider rows carry the compaction's own time so the meta line and the
        // insertion point agree.
        row.timestamp_ms = Some(at);
        let index = rendered
            .iter()
            .position(|existing| existing.timestamp_ms.is_some_and(|other| other > at))
            .unwrap_or(rendered.len());
        rendered.insert(index, row);
    }
}

/// One transcript divider row for a completed compaction.
#[allow(clippy::too_many_arguments)]
fn compaction_divider_row(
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
) -> RenderedMessage {
    RenderedMessage {
        role: "compaction".to_string(),
        content: compaction_divider_content(
            method,
            trigger,
            pre_tokens,
            post_tokens,
            duration_ms,
            messages_compacted,
            messages_dropped,
            active_messages,
            summary,
            idle,
        ),
        timestamp_ms: Some(0),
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
