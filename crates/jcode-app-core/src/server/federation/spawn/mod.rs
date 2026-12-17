//! The daemon side of remote spawn: lifecycle, routing and the public entry
//! points the rest of the server calls.

mod child_budget;
mod enroll;
mod hosted;
mod hosted_runtime;
mod lease;
mod model;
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
        AttemptId, ChildSpawn, LeaseChallenge, Placement, SpawnCommand, SpawnOperation,
        SpawnRefusalKind, SpawnReply, WorkerReport,
    },
};
use jcode_session_types::WorkerIsolation;

use super::request::Outbox;
use super::roster::{self, Roster};
use super::wire;
use super::{Link, Links, RemoteAddress};
use crate::protocol::{AwaitedMemberStatus, ServerEvent};
use crate::server::ServerHandles;
use hosted::{Hosted, WorkerRuntime};
use hosted_runtime::RealRuntime;
use remote::{Coordinator, OutboxTransport, SpawnSpec, Transport};

pub use enroll::{enroll, unenroll};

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
    ) -> Result<Arc<Self>> {
        let store = store::Store::new(home);
        store.initialize()?;
        let transport: Arc<dyn Transport> = Arc::new(OutboxTransport(outbox));
        let runtime: Arc<dyn WorkerRuntime> = Arc::new(RealRuntime::new(
            home.to_owned(),
            handles.clone(),
            Arc::clone(&roster),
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
        Ok(spawn)
    }

    fn start_background(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            enum Done {
                Lease(SeatId),
                Report(SeatId, Option<(String, Option<String>)>),
                Stops,
            }
            let mut last_sent: HashMap<SeatId, (String, Option<String>)> = HashMap::new();
            let mut tick = tokio::time::interval(Duration::from_millis(500));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut stop_retry = 0u32;
            let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel::<Done>();
            let mut leases = HashSet::new();
            let mut reports = HashSet::new();
            let mut stops = false;
            loop {
                tokio::select! {
                    Some(done) = done_rx.recv() => match done {
                        Done::Lease(seat) => { leases.remove(&seat); }
                        Done::Report(seat, sent) => {
                            reports.remove(&seat);
                            if let Some(sent) = sent { last_sent.insert(seat, sent); }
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
                            if let Some(session) = &seat.session {
                                let current = {
                                    let members = spawn.handles.swarm_state.members.read().await;
                                    members.get(session.as_str()).map(|member| {
                                        (member.status.clone(), member.latest_completion_report.clone())
                                    })
                                };
                                if let Some(current) = current
                                    && last_sent.get(&attempt.seat) != Some(&current)
                                    && !reports.contains(&attempt.seat)
                                {
                                    reports.insert(attempt.seat);
                                    let command = SpawnCommand {
                                        op: store::fresh_op(),
                                        body: SpawnOperation::Report(WorkerReport {
                                            attempt,
                                            status: current.0.clone(),
                                            report: current.1.clone(),
                                        }),
                                    };
                                    let (task, tx) = (Arc::clone(&spawn), done_tx.clone());
                                    tokio::spawn(async move {
                                        let accepted = matches!(
                                            task.transport.request(seat.coordinator_daemon, Request::Spawn(command)).await,
                                            Ok(Reply::Spawn(SpawnReply::Receipt(_)))
                                        );
                                        if tx.send(Done::Report(attempt.seat, accepted.then_some(current))).is_err() {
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
        SpawnOperation::Stop(request) => {
            let reply = spawn.hosted.handle(peer, command.clone());
            if !matches!(
                &reply,
                SpawnReply::Refused(refusal) if refusal.kind == SpawnRefusalKind::NotVisible
            ) {
                return reply;
            }
            let payload = match command.digest() {
                Ok(payload) => payload,
                Err(error) => {
                    return SpawnReply::Refused(wire::spawn::SpawnRefusal::new(
                        SpawnRefusalKind::Unsupported,
                        error.to_string(),
                    ));
                }
            };
            let request = request.clone();
            let op = command.op;
            tokio::runtime::Handle::current().block_on(
                spawn
                    .coordinator
                    .handle_relayed_stop(peer, op, payload, &request),
            )
        }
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
        SpawnOperation::Child(child) => {
            let payload = match command.digest() {
                Ok(payload) => payload,
                Err(error) => {
                    return SpawnReply::Refused(wire::spawn::SpawnRefusal::new(
                        SpawnRefusalKind::Unsupported,
                        error.to_string(),
                    ));
                }
            };
            let op = command.op;
            let child = child.clone();
            tokio::runtime::Handle::current()
                .block_on(spawn.coordinator.handle_child(peer, op, payload, &child))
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
    model: Option<String>,
    effort: Option<String>,
    budget: Envelope,
    isolation: Option<WorkerIsolation>,
    max_children: Option<u16>,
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
    if budget == Envelope::ZERO {
        anyhow::bail!(
            "A remote spawn needs a budget: pass limits with requests (and optionally tool_calls, runtime_secs)."
        );
    }
    if let Some(host) = spawn.hosted.host_for_session(requester) {
        // A remote worker spawning a child: its coordinator reserves and owns
        // the child seat and the stop subtree.
        let (peer, host_label) = resolve_peer(&spawn.home, peer_label)?;
        let parent_session: SessionKey = requester.parse().context("invalid requester session")?;
        let command = SpawnCommand {
            op: store::fresh_op(),
            body: SpawnOperation::Child(ChildSpawn {
                parent: host.attempt,
                parent_session: parent_session.clone(),
                placement: Placement { peer, workspace },
                label: label.to_owned(),
                prompt: prompt.to_owned(),
                model: model.clone(),
                effort: effort.clone(),
                budget,
                max_children,
            }),
        };
        let reply = spawn
            .transport
            .request(host.coordinator_daemon, Request::Spawn(command))
            .await
            .context("the coordinator did not answer the child spawn")?;
        return match reply {
            Reply::Spawn(SpawnReply::Receipt(receipt)) => match receipt.outcome {
                wire::spawn::SpawnOutcome::Child(child) => {
                    write_spawn_link(
                        &spawn.home,
                        &parent_session,
                        &child.address,
                        peer,
                        &child.session,
                    );
                    if let Err(error) = spawn.coordinator.remember_nested_child(
                        &parent_session,
                        host.coordinator_daemon,
                        &host_label,
                        label,
                        prompt,
                        model,
                        effort,
                        budget,
                        &child,
                    ) {
                        crate::logging::warn(&format!("federation spawn nested proxy: {error:#}"));
                    }
                    Ok(child.address)
                }
                other => Err(anyhow!("unexpected child spawn reply: {other:?}")),
            },
            Reply::Spawn(SpawnReply::Refused(refusal)) => Err(anyhow!("{}", refusal.detail)),
            Reply::Refused(refusal) => Err(anyhow!("{}", refusal.detail)),
            other => Err(anyhow!("unexpected child spawn reply: {other:?}")),
        };
    }
    let (peer, host_label) = resolve_peer(&spawn.home, peer_label)?;
    let coordinator: SessionKey = requester.parse().context("invalid requester session")?;
    let spec = SpawnSpec {
        coordinator,
        parent: None,
        placement: Placement { peer, workspace },
        host_label,
        label: label.to_owned(),
        prompt: prompt.to_owned(),
        model,
        effort,
        budget,
        isolation: isolation.map(|isolation| isolation.to_string()),
    };
    match spawn.coordinator.spawn(spec).await {
        Ok(spawned) => Ok(spawned.address),
        Err(failure) => Err(anyhow!("{}", failure.detail)),
    }
}

/// The label this daemon's peers file uses for `peer`, if any.
pub(super) fn peer_label(home: &Path, peer: DaemonId) -> Option<String> {
    peer_labels_from_peers(home)
        .into_iter()
        .find(|(known, _)| *known == peer)
        .map(|(_, label)| label)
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

pub(in crate::server) fn attempt_for_dm(local: &str, address: &str) -> Option<AttemptId> {
    let spawn = active()?;
    if let Some(attempt) = spawn.coordinator.attempt_for_link(local, address) {
        return Some(attempt);
    }
    let host = spawn.hosted.host_for_session(local)?;
    let link = match address.parse::<RemoteAddress>() {
        Ok(address) => load_links(&spawn.home).outbound(local, &address).cloned(),
        Err(_) => None,
    };
    let same_coordinator = link.is_some_and(|link| link.daemon == host.coordinator_daemon);
    same_coordinator.then_some(host.attempt)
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
    let message_address = host
        .message_address
        .as_deref()
        .unwrap_or(&host.coordinator_address);
    let address: RemoteAddress = match message_address.parse() {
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
            daemon: host.message_daemon.unwrap_or(host.coordinator_daemon),
            remote: host.coordinator,
        },
        host.attempt,
    ))
}

pub(in crate::server) fn remote_spawn_info(
    address: &str,
) -> Option<(WorkerIsolation, Option<String>)> {
    let spawn = active()?;
    let seat = spawn.coordinator.seat_info(address)?;
    let isolation = match seat.isolation.as_deref() {
        Some("worktree") => WorkerIsolation::Worktree,
        Some("read-only") => WorkerIsolation::ReadOnly,
        _ => WorkerIsolation::Shared,
    };
    Some((isolation, Some(seat.workspace)))
}

/// Pair a local parent session with a nested child on another daemon.
pub(super) fn write_spawn_link(
    home: &Path,
    local: &SessionKey,
    address: &str,
    daemon: DaemonId,
    remote: &SessionKey,
) {
    let (Ok(address), Ok(local)) = (
        address.parse::<RemoteAddress>(),
        local.as_str().parse::<SessionKey>(),
    ) else {
        return;
    };
    let link = Link {
        local,
        address,
        daemon,
        remote: remote.clone(),
    };
    let path = home.join("federation").join("links");
    let existing = load_links(home);
    if existing.outbound(link.local.as_str(), &link.address) != Some(&link) {
        if let Err(error) = Links::unlink(&path, &link.local, &link.address) {
            crate::logging::debug(&format!("federation spawn link replace: {error:#}"));
        }
        if let Err(error) = Links::link(&path, link) {
            crate::logging::warn(&format!("federation spawn link write: {error:#}"));
        }
    }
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
    let address = match fields.last() {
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
                && parts.last().copied() == Some(address)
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
