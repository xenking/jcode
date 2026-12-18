//! The daemon side of remote spawn: lifecycle, routing and the public entry
//! points the rest of the server calls.

mod enroll;
mod hosted;
mod hosted_runtime;
mod lease;
mod placement;
mod refusal;
mod remote;
mod report;
mod stop_helpers;
mod store;
#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError, Weak},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow};
use jcode_federation_types::{
    DaemonId, Refusal, RefusalKind, Reply, Request, SeatId, SessionKey,
    budget::Envelope,
    spawn::{
        AttemptId, LeaseChallenge, Placement, SpawnCommand, SpawnOperation, SpawnRefusalKind,
        SpawnReply, WorkerReport,
    },
};
use jcode_session_types::WorkerIsolation;

use super::offers::{GrantConstraints, Offers, OwnerPolicy, PlacementRequest};
use super::request::Outbox;
use super::roster::{self, Roster};
use super::wire;
use super::{Link, Links, RemoteAddress};
use crate::protocol::{AwaitedMemberStatus, ServerEvent};
use crate::server::ServerHandles;
use hosted::{Hosted, WorkerRuntime};
use hosted_runtime::RealRuntime;
use remote::{Coordinator, OutboxTransport, SpawnSpec, Transport};
use store::RemoteState;

/// What the coordinator needs to show a hosted worker's request and meter.
pub(in crate::server) struct BudgetSeatMetadata {
    pub address: String,
    pub coordinator: String,
    pub meter: jcode_session_types::budget::BudgetMeter,
}

pub(in crate::server) fn coordinator_budget_metadata(
    home: &Path,
    seat: SeatId,
    peer: DaemonId,
) -> Option<BudgetSeatMetadata> {
    let store = store::Store::new(home);
    let Some(store::SeatBody::Coordinator(coordinator)) = store.current_seat_logged(seat) else {
        return None;
    };
    if coordinator.peer != peer || coordinator.state != RemoteState::Committed {
        return None;
    }
    let limits = coordinator.prepare.budget;
    Some(BudgetSeatMetadata {
        address: coordinator.address.clone(),
        coordinator: coordinator.coordinator.to_string(),
        meter: jcode_session_types::budget::BudgetMeter {
            usage: jcode_session_types::budget::BudgetDelta::default(),
            request_limit: Some(u32::try_from(limits.requests).unwrap_or(u32::MAX)),
            tool_call_limit: Some(limits.tool_calls),
            runtime_secs_limit: coordinator.prepare.runtime_secs,
        },
    })
}

/// The committed hosted seat a session belongs to, read from the spawn store.
pub(in crate::server) fn hosted_budget_seat(home: &Path, session: &str) -> Option<store::HostSeat> {
    let store = store::Store::new(home);
    let seats = match store.all_seats() {
        Ok(seats) => seats,
        Err(error) => {
            crate::logging::warn(&format!("federation budget seat read: {error:#}"));
            return None;
        }
    };
    seats.into_iter().find_map(|body| match body {
        store::SeatBody::Host(seat)
            if matches!(seat.state, store::HostState::Committed)
                && seat
                    .session
                    .as_ref()
                    .is_some_and(|key| key.as_str() == session) =>
        {
            Some(seat)
        }
        _ => None,
    })
}

/// The live hosted seat a session belongs to on this daemon.
pub(in crate::server) fn hosted_seat_for_session(session: &str) -> Option<store::HostSeat> {
    active()?.hosted.host_for_session(session)
}

pub(in crate::server) fn coordinator_envelope_for_seat(
    home: &Path,
    seat: SeatId,
) -> Option<Envelope> {
    let store = store::Store::new(home);
    let Some(store::SeatBody::Coordinator(record)) = store.current_seat_logged(seat) else {
        return None;
    };
    let session: SessionKey = match record.coordinator.to_string().parse() {
        Ok(session) => session,
        Err(_) => return None,
    };
    Some(remote::coordinator_envelope(&session))
}

pub(in crate::server) fn coordinator_seat_stop_reason(
    home: &Path,
    seat: SeatId,
) -> Option<&'static str> {
    let store = store::Store::new(home);
    let Some(store::SeatBody::Coordinator(record)) = store.current_seat_logged(seat) else {
        return None;
    };
    match record.state {
        RemoteState::Committed => None,
        RemoteState::Stopped => Some("the seat is stopped"),
        RemoteState::StopPending => Some("the seat is stopping"),
        RemoteState::StopUnconfirmed => Some("the seat stop is unconfirmed"),
        RemoteState::Failed => Some("the seat failed"),
        RemoteState::Preparing | RemoteState::Prepared => Some("the seat is not running yet"),
    }
}

pub(in crate::server) fn hosted_seat_stopped(home: &Path, session: &str) -> bool {
    let store = store::Store::new(home);
    let seats = match store.all_seats() {
        Ok(seats) => seats,
        Err(_) => return false,
    };
    seats.into_iter().any(|body| match body {
        store::SeatBody::Host(seat) => {
            seat.session
                .as_ref()
                .is_some_and(|key| key.as_str() == session)
                && matches!(
                    seat.state,
                    store::HostState::Stopped | store::HostState::Stopping
                )
        }
        store::SeatBody::Coordinator(_) => false,
    })
}

#[cfg(test)]
pub(in crate::server) fn save_coordinator_seat_for_test(
    home: &Path,
    seat: SeatId,
    peer: DaemonId,
    address: &str,
    coordinator: &str,
    budget: Envelope,
    runtime_secs: Option<u64>,
) {
    let store = store::Store::new(home);
    store.initialize().unwrap();
    let coordinator_key: SessionKey = coordinator.parse().unwrap();
    let attempt = AttemptId::new(seat, 1);
    let placement = jcode_federation_types::offers::ResolvedPlacement {
        offer_revision: jcode_federation_types::offers::OfferRevision(
            "0000000000000000000000000000000000000000000000000000000000000000"
                .parse()
                .unwrap(),
        ),
        manifest_digest: "1111111111111111111111111111111111111111111111111111111111111111"
            .parse()
            .unwrap(),
        route_id: jcode_federation_types::offers::RouteId::from_bytes([0; 16]),
        route: jcode_federation_types::offers::RouteSpec::new("openai-compatible", "fake-model")
            .unwrap(),
        api_method: "openai-compatible".into(),
        effort: None,
        tools: Vec::new(),
        dropped_optional_tools: Vec::new(),
    };
    let record = store::CoordinatorSeat {
        attempt,
        coordinator: coordinator_key.clone(),
        peer,
        host_label: "w".into(),
        address: address.into(),
        workspace: "/work".into(),
        model: "fake-model".into(),
        executor: Some("session_spawn_test".parse().unwrap()),
        state: RemoteState::Committed,
        prepare_op: store::fresh_op(),
        commit_op: store::fresh_op(),
        stop_op: None,
        reported_status: None,
        report: None,
        credit: None,
        credit_sent: true,
        proof: Vec::new(),
        isolation: None,
        lease_length_ms: 10_000,
        last_lease_ms: None,
        stop_requested_ms: None,
        prepare: jcode_federation_types::spawn::PrepareRequest {
            attempt,
            coordinator: coordinator_key,
            placement: Box::new(placement),
            workspace: None,
            budget,
            label: Some("fox".into()),
            runtime_secs,
        },
        prompt: "task".into(),
        label: Some("fox".into()),
        wake_sent: false,
        woke_report_id: None,
    };
    store
        .commit(|tx| {
            store.save_seat(tx, seat, 1, &store::SeatBody::Coordinator(record))?;
            Ok(())
        })
        .unwrap();
}

#[cfg(test)]
pub(in crate::server) fn save_host_seat_for_test(
    home: &Path,
    seat: SeatId,
    session: &str,
    address: &str,
    coordinator: &str,
    coordinator_daemon: DaemonId,
) {
    let store = store::Store::new(home);
    store.initialize().unwrap();
    let attempt = AttemptId::new(seat, 1);
    let record = store::HostSeat {
        attempt,
        coordinator: coordinator.parse().unwrap(),
        coordinator_daemon,
        coordinator_address: "coordinator@test".into(),
        address: address.into(),
        workspace: "/work".into(),
        model: "fake-model".into(),
        label: Some("fox".into()),
        state: store::HostState::Committed,
        session: Some(session.parse().unwrap()),
        lease_length_ms: 10_000,
        commit_op: Some(store::fresh_op()),
        stop_op: None,
        stop_sessions: Vec::new(),
        effort: None,
        initial_prompt: None,
        route_provider: "openai-compatible".into(),
        api_method: "openai-compatible".into(),
        tools: None,
        runtime_secs: None,
        runtime_stopped: false,
    };
    store
        .commit(|tx| {
            store.save_seat(tx, seat, 1, &store::SeatBody::Host(record))?;
            Ok(())
        })
        .unwrap();
}

#[cfg(test)]
pub(in crate::server) fn mark_coordinator_stopped_for_test(home: &Path, seat: SeatId) {
    let store = store::Store::new(home);
    let seats = store.all_seats().unwrap();
    for body in seats {
        let store::SeatBody::Coordinator(mut record) = body else {
            continue;
        };
        if record.attempt.seat != seat {
            continue;
        }
        record.state = RemoteState::Stopped;
        store
            .commit(|tx| {
                store.save_seat(
                    tx,
                    record.attempt.seat,
                    record.attempt.generation,
                    &store::SeatBody::Coordinator(record),
                )?;
                Ok(())
            })
            .unwrap();
        return;
    }
}

#[cfg(test)]
pub(in crate::server) fn mark_host_stopped_for_test(home: &Path, session: &str) {
    let store = store::Store::new(home);
    let seats = store.all_seats().unwrap();
    for body in seats {
        let store::SeatBody::Host(mut seat) = body else {
            continue;
        };
        if seat
            .session
            .as_ref()
            .is_none_or(|key| key.as_str() != session)
        {
            continue;
        }
        seat.state = store::HostState::Stopped;
        store
            .commit(|tx| {
                store.save_seat(
                    tx,
                    seat.attempt.seat,
                    seat.attempt.generation,
                    &store::SeatBody::Host(seat),
                )?;
                Ok(())
            })
            .unwrap();
        return;
    }
}

pub use enroll::{enroll, unenroll};
pub(crate) use placement::{AdmittedRemote, RemoteAdmission};
pub(crate) use remote::SpawnFailure;

pub(in crate::server) const REMOTE_BUDGET_REQUIRED: &str = "A remote spawn needs a budget with requests above zero: pass limits with requests (and optionally tool_calls, runtime_secs).";

static ACTIVE: Mutex<Weak<Spawn>> = Mutex::new(Weak::new());

pub(crate) struct Spawn {
    home: PathBuf,
    started: Instant,
    hosted: Arc<Hosted>,
    coordinator: Arc<Coordinator>,
    transport: Arc<dyn Transport>,
    handles: ServerHandles,
    #[allow(dead_code)]
    roster: Arc<Roster>,
}

impl Spawn {
    pub(super) fn start(
        home: &Path,
        handles: &ServerHandles,
        roster: Arc<Roster>,
        outbox: Outbox,
        offers: Arc<Offers>,
    ) -> Result<Arc<Self>> {
        let store = store::Store::new(home);
        store.initialize()?;
        let transport: Arc<dyn Transport> = Arc::new(OutboxTransport(outbox));
        let runtime: Arc<dyn WorkerRuntime> = Arc::new(RealRuntime::new(
            home.to_owned(),
            handles.clone(),
            Arc::clone(&roster),
            offers,
        ));
        let hosted = Arc::new(Hosted::new(home.to_owned(), runtime));
        let coordinator = Arc::new(Coordinator::new(
            home.to_owned(),
            Arc::clone(&roster),
            Arc::clone(&transport),
        ));
        let spawn = Arc::new(Self {
            home: home.to_owned(),
            started: Instant::now(),
            hosted,
            coordinator,
            transport,
            handles: handles.clone(),
            roster,
        });
        *ACTIVE.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&spawn);
        spawn.hosted.recover_blocking();
        spawn.start_background();
        spawn.start_runtime_watch();
        Ok(spawn)
    }

    fn start_background(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            enum Done {
                Lease(SeatId),
                Report {
                    seat: SeatId,
                    attempt: AttemptId,
                    id: u64,
                    current: (String, Option<String>),
                    accepted: bool,
                },
                Stops,
            }
            let mut sender = report::ReportSender::default();
            let mut tick = tokio::time::interval(Duration::from_millis(500));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut stop_retry = 0u32;
            let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel::<Done>();
            let mut leases = HashSet::new();
            let mut stops = false;
            loop {
                tokio::select! {
                    Some(done) = done_rx.recv() => match done {
                        Done::Lease(seat) => { leases.remove(&seat); }
                        Done::Report { seat, attempt, id, current, accepted } => {
                            let Some(spawn) = weak.upgrade() else { return; };
                            sender.finish(spawn.hosted.store(), seat, attempt, id, &current, accepted);
                        }
                        Done::Stops => { stops = false; }
                    },
                    _ = tick.tick() => {
                        let Some(spawn) = weak.upgrade() else { return; };
                        let elapsed = spawn.started.elapsed();
                        spawn.hosted.retry_announcements();
                        for seat in spawn.hosted.committed_seats() {
                            let attempt = seat.attempt;
                            if !leases.contains(&attempt.seat)
                                && let Some((peer, challenge)) = spawn.hosted.begin_challenge(attempt, elapsed)
                            {
                                leases.insert(attempt.seat);
                                let (task, tx) = (Arc::clone(&spawn), done_tx.clone());
                                tokio::spawn(async move {
                                    let request = Request::SpawnLease(challenge);
                                    if let Ok(Reply::Lease(answer)) =
                                        task.transport.request(peer, request).await
                                    {
                                        task.hosted.accept_lease(&answer, task.started.elapsed());
                                    }
                                    if tx.send(Done::Lease(attempt.seat)).is_err() {
                                        crate::logging::debug("federation spawn lease receiver closed");
                                    }
                                });
                            }
                        }
                        for seat in spawn.hosted.reportable_seats() {
                            let attempt = seat.attempt;
                            if let Some(session) = &seat.session {
                                let current = {
                                    let members = spawn.handles.swarm_state.members.read().await;
                                    members.get(session.as_str()).map(|member| {
                                        (member.status.clone(), member.latest_completion_report.clone())
                                    })
                                };
                                if let Some(current) = current
                                    && sender.ready(attempt.seat, &current)
                                    && let Some(report_id) = sender.begin(spawn.hosted.store(), attempt, &current)
                                {
                                    let command = SpawnCommand {
                                        op: store::fresh_op(),
                                        body: SpawnOperation::Report(WorkerReport {
                                            attempt,
                                            status: current.0.clone(),
                                            report: current.1.clone(),
                                            report_id: Some(report_id),
                                        }),
                                    };
                                    let (task, tx) = (Arc::clone(&spawn), done_tx.clone());
                                    let seat_key = attempt.seat;
                                    let reply_current = current.clone();
                                    tokio::spawn(async move {
                                        let accepted = matches!(
                                            task.transport.request(seat.coordinator_daemon, Request::Spawn(command)).await,
                                            Ok(Reply::Spawn(SpawnReply::Receipt(_)))
                                        );
                                        if tx.send(Done::Report {
                                            seat: seat_key,
                                            attempt,
                                            id: report_id,
                                            current: reply_current,
                                            accepted,
                                        }).is_err() {
                                            crate::logging::debug("federation spawn report receiver closed");
                                        }
                                    });
                                }
                            }
                        }
                        stop_retry += 1;
                        if stop_retry >= 4 && !stops {
                            stop_retry = 0;
                            stops = true;
                            let (task, tx) = (Arc::clone(&spawn), done_tx.clone());
                            tokio::spawn(async move {
                                task.coordinator.retry_stops(now_ms()).await;
                                task.coordinator.settle_stops(now_ms()).await;
                                if tx.send(Done::Stops).is_err() {
                                    crate::logging::debug("federation spawn stop receiver closed");
                                }
                            });
                        }
                    }
                }
            }
        });
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let Some(spawn) = weak.upgrade() else {
                return;
            };
            spawn.coordinator.recover(now_ms()).await;
        });
    }

    /// Stop hosted seats whose runtime grant is used up. The check runs off
    /// the request thread because stopping a seat stops its local tree.
    fn start_runtime_watch(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(500));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let Some(spawn) = weak.upgrade() else {
                    return;
                };
                let hosted = Arc::clone(&spawn.hosted);
                if let Err(error) =
                    tokio::task::spawn_blocking(move || hosted.enforce_runtime()).await
                {
                    crate::logging::warn(&format!(
                        "federation spawn runtime enforcement task failed: {error}"
                    ));
                }
            }
        });
    }
}

fn active() -> Option<Arc<Spawn>> {
    ACTIVE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .upgrade()
}

#[allow(dead_code)]
pub(in crate::server) fn available() -> bool {
    active().is_some()
}

pub(in crate::server) fn set_self_daemon(daemon: DaemonId) {
    if let Some(spawn) = active() {
        spawn.coordinator.set_self_daemon(daemon);
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// The turn and paid-effect gate. Sessions that are not remote seats pass.
pub(in crate::server) fn lease_live(session: &str) -> bool {
    match active() {
        Some(spawn) => spawn.hosted.lease_live(session, spawn.started.elapsed()),
        None => true,
    }
}

/// Whether `session` is a worker hosted for a remote coordinator.
pub(in crate::server) fn is_hosted_seat_session(session: &str) -> bool {
    active()
        .and_then(|spawn| spawn.hosted.host_for_session(session))
        .is_some()
}

/// The typed refusal for a seat hosted for a remote coordinator that asks to
/// spawn. A hosted seat has no spawn authority: its coordinator owns the
/// spawn decision and the child seat.
pub(in crate::server) fn hosted_spawn_refusal(session: &str) -> Option<refusal::Refusal> {
    let spawn = active()?;
    hosted_spawn_refusal_at(&spawn.hosted, session)
}

pub(super) fn hosted_spawn_refusal_at(hosted: &Hosted, session: &str) -> Option<refusal::Refusal> {
    let seat = hosted.host_for_session(session)?;
    Some(refusal::Refusal::new(
        SpawnRefusalKind::Nested,
        format!(
            "This worker is a seat hosted for remote coordinator {}. A hosted seat cannot spawn; ask your coordinator to spawn the worker instead.",
            seat.coordinator
        ),
    ))
}

pub(in crate::server) fn handle(peer: DaemonId, command: SpawnCommand) -> SpawnReply {
    let Some(spawn) = active() else {
        return SpawnReply::Refused(wire::spawn::SpawnRefusal::new(
            SpawnRefusalKind::Unsupported,
            "remote spawn is not available on this daemon",
        ));
    };
    match &command.body {
        SpawnOperation::Prepare(_) | SpawnOperation::Commit(_) => {
            spawn.hosted.handle(peer, command)
        }
        SpawnOperation::Stop(_) => spawn.hosted.handle(peer, command),
        SpawnOperation::Report(report) => {
            let payload = match command.digest() {
                Ok(payload) => payload,
                Err(error) => {
                    return SpawnReply::Refused(wire::spawn::SpawnRefusal::new(
                        SpawnRefusalKind::Unsupported,
                        error.to_string(),
                    ));
                }
            };
            let report = report.clone();
            let op = command.op;
            tokio::runtime::Handle::current()
                .block_on(spawn.coordinator.handle_report(peer, op, payload, &report))
        }
    }
}

pub(in crate::server) fn handle_lease(peer: DaemonId, challenge: LeaseChallenge) -> Reply {
    match active() {
        Some(spawn) => spawn.coordinator.lease_answer(peer, &challenge, now_ms()),
        None => Reply::Refused(Refusal::new(
            wire::RefusalKind::Unsupported,
            "remote spawn is not available on this daemon",
        )),
    }
}

pub(in crate::server) fn receipt(
    peer: DaemonId,
    op: jcode_federation_types::OpId,
) -> Option<Reply> {
    let spawn = active()?;
    let receipt = match store::Store::new(&spawn.home).receipt(peer, op) {
        Ok(receipt) => receipt?,
        Err(error) => {
            crate::logging::warn(&format!("federation spawn receipt: {error:#}"));
            return None;
        }
    };
    Some(Reply::Spawn(SpawnReply::Receipt(receipt)))
}

/// Load this daemon's links, logging an unreadable file instead of failing.
pub(super) fn load_links(home: &Path) -> Links {
    match Links::load(&home.join("federation").join("links")) {
        Ok(links) => links,
        Err(error) => {
            crate::logging::warn(&format!("federation spawn links: {error:#}"));
            Links::default()
        }
    }
}

/// Called by the swarm spawn tool when `placement` is present.
#[allow(clippy::too_many_arguments)]
pub(in crate::server) async fn spawn_remote(
    requester: &str,
    peer_label: &str,
    workspace: Option<String>,
    label: &str,
    prompt: &str,
    request: PlacementRequest,
    grant_constraints: GrantConstraints,
    agents: crate::config::AgentsConfig,
    owner: OwnerPolicy,
    budget: Envelope,
    isolation: Option<WorkerIsolation>,
    admission: Arc<dyn RemoteAdmission>,
) -> Result<String> {
    if let Some(isolation) = isolation
        && isolation != WorkerIsolation::Shared
    {
        anyhow::bail!(
            "Remote spawn supports only isolation \"shared\"; {isolation} needs a local placement."
        );
    }
    let Some(spawn) = active() else {
        anyhow::bail!(
            "Remote spawn needs an iroh-enabled build with [iroh] enabled = true; this daemon has no federation transport."
        );
    };
    if budget.requests == 0 {
        anyhow::bail!(REMOTE_BUDGET_REQUIRED);
    }
    let (peer, host_label) = resolve_peer(&spawn.home, peer_label)?;
    let coordinator: SessionKey = requester.parse().context("invalid requester session")?;
    let spec = SpawnSpec {
        coordinator,
        placement: Placement { peer, workspace },
        host_label,
        label: label.to_owned(),
        prompt: prompt.to_owned(),
        request,
        grant_constraints,
        agents,
        owner,
        budget,
        isolation: isolation.map(|isolation| isolation.to_string()),
        admission,
    };
    match spawn.coordinator.spawn(spec).await {
        Ok(spawned) => Ok(spawned.address),
        Err(failure) => {
            let detail = if failure.choices.is_empty() {
                failure.detail
            } else {
                format!("{} Offers: {}.", failure.detail, failure.choices.join(", "))
            };
            Err(anyhow!("{detail}"))
        }
    }
}

fn peer_labels_from_peers(home: &Path) -> Vec<(DaemonId, String)> {
    let Ok(text) = std::fs::read_to_string(home.join("iroh").join("peers")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((id, rest)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(peer) = id.parse::<DaemonId>() else {
            continue;
        };
        let rest = rest.trim();
        let label = if let Some(tagged) = rest.strip_prefix("role=") {
            let (_, label) = tagged
                .split_once(char::is_whitespace)
                .unwrap_or((tagged, ""));
            label.trim()
        } else {
            rest
        };
        if !label.is_empty() {
            out.push((peer, label.to_string()));
        }
    }
    out
}

fn resolve_peer(home: &Path, text: &str) -> Result<(DaemonId, String)> {
    let text = text.trim();
    let links = load_links(home);
    let peers = peer_labels_from_peers(home);
    if let Ok(peer) = text.parse::<DaemonId>() {
        let label = links
            .peer_label(peer)
            .or_else(|| {
                peers
                    .iter()
                    .find(|(known, _)| *known == peer)
                    .map(|(_, label)| label.clone())
            })
            .unwrap_or_else(|| peer.to_string()[..8].to_string());
        return Ok((peer, label));
    }
    if let Some(peer) = links.peer_for_label(text).or_else(|| {
        peers
            .iter()
            .find(|(_, label)| label == text)
            .map(|(peer, _)| *peer)
    }) {
        return Ok((peer, text.to_owned()));
    }
    let mut labels = links.peer_labels();
    for (_, label) in peers {
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    let known_text = if labels.is_empty() {
        "none".to_string()
    } else {
        labels.join(", ")
    };
    anyhow::bail!("Unknown peer label {text:?}. Known labels: {known_text}.")
}

pub(in crate::server) async fn stop_response(
    id: u64,
    requester: &str,
    target: &str,
) -> Option<ServerEvent> {
    let spawn = active()?;
    let outcome = spawn
        .coordinator
        .stop_subtree(requester, target, now_ms())
        .await?;
    Some(ServerEvent::RuntimeCommandResult {
        id,
        command: "swarm_stop".into(),
        data: serde_json::json!({"stopped": outcome.stopped}),
        message: outcome.message,
    })
}

/// Stop remote seats whose local owner session is in a stopped local tree.
pub(in crate::server) async fn stop_coordinators_for_sessions(sessions: &HashSet<String>) {
    let Some(spawn) = active() else {
        return;
    };
    spawn
        .coordinator
        .stop_owned_by_sessions(sessions, now_ms())
        .await;
}

pub(in crate::server) fn await_remote(
    coordinator: &str,
    requested: &[String],
    target_status: &[String],
) -> Vec<AwaitedMemberStatus> {
    let Some(spawn) = active() else {
        return Vec::new();
    };
    let rows = roster::rows_snapshot(coordinator);
    spawn
        .coordinator
        .remote_members(coordinator, requested, target_status, &rows)
}

/// Live remote seats counted by their local owner session for slot admission.
pub(in crate::server) fn live_remote_seat_counts() -> HashMap<String, usize> {
    let Some(spawn) = active() else {
        return HashMap::new();
    };
    let Ok(seats) = spawn.coordinator.coordinator_seats() else {
        return HashMap::new();
    };
    let mut counts = HashMap::new();
    for seat in seats.values() {
        if !matches!(seat.state, RemoteState::Stopped | RemoteState::Failed) {
            *counts
                .entry(seat.coordinator.as_str().to_owned())
                .or_insert(0) += 1;
        }
    }
    counts
}

pub(in crate::server) fn attempt_for_dm(local: &str, address: &str) -> Option<AttemptId> {
    let spawn = active()?;
    spawn.coordinator.attempt_for_link(local, address)
}

pub(in crate::server) fn check_dm_attempt(
    attempt: AttemptId,
    to: &SessionKey,
) -> std::result::Result<(), Refusal> {
    let Some(spawn) = active() else {
        return Ok(());
    };
    let refusal = if spawn.hosted.owns_seat(attempt.seat) {
        spawn
            .hosted
            .check_message_attempt(attempt, to)
            .err()
            .map(|refusal| refusal.detail)
    } else {
        spawn
            .coordinator
            .check_message_attempt(attempt, to)
            .err()
            .map(|refusal| refusal.detail)
    };
    match refusal {
        Some(detail) => Err(Refusal::new(RefusalKind::NotVisible, detail)),
        None => Ok(()),
    }
}

pub(in crate::server) fn worker_parent_link(from_session: &str) -> Option<(Link, AttemptId)> {
    let spawn = active()?;
    let host = spawn.hosted.host_for_session(from_session)?;
    let address: RemoteAddress = match host.coordinator_address.parse() {
        Ok(address) => address,
        Err(error) => {
            crate::logging::warn(&format!("federation spawn coordinator address: {error}"));
            return None;
        }
    };
    let local: SessionKey = match from_session.parse() {
        Ok(local) => local,
        Err(error) => {
            crate::logging::warn(&format!("federation spawn worker session: {error}"));
            return None;
        }
    };
    Some((
        Link {
            local,
            address,
            daemon: host.coordinator_daemon,
            remote: host.coordinator,
        },
        host.attempt,
    ))
}

pub(in crate::server) fn remote_spawn_info(
    address: &str,
) -> Option<(WorkerIsolation, Option<String>, Option<Vec<String>>)> {
    let spawn = active()?;
    let seat = spawn.coordinator.seat_info(address)?;
    let isolation = match seat.isolation.as_deref() {
        Some("worktree") => WorkerIsolation::Worktree,
        Some("read-only") => WorkerIsolation::ReadOnly,
        _ => WorkerIsolation::Shared,
    };
    let tools = Some(seat.prepare.placement.tools);
    Some((isolation, Some(seat.workspace), tools))
}

/// Replace or append one binding line in `$JCODE_HOME/federation/roster-seats`.
pub(super) fn write_roster_line(home: &Path, seat_key: &str, line: String) {
    let path = home.join("federation").join("roster-seats");
    if let Some(parent) = path.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        crate::logging::warn(&format!("federation spawn roster directory: {error}"));
        return;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join("federation").join("roster-seats.lock"));
    let _guard = match lock {
        Ok(lock) => match lock.lock() {
            Ok(guard) => Some(guard),
            Err(error) => {
                crate::logging::warn(&format!("federation spawn roster lock: {error}"));
                None
            }
        },
        Err(error) => {
            crate::logging::warn(&format!("federation spawn roster lock file: {error}"));
            None
        }
    };
    let existing = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            crate::logging::warn(&format!("federation spawn roster read: {error}"));
            String::new()
        }
    };
    let fields: Vec<&str> = line.split_whitespace().collect();
    let is_observe = fields.first() == Some(&"observe");
    let coordinator = match fields.get(2) {
        Some(value) => *value,
        None => "",
    };
    let address = match fields.get(5) {
        Some(value) => *value,
        None => "",
    };
    let mut kept: Vec<&str> = existing
        .lines()
        .filter(|raw| {
            let raw = raw.trim();
            if raw.is_empty() || raw.starts_with('#') {
                return true;
            }
            let parts: Vec<&str> = raw.split_whitespace().collect();
            if parts.get(1).copied() == Some(seat_key) {
                return false;
            }
            if is_observe
                && parts.first() == Some(&"observe")
                && parts.get(2).copied() == Some(coordinator)
                && parts.get(5).copied() == Some(address)
            {
                return false;
            }
            true
        })
        .collect();
    kept.push(&line);
    let mut text = kept.join("\n");
    text.push('\n');
    if let Err(error) = crate::storage::write_bytes(&path, text.as_bytes()) {
        crate::logging::warn(&format!("federation spawn roster binding: {error:#}"));
    }
}
