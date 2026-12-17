use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError, Weak},
    time::{Duration, Instant},
};

use crate::protocol::swarm_roster::{
    CursorRange, Execution, RosterLifecycle, RosterLink, RosterPath, RosterRow, RosterSnapshot,
    RosterStop,
};
use anyhow::Result;

use super::super::wire::roster::{SeatEvent, SeatLifecycle};
use super::{
    Phase, Roster, StopIntent,
    projection::{Hole, LinkState, PathKind},
    stop::StopJobs,
};
use crate::{
    protocol::ServerEvent,
    server::{ServerHandles, SwarmEventType},
};

static ACTIVE: Mutex<Weak<Roster>> = Mutex::new(Weak::new());

pub(in crate::server) fn rows_for(session: &str) -> Vec<RosterRow> {
    match active().and_then(|roster| roster.rows(Instant::now()).remove(session)) {
        Some(rows) => rows,
        None => Vec::new(),
    }
}

pub(in crate::server) fn stop_from(
    requester: &str,
    target: &str,
) -> Option<Result<super::StopAcceptance>> {
    active()?.stop_from(requester, target)
}

fn active() -> Option<Arc<Roster>> {
    ACTIVE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .upgrade()
}

pub(in crate::server) fn start(roster: &Arc<Roster>, handles: &ServerHandles) {
    let roster = Arc::downgrade(roster);
    *ACTIVE.lock().unwrap_or_else(PoisonError::into_inner) = roster.clone();
    let handles = handles.clone();
    tokio::spawn(async move { maintain(roster, handles).await });
}

async fn maintain(roster: Weak<Roster>, handles: ServerHandles) {
    let mut refresh = tokio::time::interval(Duration::from_secs(1));
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut stops = StopJobs::default();
    let mut previous = BTreeMap::new();
    let mut status_events = handles.swarm_event_tx.subscribe();
    loop {
        tokio::select! {
            _ = refresh.tick() => {
                let Some(roster) = roster.upgrade() else { return; };
                if let Err(error) = roster.refresh_bindings() {
                    crate::logging::warn(&format!("federation roster bindings: {error:#}"));
                }
                sample_hosts(&roster, &handles, false).await;
            }
            event = status_events.recv() => {
                let Some(roster) = roster.upgrade() else { return; };
                match event {
                    Ok(event) => {
                        if let SwarmEventType::StatusChange { new_status, .. } = event.event
                            && let Some(phase) = member_phase(&new_status)
                            && let Some(seat) = roster.host_for_session(&event.session_id)
                        {
                            note_phase(&roster, seat, phase);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        sample_hosts(&roster, &handles, true).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
            _ = tick.tick() => {
                let Some(roster) = roster.upgrade() else { return; };
                stops.tick(&roster, &handles);
                publish(&roster, &handles, &mut previous).await;
            }
        }
    }
}

async fn sample_hosts(roster: &Roster, handles: &ServerHandles, refresh: bool) {
    for binding in roster.hosts(refresh) {
        let session = binding.executor.as_str();
        let phase = handles
            .swarm_state
            .members
            .read()
            .await
            .get(session)
            .map(|member| member.status.clone());
        let phase = match phase {
            Some(phase) => member_phase(&phase),
            None if crate::turn_cancel_registry::has_active_turn(session) => {
                Some(SeatLifecycle::Running)
            }
            None if crate::session::session_exists(session) => Some(SeatLifecycle::Idle),
            _ => None,
        };
        if let Some(phase) = phase {
            note_phase(roster, binding.seat, phase);
        }
    }
}

fn note_phase(roster: &Roster, seat: super::SeatId, phase: SeatLifecycle) {
    if let Err(error) = roster.note_hosted_phase(seat, phase) {
        crate::logging::warn(&format!("federation roster lifecycle: {error:#}"));
    }
}

fn member_phase(status: &str) -> Option<SeatLifecycle> {
    match status {
        "stopped" => None,
        "running" | "streaming" | "thinking" | "working" => Some(SeatLifecycle::Running),
        "waiting" | "awaiting" | "paused" | "queued" | "pending" => Some(SeatLifecycle::Waiting),
        "blocked" => Some(SeatLifecycle::Blocked),
        "done" | "completed" => Some(SeatLifecycle::Completed),
        "failed" | "error" => Some(SeatLifecycle::Failed),
        "ready" | "idle" => Some(SeatLifecycle::Idle),
        _ => None,
    }
}

type Publications = BTreeMap<String, (BTreeSet<String>, Vec<RosterRow>)>;

async fn publish(roster: &Roster, handles: &ServerHandles, previous: &mut Publications) {
    let mut rows = roster.rows(Instant::now());
    if rows.is_empty() && previous.is_empty() {
        return;
    }
    let mut receivers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for client in handles.client_connections.read().await.values() {
        if rows.contains_key(&client.session_id) || previous.contains_key(&client.session_id) {
            receivers
                .entry(client.session_id.clone())
                .or_default()
                .insert(client.client_id.clone());
        }
    }
    previous.retain(|session, _| receivers.contains_key(session));
    for (session, clients) in receivers {
        let next = match rows.remove(&session) {
            Some(rows) => rows,
            None => Vec::new(), // Clear the roster on a removed binding.
        };
        if previous
            .get(&session)
            .is_some_and(|(seen, prior)| *seen == clients && *prior == next)
        {
            continue;
        }
        let event = ServerEvent::FederatedRoster(RosterSnapshot {
            session_id: session.clone(),
            rows: next.clone(),
        });
        if crate::server::fanout_session_event(&handles.swarm_state.members, &session, event).await
            != 0
        {
            if next.is_empty() {
                previous.remove(&session);
            } else {
                previous.insert(session, (clients, next));
            }
        }
    }
}

impl Roster {
    pub(super) fn rows(&self, now: Instant) -> BTreeMap<String, Vec<RosterRow>> {
        let mut rows: BTreeMap<String, Vec<RosterRow>> = BTreeMap::new();
        self.seats.access(|seats| {
            for seat in seats.values() {
                let binding = &seat.binding;
                let seat_id = binding.wire.seat.0.to_string();
                let (session, row) = match &seat.phase {
                    Phase::Execute(hosted) => (
                        &binding.local_viewer,
                        RosterRow {
                            seat_id,
                            address: format!("{}@local", binding.wire.executor),
                            host: "local".to_owned(),
                            execution: hosted.latest().map(execution),
                            link: RosterLink::Local,
                            path: None,
                            last_seen_unix_ms: None,
                            gap: None,
                            history_hole: None,
                            stop: hosted.pending().map(|_| RosterStop::Pending),
                            hosted_here: true,
                            coordinator: Some(binding.address.to_string()),
                        },
                    ),
                    Phase::Observe { projection, stop } => {
                        let view = projection.view(now);
                        let (link, path) = match view.link {
                            LinkState::Connecting => (RosterLink::Connecting, None),
                            LinkState::Connected(PathKind::Unknown) => {
                                (RosterLink::Connected, None)
                            }
                            LinkState::Connected(PathKind::Direct) => {
                                (RosterLink::Connected, Some(RosterPath::Direct))
                            }
                            LinkState::Connected(PathKind::Relayed) => {
                                (RosterLink::Connected, Some(RosterPath::Relayed))
                            }
                            LinkState::Unreachable => (RosterLink::Unreachable, None),
                        };
                        let stop = stop.as_ref().map(|stop| match stop {
                            StopIntent::Pending(_) | StopIntent::Accepted => RosterStop::Pending,
                            StopIntent::Refused(detail) => RosterStop::Refused {
                                detail: detail.clone(),
                            },
                        });
                        (
                            &binding.wire.coordinator,
                            RosterRow {
                                seat_id,
                                address: binding.address.to_string(),
                                host: binding.address.host().to_owned(),
                                execution: view.latest.map(execution),
                                link,
                                path,
                                last_seen_unix_ms: view.last_seen_unix_ms,
                                gap: view.gap.map(range),
                                history_hole: view.hole.map(range),
                                stop,
                                hosted_here: false,
                                coordinator: None,
                            },
                        )
                    }
                };
                rows.entry(session.as_str().to_owned())
                    .or_default()
                    .push(row);
            }
            rows
        })
    }
}

fn range(hole: Hole) -> CursorRange {
    CursorRange {
        first: hole.first.0,
        last: hole.last.0,
    }
}

fn execution(event: SeatEvent) -> Execution {
    let lifecycle = match event.lifecycle {
        SeatLifecycle::Idle => RosterLifecycle::Idle,
        SeatLifecycle::Running => RosterLifecycle::Running,
        SeatLifecycle::Waiting => RosterLifecycle::Waiting,
        SeatLifecycle::Blocked => RosterLifecycle::Blocked,
        SeatLifecycle::Completed => RosterLifecycle::Completed,
        SeatLifecycle::Failed => RosterLifecycle::Failed,
        SeatLifecycle::Stopped { proof } => RosterLifecycle::Stopped {
            proof_op: proof.op.to_string(),
        },
    };
    Execution {
        lifecycle,
        source_cursor: event.cursor.0,
    }
}
