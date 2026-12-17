use std::collections::BTreeMap;

use jcode_federation_types::{OpId, SeatId};

use super::store::CoordinatorSeat;

pub(super) fn format_time(ms: u64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .map(|time| time.format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

pub(super) fn find_target(
    seats: &BTreeMap<SeatId, CoordinatorSeat>,
    target: &str,
) -> Option<SeatId> {
    let bare = target.strip_prefix("seat:").unwrap_or(target);
    if let Ok(op) = bare.parse::<OpId>() {
        let id = SeatId(op);
        if seats.contains_key(&id) {
            return Some(id);
        }
    }
    seats
        .values()
        .find(|seat| seat.address == target)
        .or_else(|| {
            seats.values().find(|seat| {
                seat.executor
                    .as_ref()
                    .is_some_and(|session| session.as_str() == target)
            })
        })
        .map(|seat| seat.attempt.seat)
}

pub(super) fn lifecycle_status(
    lifecycle: &crate::protocol::swarm_roster::RosterLifecycle,
) -> String {
    use crate::protocol::swarm_roster::RosterLifecycle;
    match lifecycle {
        RosterLifecycle::Idle => "ready",
        RosterLifecycle::Running => "running",
        RosterLifecycle::Waiting => "waiting",
        RosterLifecycle::Blocked => "blocked",
        RosterLifecycle::Completed => "completed",
        RosterLifecycle::Failed => "failed",
        RosterLifecycle::Stopped { .. } => "stopped",
    }
    .to_string()
}

pub(super) fn sanitize(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
                ch
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "worker".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(super) fn descendants(seats: &BTreeMap<SeatId, CoordinatorSeat>, root: SeatId) -> Vec<SeatId> {
    let mut out = vec![root];
    let mut index = 0;
    while index < out.len() {
        let current = out[index];
        index += 1;
        for seat in seats.values() {
            if seat.parent == Some(current) && !out.contains(&seat.attempt.seat) {
                out.push(seat.attempt.seat);
            }
        }
    }
    out
}
