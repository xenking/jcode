//! Remote seats of a swarm rooted on this daemon, read from the federation
//! roster. Each Observe roster row whose coordinator session is a member of
//! the rooted swarm is one remote seat. Execute rows are seats another daemon
//! roots here and never enter this log.

use std::{
    collections::{HashMap, HashSet, VecDeque, hash_map::Entry},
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
    pub(super) seat: SeatId,
    pub(super) kind: RemoteEntryKind,
    pub(super) swarm: SwarmId,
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
    /// Current coordinator session set per swarm. Keys are retained so a
    /// return from an empty set is distinguishable from a first sighting;
    /// bounded by the enrolled mission swarms this daemon serves.
    members: HashMap<SwarmId, HashSet<String>>,
    /// Last announced visible seat map per swarm. This is the only memory of
    /// what each subscriber of that swarm has been told.
    shown: HashMap<SwarmId, HashMap<SeatId, Present>>,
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
        state.present = current;
        let swarms: Vec<SwarmId> = state.members.keys().copied().collect();
        let mut changed = false;
        for swarm in swarms {
            changed |= reconcile(&mut state, swarm, epoch, counter);
        }
        drop(state);
        if changed && self.wake.send(()).is_err() {
            crate::logging::debug("governance remote seat change had no listeners");
        }
    }

    /// Record seats becoming visible or hidden because their coordinator
    /// session joined or left `swarm`'s membership set. Roster rows can remain
    /// after a coordinator disables the swarm feature, so replay must emit a
    /// departure and a later arrival even though the row itself never changed.
    pub(super) fn sync_visibility(
        &self,
        swarm: SwarmId,
        sessions: &HashSet<String>,
        epoch: Epoch,
        counter: &AtomicU64,
    ) {
        let mut state = self.lock();
        let first = match state.members.entry(swarm) {
            Entry::Vacant(entry) => {
                entry.insert(sessions.clone());
                true
            }
            Entry::Occupied(mut entry) => {
                entry.insert(sessions.clone());
                false
            }
        };
        if first {
            let visible = visible(&state, &swarm);
            state.shown.insert(swarm, visible);
            return;
        }
        let changed = reconcile(&mut state, swarm, epoch, counter);
        drop(state);
        if changed && self.wake.send(()).is_err() {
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

    pub(super) fn window(&self, swarm: SwarmId) -> RemoteWindow {
        let state = self.lock();
        RemoteWindow {
            entries: state
                .entries
                .iter()
                .filter(|entry| entry.swarm == swarm)
                .cloned()
                .collect(),
            floor: state.evicted_through,
        }
    }
}

fn visible(state: &State, swarm: &SwarmId) -> HashMap<SeatId, Present> {
    let Some(members) = state.members.get(swarm) else {
        return HashMap::new();
    };
    state
        .present
        .iter()
        .filter(|(_, present)| members.contains(&present.session))
        .map(|(seat, present)| (*seat, present.clone()))
        .collect()
}

fn reconcile(state: &mut State, swarm: SwarmId, epoch: Epoch, counter: &AtomicU64) -> bool {
    let current = visible(state, &swarm);
    let previous = match state.shown.get(&swarm) {
        Some(previous) => previous.clone(),
        None => {
            // Callers seed `shown` when membership first records a swarm;
            // if a key is ever missing, treat it as that first silent sighting.
            state.shown.insert(swarm, current);
            return false;
        }
    };
    let mut changes: Vec<(SeatId, RemoteEntryKind)> = Vec::new();
    for (seat, present) in &current {
        if previous.get(seat) != Some(present) {
            changes.push((
                *seat,
                RemoteEntryKind::Status {
                    status: present.status.clone(),
                    remote: present.remote.clone(),
                },
            ));
        }
    }
    for seat in previous.keys() {
        if !current.contains_key(seat) {
            changes.push((*seat, RemoteEntryKind::Left));
        }
    }
    changes.sort_by_key(|(seat, _)| *seat);
    let changed = !changes.is_empty();
    for (seat, kind) in changes {
        push_entry(
            state,
            RemoteEntry {
                cursor: epoch.cursor(counter.fetch_add(1, Ordering::SeqCst)),
                seat,
                kind,
                swarm,
            },
        );
    }
    state.shown.insert(swarm, current);
    changed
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
