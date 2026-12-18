//! Remote seats of a swarm rooted on this daemon, read from the federation
//! roster. Each Observe roster row whose coordinator session is a member of
//! the rooted swarm is one remote seat. Execute rows are seats another daemon
//! roots here and never enter this log.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::atomic::{AtomicU64, Ordering},
    sync::{Mutex, PoisonError},
};

use jcode_federation_types::{
    Cursor, OpId,
    governance::{RemoteLink, RemoteSeat, RemoteStop, Seat, SeatId, SeatStatus, SwarmId},
};
use tokio::sync::broadcast;

use super::projection::Epoch;
use crate::protocol::swarm_roster::{RosterLifecycle, RosterLink, RosterRow, RosterStop};

/// Retained status changes per daemon boot. Older changes turn into a cursor
/// gap so a reconnecting client re-inspects instead of missing one silently.
const MAX_ENTRIES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RemoteEntryKind {
    Status {
        status: SeatStatus,
        remote: RemoteSeat,
    },
    Left,
}

#[derive(Clone, Debug)]
pub(super) struct RemoteEntry {
    pub(super) cursor: Cursor,
    pub(super) session: String,
    pub(super) seat: SeatId,
    pub(super) kind: RemoteEntryKind,
    /// Set for a departure emitted because a coordinator left this swarm.
    pub(super) swarm: Option<SwarmId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Present {
    session: String,
    status: SeatStatus,
    remote: RemoteSeat,
}

#[derive(Default)]
struct State {
    present: HashMap<SeatId, Present>,
    entries: VecDeque<RemoteEntry>,
    evicted_through: Option<Cursor>,
    visible: HashMap<SwarmId, HashSet<SeatId>>,
}

pub(super) struct RemoteWindow {
    pub(super) entries: Vec<RemoteEntry>,
    pub(super) floor: Option<Cursor>,
}

pub(super) struct RemoteSeats {
    inner: Mutex<State>,
    wake: broadcast::Sender<()>,
}

impl RemoteSeats {
    pub(super) fn new() -> Self {
        Self {
            inner: Mutex::new(State::default()),
            wake: broadcast::channel(16).0,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn subscribe(&self) -> broadcast::Receiver<()> {
        self.wake.subscribe()
    }

    /// Record every change from `rows` (Observe rows only) as a cursor event.
    pub(super) fn refresh(&self, rows: &[(String, RosterRow)], epoch: Epoch, counter: &AtomicU64) {
        let mut state = self.lock();
        let mut current: HashMap<SeatId, Present> = HashMap::new();
        for (session, row) in rows {
            if row.hosted_here {
                continue;
            }
            let Ok(op) = row.seat_id.parse::<OpId>() else {
                crate::logging::debug(&format!(
                    "governance roster row has an unreadable seat id: {}",
                    row.seat_id
                ));
                continue;
            };
            current.insert(
                SeatId(op),
                Present {
                    session: session.clone(),
                    status: status_of(row),
                    remote: remote_of(row),
                },
            );
        }
        let mut changes: Vec<(SeatId, RemoteEntryKind, String)> = Vec::new();
        for (seat, present) in &current {
            if state.present.get(seat) == Some(present) {
                continue;
            }
            changes.push((
                *seat,
                RemoteEntryKind::Status {
                    status: present.status.clone(),
                    remote: present.remote.clone(),
                },
                present.session.clone(),
            ));
        }
        for (seat, present) in &state.present {
            if !current.contains_key(seat) {
                changes.push((*seat, RemoteEntryKind::Left, present.session.clone()));
            }
        }
        if changes.is_empty() {
            return;
        }
        changes.sort_by_key(|(seat, _, _)| *seat);
        for (seat, kind, session) in changes {
            push_entry(
                &mut state,
                RemoteEntry {
                    cursor: epoch.cursor(counter.fetch_add(1, Ordering::SeqCst)),
                    session,
                    seat,
                    kind,
                    swarm: None,
                },
            );
        }
        state.present = current;
        drop(state);
        if self.wake.send(()).is_err() {
            crate::logging::debug("governance remote seat change had no listeners");
        }
    }

    /// Record seats that stopped being visible to `swarm` because their
    /// coordinator session left its membership set. Roster rows can remain
    /// after a coordinator disables the swarm feature, so replay must emit
    /// the departure even though those rows are still in `present`.
    pub(super) fn sync_visibility(
        &self,
        swarm: SwarmId,
        sessions: &HashSet<String>,
        epoch: Epoch,
        counter: &AtomicU64,
    ) {
        let mut state = self.lock();
        let current: HashSet<SeatId> = state
            .present
            .iter()
            .filter(|(_, present)| sessions.contains(&present.session))
            .map(|(seat, _)| *seat)
            .collect();
        let previous = state.visible.get(&swarm).cloned().unwrap_or_default();
        if previous == current {
            return;
        }
        let mut departed: Vec<(SeatId, String)> = previous
            .difference(&current)
            .map(|seat| {
                let session = state
                    .present
                    .get(seat)
                    .map(|present| present.session.clone())
                    .unwrap_or_default();
                (*seat, session)
            })
            .collect();
        departed.sort_by_key(|(seat, _)| *seat);
        for (seat, session) in departed {
            push_entry(
                &mut state,
                RemoteEntry {
                    cursor: epoch.cursor(counter.fetch_add(1, Ordering::SeqCst)),
                    session,
                    seat,
                    kind: RemoteEntryKind::Left,
                    swarm: Some(swarm),
                },
            );
        }
        state.visible.insert(swarm, current);
        drop(state);
        if self.wake.send(()).is_err() {
            crate::logging::debug("governance remote seat change had no listeners");
        }
    }

    pub(super) fn snapshot(&self, sessions: &HashSet<String>) -> Vec<Seat> {
        self.lock()
            .present
            .iter()
            .filter(|(_, present)| sessions.contains(&present.session))
            .map(|(seat, present)| Seat {
                id: *seat,
                label: label_of(&present.remote.address),
                status: present.status.clone(),
                remote: Some(present.remote.clone()),
            })
            .collect()
    }

    pub(super) fn find(
        &self,
        seat: SeatId,
        sessions: &HashSet<String>,
    ) -> Option<(String, RemoteSeat, SeatStatus)> {
        let state = self.lock();
        state
            .present
            .get(&seat)
            .filter(|present| sessions.contains(&present.session))
            .map(|present| {
                (
                    present.session.clone(),
                    present.remote.clone(),
                    present.status.clone(),
                )
            })
    }

    pub(super) fn window(&self, swarm: SwarmId, sessions: &HashSet<String>) -> RemoteWindow {
        let state = self.lock();
        RemoteWindow {
            entries: state
                .entries
                .iter()
                .filter(|entry| sessions.contains(&entry.session) || entry.swarm == Some(swarm))
                .cloned()
                .collect(),
            floor: state.evicted_through,
        }
    }
}

fn push_entry(state: &mut State, entry: RemoteEntry) {
    state.entries.push_back(entry);
    if state.entries.len() > MAX_ENTRIES
        && let Some(evicted) = state.entries.pop_front()
    {
        state.evicted_through = Some(
            state
                .evicted_through
                .map_or(evicted.cursor, |prior| prior.max(evicted.cursor)),
        );
    }
}

fn label_of(address: &str) -> Option<String> {
    let name = address.split_once('@').map_or(address, |(name, _)| name);
    (!name.is_empty()).then(|| name.to_owned())
}

fn status_of(row: &RosterRow) -> SeatStatus {
    match row.execution.as_ref().map(|execution| &execution.lifecycle) {
        Some(RosterLifecycle::Idle) => SeatStatus::Ready,
        Some(RosterLifecycle::Running) => SeatStatus::Running,
        Some(RosterLifecycle::Waiting) => SeatStatus::Waiting,
        Some(RosterLifecycle::Blocked) => SeatStatus::Blocked,
        Some(RosterLifecycle::Completed) => SeatStatus::Completed,
        Some(RosterLifecycle::Failed) => SeatStatus::Failed,
        Some(RosterLifecycle::Stopped { .. }) => SeatStatus::Stopped,
        None => SeatStatus::Pending,
    }
}

fn remote_of(row: &RosterRow) -> RemoteSeat {
    let link = match row.link {
        RosterLink::Local | RosterLink::Connected => RemoteLink::Connected,
        RosterLink::Connecting => RemoteLink::Connecting,
        RosterLink::Unreachable => RemoteLink::Unreachable,
    };
    let stop = row.stop.as_ref().map(|stop| match stop {
        RosterStop::Pending => RemoteStop::Pending,
        RosterStop::Refused { detail } => RemoteStop::Refused {
            detail: detail.clone(),
        },
        RosterStop::Unconfirmed { detail } => RemoteStop::Unconfirmed {
            detail: detail.clone(),
        },
    });
    RemoteSeat {
        address: row.address.clone(),
        host: row.host.clone(),
        link,
        last_seen_unix_ms: row.last_seen_unix_ms,
        stop,
    }
}
