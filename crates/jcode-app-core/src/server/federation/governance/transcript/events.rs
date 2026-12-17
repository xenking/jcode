use super::*;

/// Stable source keys for a stored record. Message ids are the record's own
/// identity; replay events are keyed by their stored timestamp.
pub(super) fn record_keys(message: &StoredMessage) -> (i64, String) {
    let time = message
        .timestamp
        .map(|timestamp| timestamp.timestamp_micros())
        .unwrap_or(i64::MIN);
    (time, format!("m:{}", message.id))
}

pub(super) fn join_text(blocks: &[ContentBlock]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        if let ContentBlock::Text { text, .. } = block {
            parts.push(text.as_str());
        }
    }
    parts.join("\n")
}

/// A partial assistant response checkpointed by a user cancel or a server
/// reload carries this durable marker in its stored text.
pub(super) fn interrupted_text(text: &str) -> bool {
    text.contains(USER_CANCELLED_MARKER)
        || text.contains(crate::session::RELOAD_INTERRUPTED_MARKER.trim())
}

/// Cut on a char boundary and mark the item truncated.
pub(super) fn cap_text(text: &str) -> (String, bool) {
    if text.len() <= MAX_TEXT_BYTES {
        return (text.to_owned(), false);
    }
    let mut end = MAX_TEXT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

pub(super) fn derive(
    session: &Session,
    start: &ScanState,
    filter_after: Option<i64>,
    model: Option<&str>,
    legacy_closes: bool,
) -> (Vec<Candidate>, ScanState) {
    let messages: Vec<&StoredMessage> = session.iter_messages().collect();
    let replays = session.replay_events();
    let model = model.map(str::to_owned);
    let mut out = Vec::new();
    let mut fold = Fold::from_scan(start);
    fold.legacy_closes = legacy_closes;
    let mut message_index = start.messages.min(messages.len());
    let mut replay_index = start.replays.min(replays.len());
    let mut last_message_time = start.last_message_time;
    loop {
        let next_message = messages.get(message_index).map(|message| {
            message
                .timestamp
                .map(|timestamp| timestamp.timestamp_micros())
                .or(last_message_time)
                .unwrap_or(i64::MIN)
        });
        let next_replay = replays
            .get(replay_index)
            .map(|event| event.timestamp.timestamp_micros());
        let take_message = match (next_message, next_replay) {
            (None, None) => break,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some(message), Some(replay)) => message <= replay,
        };
        if take_message {
            let message = messages[message_index];
            if let Some(timestamp) = message.timestamp {
                last_message_time = Some(timestamp.timestamp_micros());
            }
            fold.add_message(message, &model, &mut out);
            message_index += 1;
        } else {
            fold.add_replay(&replays[replay_index], &model, &mut out);
            replay_index += 1;
        }
    }
    if let Some(cutoff) = filter_after {
        out.retain(|candidate| candidate.time >= cutoff);
    }
    let anchor = messages.last().map(|message| message.id.clone());
    let scan = fold.into_scan(messages.len(), replays.len(), last_message_time, anchor);
    (out, scan)
}

/// Context for a seat activated on an existing session: only the genuinely
/// unfinished turn contributes pending tools and usage. Sessions saved before
/// durable `turn_end` rows existed close legacy turns at tool-free assistant
/// messages during this fold.
pub(super) fn activation_scan(session: &Session) -> ScanState {
    let has_markers = session.replay_events().iter().any(|event| {
        matches!(
            &event.kind,
            StoredReplayEventKind::DisplayMessage { role, .. } if role == "turn_end"
        )
    });
    let (_, scan) = derive(session, &ScanState::default(), None, None, !has_markers);
    scan
}
