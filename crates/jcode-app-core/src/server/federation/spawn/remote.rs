//! R's side of remote spawn: mint the seat, reserve the budget, drive
//! prepare and commit on W, keep the seat in the roster, answer leases, stop
//! the subtree with proof from each host, and re-drive after a restart.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use anyhow::{Result, anyhow};
use futures::future::BoxFuture;
use jcode_federation_types::{
    DaemonId, OpId, RefusalKind, Reply, Request, SeatId, SessionKey,
    budget::{Credit, Envelope},
    roster::SeatBinding,
    spawn::{
        AttemptId, ChildSpawn, ChildSpawned, CommitRequest, Committed, LeaseAnswer, LeaseChallenge,
        Placement, PrepareRequest, Prepared, SpawnCommand, SpawnOperation, SpawnOutcome,
        SpawnReceipt, SpawnRefusal, SpawnRefusalKind, SpawnReply, StopReport, StopRequest,
        WorkerReport,
    },
};

use super::super::budget;
use super::super::request::Outbox;
use super::super::roster::Roster;
use super::stop_helpers::{descendants, find_target, format_time, sanitize};
use super::store::{CoordinatorSeat, HostProof, RemoteState, SeatBody, Store, fresh_op};
use crate::protocol::swarm_roster::RosterRow;

pub(crate) trait Transport: Send + Sync {
    fn request(&self, peer: DaemonId, request: Request) -> BoxFuture<'_, Result<Reply>>;
}

pub(crate) struct OutboxTransport(pub(super) Outbox);

impl Transport for OutboxTransport {
    fn request(&self, peer: DaemonId, request: Request) -> BoxFuture<'_, Result<Reply>> {
        Box::pin(async move {
            self.0
                .request(
                    peer,
                    request,
                    tokio::time::Instant::now() + Duration::from_secs(15),
                )
                .await
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SpawnSpec {
    pub coordinator: SessionKey,
    pub parent: Option<SeatId>,
    pub placement: Placement,
    pub host_label: String,
    pub label: String,
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub budget: Envelope,
    pub isolation: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct SpawnedRemote {
    pub seat: SeatId,
    pub attempt: AttemptId,
    pub address: String,
    pub session: SessionKey,
    pub workspace: String,
    #[allow(dead_code)]
    pub model: String,
}

#[derive(Debug, Clone)]
pub(crate) struct SpawnFailure {
    pub kind: SpawnRefusalKind,
    pub detail: String,
    pub choices: Vec<String>,
}

impl SpawnFailure {
    fn new(kind: SpawnRefusalKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
            choices: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct StopOutcome {
    pub message: String,
    pub stopped: bool,
}

pub(crate) struct Coordinator {
    home: PathBuf,
    store: Store,
    roster: Arc<Roster>,
    transport: Arc<dyn Transport>,
    self_daemon: Mutex<Option<DaemonId>>,
    lifecycle: tokio::sync::Mutex<()>,
}

impl Coordinator {
    pub(crate) fn new(home: PathBuf, roster: Arc<Roster>, transport: Arc<dyn Transport>) -> Self {
        Self {
            store: Store::new(&home),
            home,
            roster,
            transport,
            self_daemon: Mutex::new(None),
            lifecycle: tokio::sync::Mutex::new(()),
        }
    }

    pub(crate) fn set_self_daemon(&self, daemon: DaemonId) {
        *self
            .self_daemon
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(daemon);
    }

    fn coordinator_address(&self) -> String {
        let id = self
            .self_daemon
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or_else(|| DaemonId::from_bytes([0; 32]));
        format!("coordinator@{}", &id.to_string()[..8])
    }

    pub(crate) async fn spawn(&self, spec: SpawnSpec) -> Result<SpawnedRemote, SpawnFailure> {
        self.spawn_at(spec, None).await
    }

    async fn spawn_at(
        &self,
        spec: SpawnSpec,
        fixed_seat: Option<SeatId>,
    ) -> Result<SpawnedRemote, SpawnFailure> {
        let _lifecycle = self.lifecycle.lock().await;
        if let Some(parent) = spec.parent {
            match self.store.current_seat_logged(parent) {
                Some(SeatBody::Coordinator(seat)) if seat.state == RemoteState::Committed => {}
                _ => {
                    return Err(SpawnFailure::new(
                        SpawnRefusalKind::NotVisible,
                        "the parent seat is not running",
                    ));
                }
            }
        }
        if spec.budget == Envelope::ZERO {
            return Err(SpawnFailure::new(
                SpawnRefusalKind::BudgetRequired,
                "A remote spawn needs a budget: pass limits with requests (and optionally tool_calls, runtime_secs).",
            ));
        }
        let seat = fixed_seat.unwrap_or_else(|| SeatId(fresh_op()));
        let attempt = AttemptId::new(seat, 1);
        let address = format!("{}@{}", sanitize(&spec.label), sanitize(&spec.host_label));
        if let Some(SeatBody::Coordinator(existing)) = self.store.current_seat_logged(seat) {
            match existing.state {
                RemoteState::Committed => {
                    let session = existing.executor.clone().ok_or_else(|| {
                        SpawnFailure::new(
                            SpawnRefusalKind::Unavailable,
                            "committed seat has no session",
                        )
                    })?;
                    return Ok(SpawnedRemote {
                        seat,
                        attempt: existing.attempt,
                        address: existing.address,
                        session,
                        workspace: existing.workspace,
                        model: existing.model,
                    });
                }
                RemoteState::Prepared => {
                    return self.drive_commit(&existing, &existing.address).await;
                }
                _ => {}
            }
        }
        if self.seats_logged().is_some_and(|seats| {
            seats.values().any(|other| {
                other.attempt.seat != seat
                    && other.address == address
                    && !matches!(other.state, RemoteState::Stopped | RemoteState::Failed)
            })
        }) {
            return Err(SpawnFailure::new(
                SpawnRefusalKind::NotVisible,
                format!("address {address} is already in use; choose a different label"),
            ));
        }
        let prepare = PrepareRequest {
            attempt,
            coordinator: spec.coordinator.clone(),
            model: spec.model.clone(),
            effort: spec.effort.clone(),
            workspace: spec.placement.workspace.clone(),
            budget: spec.budget,
            label: Some(spec.label.clone()),
        };
        let credit = if let Some(parent) = spec.parent {
            let parent_credit = match self.store.current_seat_logged(parent) {
                Some(SeatBody::Coordinator(seat)) => seat.credit,
                _ => None,
            };
            match parent_credit {
                Some(parent_credit) => {
                    super::child_budget::reserve(
                        &self.home,
                        self.transport.as_ref(),
                        parent,
                        parent_credit,
                        seat,
                        spec.placement.peer,
                        spec.budget,
                    )
                    .await
                }
                None => Err(anyhow!("the parent seat has no credit to move to a child")),
            }
        } else {
            let parent = coordinator_seat(&spec.coordinator);
            budget::spawn_reserve(
                &self.home,
                parent,
                true,
                seat,
                spec.placement.peer,
                spec.budget,
            )
        }
        .map_err(|error| {
            crate::logging::warn(&format!("federation spawn budget reserve: {error:#}"));
            SpawnFailure::new(
                SpawnRefusalKind::BudgetRequired,
                format!("The budget for this remote spawn was refused: {error:#}"),
            )
        })?;
        let record = CoordinatorSeat {
            attempt,
            coordinator: spec.coordinator.clone(),
            peer: spec.placement.peer,
            host_label: spec.host_label.clone(),
            address: address.clone(),
            workspace: String::new(),
            model: String::new(),
            executor: None,
            parent: spec.parent,
            state: RemoteState::Preparing,
            prepare_op: fresh_op(),
            commit_op: fresh_op(),
            stop_op: None,
            reported_status: None,
            report: None,
            credit: Some(credit.id),
            credit_sent: false,
            proof: Vec::new(),
            isolation: spec.isolation.clone(),
            lease_length_ms: jcode_federation_types::spawn::LEASE_LENGTH_MS,
            last_lease_ms: None,
            stop_requested_ms: None,
            prepare: prepare.clone(),
            prompt: spec.prompt.clone(),
            label: Some(spec.label.clone()),
            wake_sent: false,
        };
        self.save(&record).map_err(|error| {
            SpawnFailure::new(
                SpawnRefusalKind::Unavailable,
                format!("could not store the spawn: {error:#}"),
            )
        })?;
        match self.drive_prepare(&record).await {
            Ok(prepared) => {
                let mut next = record;
                next.workspace = prepared.workspace;
                next.model = prepared.model;
                next.lease_length_ms = prepared.lease_length_ms;
                next.state = RemoteState::Prepared;
                self.save_logged(&next);
                self.drive_commit(&next, &address).await
            }
            Err(failure) => {
                self.fail_and_release(&record).await;
                Err(failure)
            }
        }
    }

    async fn drive_prepare(&self, record: &CoordinatorSeat) -> Result<Prepared, SpawnFailure> {
        let command = SpawnCommand {
            op: record.prepare_op,
            body: SpawnOperation::Prepare(record.prepare.clone()),
        };
        match self.send_command(record.peer, command).await {
            Ok(SpawnOutcome::Prepared(prepared)) => Ok(prepared),
            Ok(other) => Err(SpawnFailure::new(
                SpawnRefusalKind::Unsupported,
                format!("unexpected prepare reply: {other:?}"),
            )),
            Err(failure) => Err(failure),
        }
    }

    async fn drive_commit(
        &self,
        record: &CoordinatorSeat,
        address: &str,
    ) -> Result<SpawnedRemote, SpawnFailure> {
        let message =
            record
                .parent
                .and_then(|parent| match self.store.current_seat_logged(parent) {
                    Some(SeatBody::Coordinator(parent)) => Some((parent.peer, parent.address)),
                    _ => None,
                });
        let command = SpawnCommand {
            op: record.commit_op,
            body: SpawnOperation::Commit(CommitRequest {
                attempt: record.attempt,
                prompt: record.prompt.clone(),
                label: record.label.clone(),
                address: address.to_string(),
                coordinator_address: self.coordinator_address(),
                message_daemon: message.as_ref().map(|(daemon, _)| *daemon),
                message_address: message.map(|(_, address)| address),
                spawn_depth: Some(if record.parent.is_none() { 1 } else { 0 }),
            }),
        };
        match self.send_command(record.peer, command).await {
            Ok(SpawnOutcome::Committed(committed)) => {
                self.finish_commit(record, committed, address).await
            }
            Ok(other) => {
                self.fail_and_release(record).await;
                Err(SpawnFailure::new(
                    SpawnRefusalKind::Unsupported,
                    format!("unexpected commit reply: {other:?}"),
                ))
            }
            Err(failure) => {
                if failure.kind == SpawnRefusalKind::Stopped {
                    let mut next = record.clone();
                    next.state = RemoteState::Stopped;
                    self.save_logged(&next);
                    self.release_credit(record);
                } else {
                    self.fail_and_release(record).await;
                }
                Err(failure)
            }
        }
    }

    async fn finish_commit(
        &self,
        record: &CoordinatorSeat,
        committed: Committed,
        address: &str,
    ) -> Result<SpawnedRemote, SpawnFailure> {
        let mut next = record.clone();
        next.state = RemoteState::Committed;
        next.executor = Some(committed.session.clone());
        next.workspace = committed.workspace.clone();
        next.model = committed.model.clone();
        next.lease_length_ms = committed.lease_length_ms;
        self.save(&next).map_err(|error| {
            SpawnFailure::new(
                SpawnRefusalKind::Unavailable,
                format!("could not store the commit: {error:#}"),
            )
        })?;
        // R's link for both directions: outbound coordinator -> worker and
        // inbound worker -> coordinator use the same line.
        if record.parent.is_none()
            && let Ok(local) = record.coordinator.as_str().parse::<SessionKey>()
            && let Ok(remote) = address.parse::<super::super::RemoteAddress>()
        {
            let link = super::super::Link {
                local,
                address: remote,
                daemon: record.peer,
                remote: committed.session.clone(),
            };
            let path = self.home.join("federation").join("links");
            let existing = super::load_links(&self.home);
            if existing.outbound(link.local.as_str(), &link.address) != Some(&link) {
                if let Err(error) = super::super::Links::unlink(&path, &link.local, &link.address) {
                    crate::logging::debug(&format!("federation spawn link replace: {error:#}"));
                }
                if let Err(error) = super::super::Links::link(&path, link) {
                    crate::logging::warn(&format!("federation spawn link write: {error:#}"));
                }
            }
        }
        write_observe_binding(
            &self.home,
            &SeatBinding {
                seat: record.attempt.seat,
                coordinator: record.coordinator.clone(),
                executor: committed.session.clone(),
            },
            record.peer,
            address,
        );
        if !next.credit_sent
            && let Some(credit_id) = next.credit
        {
            let credit = Credit {
                id: credit_id,
                seat: record.attempt.seat,
                amount: record.prepare.budget,
            };
            if let Err(error) = budget::spawn_send_credit(&self.home, credit, record.peer) {
                crate::logging::warn(&format!("federation spawn credit enqueue: {error:#}"));
            } else {
                next.credit_sent = true;
                self.save_logged(&next);
            }
        }
        Ok(SpawnedRemote {
            seat: record.attempt.seat,
            attempt: record.attempt,
            address: address.to_string(),
            session: committed.session,
            workspace: committed.workspace,
            model: committed.model,
        })
    }

    async fn fail_and_release(&self, record: &CoordinatorSeat) {
        let mut next = record.clone();
        next.state = RemoteState::Failed;
        self.save_logged(&next);
        self.release_credit(record);
    }

    fn release_credit(&self, record: &CoordinatorSeat) {
        if !record.credit_sent
            && let Some(credit) = record.credit
            && let Err(error) = budget::spawn_release_credit(&self.home, credit)
        {
            crate::logging::warn(&format!("federation spawn credit release: {error:#}"));
        }
    }

    fn save_logged(&self, record: &CoordinatorSeat) {
        if let Err(error) = self.save(record) {
            crate::logging::warn(&format!("federation spawn seat write: {error:#}"));
        }
    }

    fn commit_logged(&self, change: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<()>) {
        if let Err(error) = self.store.commit(change) {
            crate::logging::warn(&format!("federation spawn store write: {error:#}"));
        }
    }

    fn seats_logged(&self) -> Option<BTreeMap<SeatId, CoordinatorSeat>> {
        match self.coordinator_seats() {
            Ok(seats) => Some(seats),
            Err(error) => {
                crate::logging::warn(&format!("federation spawn seats: {error:#}"));
                None
            }
        }
    }

    fn load_coordinator_logged(&self, attempt: AttemptId) -> Option<CoordinatorSeat> {
        match self
            .store
            .load_seat_logged(attempt.seat, attempt.generation)
        {
            Some(SeatBody::Coordinator(seat)) => Some(seat),
            _ => None,
        }
    }

    fn save(&self, record: &CoordinatorSeat) -> Result<()> {
        self.store.commit(|tx| {
            self.store.save_seat(
                tx,
                record.attempt.seat,
                record.attempt.generation,
                &SeatBody::Coordinator(record.clone()),
            )?;
            Ok(())
        })
    }

    async fn send_command(
        &self,
        peer: DaemonId,
        command: SpawnCommand,
    ) -> Result<SpawnOutcome, SpawnFailure> {
        let op = command.op;
        let payload = command
            .digest()
            .map_err(|error| SpawnFailure::new(SpawnRefusalKind::Unsupported, error.to_string()))?;
        let request = Request::Spawn(command);
        let mut last = SpawnFailure::new(
            SpawnRefusalKind::Unavailable,
            format!("{peer} did not answer"),
        );
        for attempt in 0..3 {
            match self.transport.request(peer, request.clone()).await {
                Ok(Reply::Spawn(jcode_federation_types::spawn::SpawnReply::Receipt(receipt)))
                    if receipt.op == op && receipt.payload == payload =>
                {
                    return Ok(receipt.outcome);
                }
                Ok(Reply::Spawn(jcode_federation_types::spawn::SpawnReply::Refused(refusal))) => {
                    return Err(SpawnFailure {
                        kind: refusal.kind,
                        detail: refusal.detail,
                        choices: refusal.choices,
                    });
                }
                Ok(Reply::Refused(refusal)) => {
                    let kind = match refusal.kind {
                        RefusalKind::NotVisible => SpawnRefusalKind::NotVisible,
                        RefusalKind::OpConflict => SpawnRefusalKind::OpConflict,
                        RefusalKind::Unavailable => SpawnRefusalKind::Unavailable,
                        _ => SpawnRefusalKind::Unsupported,
                    };
                    return Err(SpawnFailure::new(kind, refusal.detail));
                }
                Ok(other) => {
                    last = SpawnFailure::new(
                        SpawnRefusalKind::Unavailable,
                        format!("{peer} sent an unexpected reply: {other:?}"),
                    );
                }
                Err(error) => {
                    last = SpawnFailure::new(
                        SpawnRefusalKind::Unavailable,
                        format!("{peer} did not answer: {error:#}"),
                    );
                }
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
        Err(last)
    }

    /// Answer a lease challenge only while the attempt is committed and the
    /// requester is its coordinator daemon. StopPending refuses every answer.
    pub(crate) fn lease_answer(
        &self,
        peer: DaemonId,
        challenge: &LeaseChallenge,
        now_ms: u64,
    ) -> Reply {
        match self.store.update_lease(challenge.attempt, peer, now_ms) {
            Ok(Some(seat)) => Reply::Lease(LeaseAnswer {
                attempt: challenge.attempt,
                nonce: challenge.nonce,
                length_ms: seat.lease_length_ms,
            }),
            _ => Reply::Refused(jcode_federation_types::Refusal::new(
                RefusalKind::NotVisible,
                "this attempt is not running or has been stopped",
            )),
        }
    }

    pub(crate) async fn handle_report(
        &self,
        peer: DaemonId,
        op: OpId,
        payload: jcode_federation_types::Digest,
        report: &WorkerReport,
    ) -> SpawnReply {
        if let Some(reply) = super::report::existing_reply(&self.store, peer, op, payload) {
            return reply;
        }
        let previous = match super::report::load_seat(&self.store, peer, report) {
            Ok(seat) => seat,
            Err(reply) => return reply,
        };
        if let Err(reply) = super::report::store_update(&self.store, peer, report) {
            return reply;
        }
        // A nested child's owner lives on the daemon that hosts its parent
        // worker. Relay there before acknowledging the executor; replaying
        // the same report operation is deduplicated by the receiver.
        if let Some(parent_id) = previous.parent {
            let Some(SeatBody::Coordinator(parent)) = self.store.current_seat_logged(parent_id)
            else {
                return SpawnReply::Refused(SpawnRefusal::new(
                    SpawnRefusalKind::NotVisible,
                    "the parent seat is not here",
                ));
            };
            let command = SpawnCommand {
                op,
                body: SpawnOperation::Report(report.clone()),
            };
            let relayed = self
                .transport
                .request(parent.peer, Request::Spawn(command))
                .await;
            let delivered = matches!(
                relayed,
                Ok(Reply::Spawn(SpawnReply::Receipt(ref receipt)))
                    if receipt.op == op && receipt.payload == payload
            );
            if !delivered {
                return SpawnReply::Refused(SpawnRefusal::new(
                    SpawnRefusalKind::Unavailable,
                    "the owner daemon did not accept the worker report; retry later",
                ));
            }
        }
        let receipt = match super::report::save_receipt(&self.store, peer, op, payload) {
            Ok(receipt) => receipt,
            Err(reply) => return reply,
        };
        let updated = self
            .load_coordinator_logged(report.attempt)
            .unwrap_or(previous.clone());
        if previous.parent.is_none() && super::report::should_wake(&previous, report) {
            let mut marked = updated;
            super::report::publish_wake(&marked, &report.status, report.report.as_deref());
            marked.wake_sent = true;
            self.save_logged(&marked);
        }
        SpawnReply::Receipt(receipt)
    }

    /// Remember a nested child spawned by a hosted parent on this daemon so
    /// its host can replay, await, stop and wake the parent for it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn remember_nested_child(
        &self,
        parent_session: &SessionKey,
        owner: DaemonId,
        host_label: &str,
        label: &str,
        prompt: &str,
        model: Option<String>,
        effort: Option<String>,
        budget: Envelope,
        child: &ChildSpawned,
    ) -> Result<()> {
        if self
            .store
            .load_seat_logged(child.attempt.seat, child.attempt.generation)
            .is_some()
        {
            return Ok(());
        }
        let seat = CoordinatorSeat {
            attempt: child.attempt,
            coordinator: parent_session.clone(),
            peer: owner,
            host_label: host_label.to_owned(),
            address: child.address.clone(),
            workspace: child.workspace.clone(),
            model: String::new(),
            executor: Some(child.session.clone()),
            parent: None,
            state: RemoteState::Committed,
            prepare_op: fresh_op(),
            commit_op: fresh_op(),
            stop_op: None,
            reported_status: None,
            report: None,
            credit: None,
            credit_sent: true,
            proof: Vec::new(),
            isolation: None,
            lease_length_ms: jcode_federation_types::spawn::LEASE_LENGTH_MS,
            last_lease_ms: None,
            stop_requested_ms: None,
            prepare: PrepareRequest {
                attempt: child.attempt,
                coordinator: parent_session.clone(),
                model,
                effort,
                workspace: Some(child.workspace.clone()),
                budget,
                label: Some(label.to_owned()),
            },
            prompt: prompt.to_owned(),
            label: Some(label.to_owned()),
            wake_sent: false,
        };
        self.save(&seat)
    }

    /// Relay a stop for a nested child from the daemon hosting its parent.
    /// Only that parent host may use this path.
    pub(crate) async fn handle_relayed_stop(
        &self,
        peer: DaemonId,
        op: OpId,
        payload: jcode_federation_types::Digest,
        request: &StopRequest,
    ) -> SpawnReply {
        if let Ok(Some(existing)) = self.store.receipt(peer, op) {
            return if existing.payload == payload {
                SpawnReply::Receipt(existing)
            } else {
                SpawnReply::Refused(SpawnRefusal::new(
                    SpawnRefusalKind::OpConflict,
                    "this operation ID was used with a different payload",
                ))
            };
        }
        let Some(seat) = self.load_coordinator_logged(request.attempt) else {
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::NotVisible,
                "no such coordinator seat here",
            ));
        };
        let Some(parent_id) = seat.parent else {
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::NotVisible,
                "this peer does not own a nested seat here",
            ));
        };
        let Some(SeatBody::Coordinator(parent)) = self.store.current_seat_logged(parent_id) else {
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::NotVisible,
                "the parent seat is not here",
            ));
        };
        if parent.peer != peer {
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::NotVisible,
                "this peer does not host the parent seat",
            ));
        }
        let Ok(_lifecycle) = self.lifecycle.try_lock() else {
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::Unavailable,
                "a stop is already in progress for this seat",
            ));
        };
        let Some(outcome) = self
            .stop_subtree_locked(seat.coordinator.as_str(), &seat.address, super::now_ms())
            .await
        else {
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::NotVisible,
                "this peer is not allowed to stop that child",
            ));
        };
        drop(_lifecycle);
        if !outcome.stopped {
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::Unavailable,
                "the stop is pending on the worker host",
            ));
        }
        let current = self
            .load_coordinator_logged(request.attempt)
            .unwrap_or(seat.clone());
        let sessions = current
            .proof
            .iter()
            .flat_map(|proof| proof.sessions.clone())
            .collect();
        let report = StopReport {
            attempt: current.attempt,
            seat: current.attempt.seat,
            sessions,
            best_effort: true,
        };
        let receipt = SpawnReceipt {
            op,
            payload,
            outcome: SpawnOutcome::Stopped(report),
        };
        if let Err(error) = self
            .store
            .commit(|tx| self.store.save_receipt(tx, peer, &receipt))
        {
            crate::logging::warn(&format!("federation spawn relay stop receipt: {error:#}"));
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::Unavailable,
                "could not store the stop receipt",
            ));
        }
        SpawnReply::Receipt(receipt)
    }

    /// A remote seat asked its coordinator to start a child seat on a third
    /// daemon. The coordinator owns the child and its stop subtree.
    pub(crate) async fn handle_child(
        &self,
        peer: DaemonId,
        op: OpId,
        payload: jcode_federation_types::Digest,
        child: &ChildSpawn,
    ) -> jcode_federation_types::spawn::SpawnReply {
        use jcode_federation_types::spawn::{SpawnReceipt, SpawnRefusal};
        if let Ok(Some(existing)) = self.store.receipt(peer, op) {
            return if existing.payload == payload {
                jcode_federation_types::spawn::SpawnReply::Receipt(existing)
            } else {
                jcode_federation_types::spawn::SpawnReply::Refused(SpawnRefusal::new(
                    SpawnRefusalKind::OpConflict,
                    "this operation ID was used with a different payload",
                ))
            };
        }
        let parent = match self
            .store
            .load_seat_logged(child.parent.seat, child.parent.generation)
        {
            Some(SeatBody::Coordinator(seat))
                if seat.peer == peer && seat.state == RemoteState::Committed =>
            {
                seat
            }
            _ => {
                return jcode_federation_types::spawn::SpawnReply::Refused(SpawnRefusal::new(
                    SpawnRefusalKind::NotVisible,
                    "the parent seat is not running on this peer",
                ));
            }
        };
        if let Some(limit) = child.max_children {
            let active = self
                .store
                .all_seats()
                .map(|seats| {
                    seats
                        .into_iter()
                        .filter(|body| {
                            matches!(body, SeatBody::Coordinator(seat)
                                if seat.parent == Some(parent.attempt.seat)
                                    && !matches!(seat.state, RemoteState::Stopped | RemoteState::Failed))
                        })
                        .count()
                })
                .unwrap_or(usize::MAX);
            if active >= usize::from(limit) {
                return jcode_federation_types::spawn::SpawnReply::Refused(SpawnRefusal::new(
                    SpawnRefusalKind::NotVisible,
                    "the parent's spawn authority allows no more children",
                ));
            }
        }
        let host_label = self.host_label(child.placement.peer);
        let child_seat = match self.store.child_seat(peer, op) {
            Ok(Some(seat)) => seat,
            _ => {
                let seat = SeatId(fresh_op());
                if let Err(error) = self.store.save_child_seat(peer, op, seat) {
                    crate::logging::warn(&format!("federation spawn child op: {error:#}"));
                }
                seat
            }
        };
        let spec = SpawnSpec {
            coordinator: child.parent_session.clone(),
            parent: Some(parent.attempt.seat),
            placement: child.placement.clone(),
            host_label,
            label: child.label.clone(),
            prompt: child.prompt.clone(),
            model: child.model.clone(),
            effort: child.effort.clone(),
            budget: child.budget,
            isolation: None,
        };
        let outcome = match self.spawn_at(spec, Some(child_seat)).await {
            Ok(spawned) => SpawnOutcome::Child(ChildSpawned {
                seat: spawned.seat,
                attempt: spawned.attempt,
                address: spawned.address,
                session: spawned.session,
                workspace: spawned.workspace,
            }),
            Err(failure) => {
                return jcode_federation_types::spawn::SpawnReply::Refused(SpawnRefusal {
                    kind: failure.kind,
                    detail: failure.detail,
                    choices: failure.choices,
                });
            }
        };
        let receipt = SpawnReceipt {
            op,
            payload,
            outcome,
        };
        self.commit_logged(|tx| {
            self.store.save_receipt(tx, peer, &receipt)?;
            Ok(())
        });
        jcode_federation_types::spawn::SpawnReply::Receipt(receipt)
    }

    fn host_label(&self, peer: DaemonId) -> String {
        let links = super::load_links(&self.home);
        if let Some(label) = links.peer_label(peer) {
            return label;
        }
        if let Some(label) = super::peer_label(&self.home, peer) {
            return label;
        }
        peer.to_string()[..8].to_string()
    }

    /// Stop the target seat and every descendant seat in one transaction,
    /// then ask every host for proof. Returns None when the target is not a
    /// remote spawn seat (the roster handles ordinary seats).
    pub(crate) async fn stop_subtree(
        &self,
        requester: &str,
        target: &str,
        now_ms: u64,
    ) -> Option<StopOutcome> {
        let _lifecycle = self.lifecycle.lock().await;
        self.stop_subtree_locked(requester, target, now_ms).await
    }

    async fn stop_subtree_locked(
        &self,
        requester: &str,
        target: &str,
        now_ms: u64,
    ) -> Option<StopOutcome> {
        let seats = self.seats_logged()?;
        let target_seat = find_target(&seats, target)?;
        let mut root = target_seat;
        while let Some(parent) = seats.get(&root).and_then(|seat| seat.parent) {
            if !seats.contains_key(&parent) {
                break;
            }
            root = parent;
        }
        let root_owns = seats.get(&root)?.coordinator.as_str() == requester;
        let target_owns = seats.get(&target_seat)?.coordinator.as_str() == requester;
        if !root_owns && !target_owns {
            return None;
        }
        let subtree = descendants(&seats, target_seat);
        let mut next_seats: BTreeMap<SeatId, CoordinatorSeat> = BTreeMap::new();
        let mut pending = Vec::new();
        for seat_id in &subtree {
            let Some(seat) = seats.get(seat_id) else {
                continue;
            };
            let mut next = seat.clone();
            if !matches!(
                next.state,
                RemoteState::Stopped | RemoteState::StopUnconfirmed
            ) {
                next.state = RemoteState::StopPending;
                next.stop_op.get_or_insert_with(fresh_op);
                next.stop_requested_ms.get_or_insert(now_ms);
            }
            if matches!(
                next.state,
                RemoteState::StopPending | RemoteState::StopUnconfirmed
            ) {
                pending.push(next.clone());
            }
            next_seats.insert(*seat_id, next);
        }
        self.commit_logged(|tx| {
            for next in next_seats.values() {
                self.store.save_seat(
                    tx,
                    next.attempt.seat,
                    next.attempt.generation,
                    &SeatBody::Coordinator(next.clone()),
                )?;
            }
            Ok(())
        });
        for seat in &pending {
            if seat.coordinator.as_str() == requester
                && let Err(error) = self
                    .roster
                    .note_spawn_stop(seat.attempt.seat, seat.stop_op.unwrap_or_else(fresh_op))
            {
                crate::logging::warn(&format!("federation spawn roster stop note: {error:#}"));
            }
        }
        // Ask every host that still has a seat without proof.
        let sends = pending.into_iter().map(|seat| {
            let transport = Arc::clone(&self.transport);
            async move {
                let op = seat.stop_op.unwrap_or_else(fresh_op);
                let command = SpawnCommand {
                    op,
                    body: SpawnOperation::Stop(StopRequest {
                        attempt: seat.attempt,
                        subtree: true,
                    }),
                };
                let reply = transport.request(seat.peer, Request::Spawn(command)).await;
                (seat, reply)
            }
        });
        let replies = futures::future::join_all(sends).await;
        for (seat, reply) in replies {
            let Ok(Reply::Spawn(jcode_federation_types::spawn::SpawnReply::Receipt(receipt))) =
                reply
            else {
                continue;
            };
            if let SpawnOutcome::Stopped(report) = receipt.outcome {
                self.record_proof(&seat, &report);
            }
        }
        self.settle_stops_in(&subtree, now_ms)
    }

    fn record_proof(&self, seat: &CoordinatorSeat, report: &StopReport) {
        let Ok(Some(mut current)) = self
            .store
            .load_seat(seat.attempt.seat, seat.attempt.generation)
            .map(|seat| match seat {
                Some(SeatBody::Coordinator(seat)) => Some(seat),
                _ => None,
            })
        else {
            return;
        };
        current.proof.retain(|proof| proof.host != seat.host_label);
        current.proof.push(HostProof {
            host: seat.host_label.clone(),
            sessions: report.sessions.clone(),
            best_effort: report.best_effort,
        });
        current.state = RemoteState::Stopped;
        self.save_logged(&current);
        if current.coordinator.as_str() == seat.coordinator.as_str()
            && let Err(error) = self.roster.clear_spawn_stop(current.attempt.seat)
        {
            crate::logging::warn(&format!("federation spawn roster stop clear: {error:#}"));
        }
    }

    /// Check every StopPending seat in `scope`: all proof moves it to Stopped,
    /// otherwise once `last lease answer + L` has passed it becomes
    /// StopUnconfirmed. A late proof later moves it to Stopped (best effort).
    pub(crate) async fn settle_stops(&self, now_ms: u64) -> Option<StopOutcome> {
        let seats = self.seats_logged()?;
        let scope: Vec<SeatId> = seats.keys().copied().collect();
        self.settle_stops_in(&scope, now_ms)
    }

    pub(crate) fn settle_stops_in(&self, scope: &[SeatId], now_ms: u64) -> Option<StopOutcome> {
        let seats = self.seats_logged()?;
        for id in scope {
            let Some(seat) = seats.get(id) else {
                continue;
            };
            if seat.state != RemoteState::StopPending {
                continue;
            }
            let deadline = seat
                .last_lease_ms
                .or(seat.stop_requested_ms)
                .unwrap_or(now_ms)
                + seat.lease_length_ms;
            if now_ms >= deadline && seat.proof.is_empty() {
                let mut next = seat.clone();
                next.state = RemoteState::StopUnconfirmed;
                self.save_logged(&next);
                let detail = format!(
                    "Stop unconfirmed on {} (no new turn since {} UTC)",
                    next.host_label,
                    format_time(
                        next.last_lease_ms
                            .or(next.stop_requested_ms)
                            .unwrap_or(now_ms)
                    )
                );
                if let Err(error) = self
                    .roster
                    .note_spawn_unconfirmed(next.attempt.seat, detail)
                {
                    crate::logging::warn(&format!(
                        "federation spawn roster unconfirmed: {error:#}"
                    ));
                }
            }
        }
        let current = self.seats_logged()?;
        let in_scope: Vec<&CoordinatorSeat> =
            scope.iter().filter_map(|id| current.get(id)).collect();
        if in_scope.is_empty() {
            return None;
        }
        let stopped: Vec<&CoordinatorSeat> = in_scope
            .iter()
            .copied()
            .filter(|seat| seat.state == RemoteState::Stopped)
            .collect();
        let unconfirmed: Vec<&CoordinatorSeat> = in_scope
            .iter()
            .copied()
            .filter(|seat| seat.state == RemoteState::StopUnconfirmed)
            .collect();
        let pending: Vec<&CoordinatorSeat> = in_scope
            .iter()
            .copied()
            .filter(|seat| seat.state == RemoteState::StopPending)
            .collect();
        let message = if !pending.is_empty() {
            let hosts: BTreeSet<&str> = pending
                .iter()
                .map(|seat| seat.host_label.as_str())
                .collect();
            let addresses: Vec<&str> = pending.iter().map(|seat| seat.address.as_str()).collect();
            format!(
                "Stop pending on {}: {}",
                hosts.into_iter().collect::<Vec<_>>().join(", "),
                addresses.join(", ")
            )
        } else if !unconfirmed.is_empty() {
            let parts: Vec<String> = unconfirmed
                .iter()
                .map(|seat| {
                    format!(
                        "{} (no new turn since {} UTC)",
                        seat.address,
                        format_time(
                            seat.last_lease_ms
                                .or(seat.stop_requested_ms)
                                .unwrap_or(now_ms)
                        )
                    )
                })
                .collect();
            let hosts: BTreeSet<&str> = unconfirmed
                .iter()
                .map(|seat| seat.host_label.as_str())
                .collect();
            format!(
                "Stop unconfirmed on {}: {}",
                hosts.into_iter().collect::<Vec<_>>().join(", "),
                parts.join("; ")
            )
        } else {
            let mut parts = Vec::new();
            let mut hosts_seen = BTreeSet::new();
            for seat in &stopped {
                hosts_seen.insert(seat.host_label.clone());
            }
            for host in hosts_seen {
                let group: Vec<&CoordinatorSeat> = stopped
                    .iter()
                    .copied()
                    .filter(|seat| seat.host_label == host)
                    .collect();
                let names: Vec<String> = group
                    .iter()
                    .map(|seat| {
                        let sessions: Vec<String> = seat
                            .proof
                            .iter()
                            .flat_map(|proof| proof.sessions.iter().map(|s| s.to_string()))
                            .collect();
                        if sessions.is_empty() {
                            seat.address.clone()
                        } else {
                            format!("{} (sessions: {})", seat.address, sessions.join(", "))
                        }
                    })
                    .collect();
                parts.push(format!("{host}: {}", names.join(", ")));
            }
            format!("Stopped (best effort): {}", parts.join("; "))
        };
        let all_stopped = pending.is_empty() && unconfirmed.is_empty() && !stopped.is_empty();
        Some(StopOutcome {
            message,
            stopped: all_stopped,
        })
    }

    pub(crate) fn coordinator_seats(&self) -> Result<BTreeMap<SeatId, CoordinatorSeat>> {
        let mut map = BTreeMap::new();
        for body in self.store.all_seats()? {
            if let SeatBody::Coordinator(seat) = body {
                map.insert(seat.attempt.seat, seat);
            }
        }
        Ok(map)
    }

    pub(crate) fn remote_members(
        &self,
        coordinator: &str,
        requested: &[String],
        target_status: &[String],
        rows: &[RosterRow],
    ) -> Vec<crate::protocol::AwaitedMemberStatus> {
        let Ok(seats) = self.coordinator_seats() else {
            return Vec::new();
        };
        super::stop_helpers::remote_members(&seats, coordinator, requested, target_status, rows)
    }

    pub(crate) fn attempt_for_link(&self, local: &str, address: &str) -> Option<AttemptId> {
        self.seats_logged()?
            .values()
            .find(|seat| {
                seat.state == RemoteState::Committed
                    && seat.coordinator.as_str() == local
                    && seat.address == address
            })
            .map(|seat| seat.attempt)
    }

    pub(crate) fn check_message_attempt(
        &self,
        attempt: AttemptId,
        to: &SessionKey,
    ) -> std::result::Result<(), super::refusal::Refusal> {
        let Some(seat) = self.load_coordinator_logged(attempt) else {
            return Err(super::refusal::Refusal::new(
                SpawnRefusalKind::NotVisible,
                "no such remote seat here",
            ));
        };
        if seat.state != RemoteState::Committed {
            return Err(super::refusal::Refusal::new(
                SpawnRefusalKind::Stopped,
                "the seat is not running",
            ));
        }
        if seat.coordinator != *to {
            return Err(super::refusal::Refusal::new(
                SpawnRefusalKind::StaleAttempt,
                "the recipient does not belong to this attempt",
            ));
        }
        Ok(())
    }

    pub(crate) fn seat_info(&self, address: &str) -> Option<CoordinatorSeat> {
        self.seats_logged()?
            .into_values()
            .find(|seat| seat.address == address)
    }

    /// Stop every remote seat whose local owner session is in `sessions`.
    /// Used after a local subtree stop, including hosted-parent proxies.
    pub(crate) async fn stop_owned_by_sessions(
        &self,
        sessions: &std::collections::HashSet<String>,
        now_ms: u64,
    ) {
        let Ok(seats) = self.coordinator_seats() else {
            return;
        };
        for seat in seats.values() {
            if !sessions.contains(seat.coordinator.as_str()) {
                continue;
            }
            if matches!(seat.state, RemoteState::Stopped | RemoteState::Failed) {
                continue;
            }
            if let Some(outcome) = self
                .stop_subtree(seat.coordinator.as_str(), &seat.address, now_ms)
                .await
                && !outcome.stopped
            {
                crate::logging::debug(&format!(
                    "federation spawn stop for stopped owner {}: {}",
                    seat.coordinator, outcome.message
                ));
            }
        }
    }

    /// R restart: re-drive Preparing, Prepared and StopPending with the same
    /// operation IDs. A Preparing seat that still fails releases its credit.
    pub(crate) async fn recover(&self, now_ms: u64) {
        let Ok(seats) = self.coordinator_seats() else {
            return;
        };
        for seat in seats.values() {
            match seat.state {
                RemoteState::Preparing => match self.drive_prepare(seat).await {
                    Ok(prepared) => {
                        let mut next = seat.clone();
                        next.workspace = prepared.workspace;
                        next.model = prepared.model;
                        next.lease_length_ms = prepared.lease_length_ms;
                        next.state = RemoteState::Prepared;
                        self.save_logged(&next);
                        if let Err(failure) = self.drive_commit(&next, &next.address).await {
                            crate::logging::warn(&format!(
                                "federation spawn restart commit refused: {}",
                                failure.detail
                            ));
                        }
                    }
                    Err(failure) => {
                        crate::logging::warn(&format!(
                            "federation spawn restart prepare refused: {}",
                            failure.detail
                        ));
                        self.fail_and_release(seat).await;
                    }
                },
                RemoteState::Prepared => {
                    if let Err(failure) = self.drive_commit(seat, &seat.address).await {
                        crate::logging::warn(&format!(
                            "federation spawn restart commit refused: {}",
                            failure.detail
                        ));
                    }
                }
                RemoteState::Committed if !seat.credit_sent => {
                    if let Some(credit_id) = seat.credit {
                        let credit = Credit {
                            id: credit_id,
                            seat: seat.attempt.seat,
                            amount: seat.prepare.budget,
                        };
                        if let Err(error) = budget::spawn_send_credit(&self.home, credit, seat.peer)
                        {
                            crate::logging::warn(&format!(
                                "federation spawn restart credit enqueue: {error:#}"
                            ));
                        } else {
                            let mut next = seat.clone();
                            next.credit_sent = true;
                            self.save_logged(&next);
                        }
                    }
                }
                RemoteState::StopPending => {
                    self.redrive_stop(seat).await;
                    let _outcome = self.settle_stops(now_ms).await;
                }
                _ => {}
            }
        }
    }

    /// Retry stop requests for seats whose proof has not arrived yet. A late
    /// proof moves StopUnconfirmed or StopPending to Stopped (best effort).
    pub(crate) async fn retry_stops(&self, now_ms: u64) -> Option<StopOutcome> {
        let Ok(seats) = self.coordinator_seats() else {
            return None;
        };
        for seat in seats.values() {
            if matches!(
                seat.state,
                RemoteState::StopPending | RemoteState::StopUnconfirmed
            ) {
                self.redrive_stop(seat).await;
            }
        }
        self.settle_stops(now_ms).await
    }

    async fn redrive_stop(&self, seat: &CoordinatorSeat) {
        let seats = match self.seats_logged() {
            Some(seats) => seats,
            None => return,
        };
        let subtree = descendants(&seats, seat.attempt.seat);
        for id in subtree {
            let Some(current) = seats.get(&id) else {
                continue;
            };
            if !matches!(
                current.state,
                RemoteState::StopPending | RemoteState::StopUnconfirmed
            ) || !current.proof.is_empty()
            {
                continue;
            }
            let op = current.stop_op.unwrap_or_else(fresh_op);
            let command = SpawnCommand {
                op,
                body: SpawnOperation::Stop(StopRequest {
                    attempt: current.attempt,
                    subtree: true,
                }),
            };
            if let Ok(Reply::Spawn(jcode_federation_types::spawn::SpawnReply::Receipt(receipt))) =
                self.transport
                    .request(current.peer, Request::Spawn(command))
                    .await
                && let SpawnOutcome::Stopped(report) = receipt.outcome
            {
                self.record_proof(current, &report);
            }
        }
    }
}

fn coordinator_seat(session: &SessionKey) -> SeatId {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"jcode-coordinator-seat:");
    hasher.update(session.as_str().as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    SeatId(OpId::from_bytes(bytes))
}

/// Write or replace one observe binding line in R's roster-seats file.
pub(crate) fn write_observe_binding(
    home: &Path,
    binding: &SeatBinding,
    peer: DaemonId,
    address: &str,
) {
    let line = format!(
        "observe {} {} {} {peer} {address}",
        binding.seat.0, binding.coordinator, binding.executor
    );
    super::write_roster_line(home, &binding.seat.0.to_string(), line);
}

/// Used by the stop reply to name a seat's host in the roster row.
#[allow(dead_code)]
pub(crate) fn stop_wording(seat: &CoordinatorSeat) -> String {
    format!("Stop pending on {}: {}", seat.host_label, seat.address)
}
