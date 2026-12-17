use std::collections::{BTreeMap, BTreeSet};

use jcode_federation_types::{OpId, SeatId};

use super::store::{CoordinatorSeat, RemoteState};
use crate::protocol::swarm_roster::RosterLink;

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

pub(super) fn remote_members(
    seats: &BTreeMap<SeatId, CoordinatorSeat>,
    coordinator: &str,
    requested: &[String],
    target_status: &[String],
    rows: &[crate::protocol::swarm_roster::RosterRow],
) -> Vec<crate::protocol::AwaitedMemberStatus> {
    let roots: Vec<SeatId> = seats
        .values()
        .filter(|seat| seat.coordinator.as_str() == coordinator)
        .map(|seat| seat.attempt.seat)
        .collect();
    let mut included = BTreeSet::new();
    for root in roots {
        for id in descendants(&seats, root) {
            included.insert(id);
        }
    }
    let mut out = Vec::new();
    for id in included {
        let Some(seat) = seats.get(&id) else {
            continue;
        };
        if !matches!(
            seat.state,
            RemoteState::Committed
                | RemoteState::StopPending
                | RemoteState::StopUnconfirmed
                | RemoteState::Stopped
        ) {
            continue;
        }
        let address = seat.address.clone();
        let requested_as = if requested.is_empty() {
            None
        } else {
            requested.iter().find(|target| {
                let target = target.as_str();
                target == address
                    || target == seat.attempt.seat.0.to_string()
                    || seat
                        .executor
                        .as_ref()
                        .is_some_and(|session| session.as_str() == target)
            })
        };
        if !requested.is_empty() && requested_as.is_none() {
            continue;
        }
        let row = rows.iter().find(|row| row.address == address);
        let unreachable = row.is_some_and(|row| row.link == RosterLink::Unreachable);
        let status = if seat.state == RemoteState::Stopped {
            "stopped".to_string()
        } else if unreachable || seat.state == RemoteState::StopUnconfirmed {
            "unreachable".to_string()
        } else if let Some(status) = &seat.reported_status {
            status.clone()
        } else {
            // Without an executor report the roster lifecycle alone cannot
            // prove the worker finished; wait for the report that carries it.
            let derived = row
                .and_then(|row| row.execution.as_ref())
                .map(|execution| lifecycle_status(&execution.lifecycle))
                .unwrap_or_else(|| "running".to_string());
            if derived == "ready" || derived == "completed" {
                "running".to_string()
            } else {
                derived
            }
        };
        let done = status == "unreachable" || target_status.iter().any(|s| s == &status);
        let friendly = address.split('@').next().map(str::to_string);
        out.push(crate::protocol::AwaitedMemberStatus {
            session_id: requested_as.cloned().unwrap_or(address),
            friendly_name: friendly,
            status,
            done,
            completion_report: seat.report.clone(),
        });
    }
    out
}
