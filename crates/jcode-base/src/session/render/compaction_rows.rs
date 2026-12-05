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
        codemode: None,
        ask: None,
        attachments: Vec::new(),
        response_stats: None,
        tool_duration_ms: None,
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
        tool_calls: Vec::new(),
        tool_data: None,
        stored_index: None,
        timestamp_ms: Some(0),
    }
}
