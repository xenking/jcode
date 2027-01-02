use super::RenderedMessage;
use crate::session::Session;

impl Session {
    /// Resolve the stored origin and row ordinal without rendering image data.
    /// The caller must check that the requested row exists on this message.
    pub fn history_row_origin(&self, row_id: &str) -> Option<(usize, usize)> {
        let mut fields = row_id
            .strip_prefix(self.id())?
            .strip_prefix(':')?
            .rsplitn(4, ':');
        let (Ok(row), Ok(occurrence)) = (
            fields.next()?.parse::<usize>(),
            fields.next()?.parse::<usize>(),
        ) else {
            return None;
        };
        let stamp = match fields.next()? {
            "none" => None,
            value => match value.parse::<i64>() {
                Ok(ms) => Some(ms),
                Err(_) => return None,
            },
        };
        let id = fields.next()?;
        let (index, _) = self
            .iter_messages()
            .enumerate()
            .filter(|(_, message)| {
                message.id == id && message.timestamp.map(|at| at.timestamp_millis()) == stamp
            })
            .nth(occurrence)?;
        let stamp = stamp.map_or_else(|| "none".into(), |ms| ms.to_string());
        (row_id == format!("{}:{id}:{stamp}:{occurrence}:{row}", self.id())).then_some((index, row))
    }
}

pub(super) fn push_text_rows(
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

/// Attach response statistics and the stable identity of each stored row.
pub(super) fn finalize(session: &Session, rendered: &mut [RenderedMessage]) {
    super::response_stats::attach_with_coverage(
        &session.messages,
        &session.omitted_response_after,
        rendered,
    );
    // A row's identity is the stored message's id and timestamp (which callers
    // can duplicate or leave empty), the duplicate ordinal among messages with
    // that same key, and the row ordinal within that message. These survive
    // reload, restart (including middle insertions), and compaction, while
    // vector indices and rendered windows do not. Rows with no stored message
    // origin keep `id: None`.
    let mut occurrence_counts: std::collections::HashMap<(&str, Option<i64>), usize> =
        std::collections::HashMap::new();
    let mut message_occurrences = Vec::with_capacity(session.messages.len());
    for message in &session.messages {
        let key = (
            message.id.as_str(),
            message.timestamp.map(|at| at.timestamp_millis()),
        );
        let occurrence = occurrence_counts.entry(key).or_default();
        message_occurrences.push(*occurrence);
        *occurrence += 1;
    }
    let mut row_ordinals: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::new();
    for row in rendered {
        let Some(stored_index) = row.stored_index else {
            continue;
        };
        let Some(message) = session.messages.get(stored_index) else {
            continue;
        };
        if super::super::images::is_archive_marker_only(&row.content) {
            continue;
        }
        let ordinal = row_ordinals.entry(stored_index).or_default();
        let timestamp = message.timestamp.map(|at| at.timestamp_millis());
        let timestamp_key = timestamp.map_or_else(|| "none".to_string(), |ms| ms.to_string());
        let occurrence = message_occurrences.get(stored_index).copied().unwrap_or(0);
        row.id = Some(format!(
            "{}:{}:{}:{}:{}",
            session.id, message.id, timestamp_key, occurrence, *ordinal
        ));
        *ordinal += 1;
    }
}
