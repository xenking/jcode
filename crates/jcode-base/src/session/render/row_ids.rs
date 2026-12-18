use super::RenderedMessage;
use crate::session::Session;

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
    super::response_stats::attach(&session.messages, rendered);
    // A row's identity is the durable stored message it came from plus its
    // ordinal among that message's rendered rows. Both survive reload,
    // restart and compaction, while rendered indices do not. Rows with no
    // stored message origin keep `id: None`.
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
        row.id = Some(format!("{}:{}:{}", session.id, message.id, *ordinal));
        *ordinal += 1;
    }
}
