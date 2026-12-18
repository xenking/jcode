//! W's side of remote spawn: staged and committed attempts, the session that
//! runs the worker, and the stop proof.
//!
//! The state machine and receipt rules are independent of the daemon through
//! [`WorkerRuntime`], so tests drive commit retries and stop-before-commit
//! without a live server.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use anyhow::Result;
use jcode_federation_types::{
    DaemonId, OpId, SeatId, SessionKey,
    offers::{PlacementRefusal, ResolvedPlacement},
    spawn::{
        AttemptId, CommitRequest, Committed, LeaseAnswer, LeaseChallenge, PrepareRequest, Prepared,
        SpawnCommand, SpawnOperation, SpawnOutcome, SpawnReceipt, SpawnRefusal, SpawnRefusalKind,
        SpawnReply, StopReport, StopRequest,
    },
};

use super::enroll;
use super::lease::TurnGate;
use super::placement;
use super::refusal::Refusal;
use super::store::{HostSeat, HostState, SeatBody, Store};

/// What the daemon does for a hosted attempt. The real implementation creates
/// a headless session and stops a local tree; tests count calls.
pub(crate) trait WorkerRuntime: Send + Sync {
    /// Recheck a placement against this daemon's current offer table.
    fn confirm_placement(&self, placement: &ResolvedPlacement) -> Result<(), PlacementRefusal>;
    /// Idempotent by `session`: an existing session with that ID is reused.
    fn ensure_session(&self, seat: &HostSeat, session: &SessionKey, prompt: &str) -> Result<()>;
    fn stop_tree(&self, session: &SessionKey, subtree: bool) -> Result<Vec<SessionKey>>;
    fn write_execute_binding(&self, seat: &HostSeat);
    fn bind_budget(&self, seat: &HostSeat, session: &SessionKey, root: DaemonId) -> Result<()>;
    fn roster_waiting(&self, seat: &HostSeat, restart: bool) -> bool;
    fn roster_stopped(&self, seat: &HostSeat, op: OpId);
    fn start_first_turn(&self, seat: &HostSeat, session: &SessionKey, prompt: &str);
    fn resume_wakes(&self, session: &SessionKey);
    fn mark_restarted(&self, seat: &HostSeat);
    /// Whether the seat's runtime grant is used up on this daemon.
    fn runtime_exhausted(&self, seat: &HostSeat) -> bool;
}

pub(crate) struct Hosted {
    home: PathBuf,
    store: Store,
    runtime: Arc<dyn WorkerRuntime>,
    gates: Mutex<HashMap<SeatId, TurnGate>>,
    nonce: Mutex<u64>,
    announce: Mutex<Vec<HostSeat>>,
    lifecycle: Mutex<()>,
}

impl Hosted {
    pub(crate) fn new(home: PathBuf, runtime: Arc<dyn WorkerRuntime>) -> Self {
        Self {
            store: Store::new(&home),
            home,
            runtime,
            gates: Mutex::new(HashMap::new()),
            nonce: Mutex::new(0),
            announce: Mutex::new(Vec::new()),
            lifecycle: Mutex::new(()),
        }
    }

    pub(super) fn store(&self) -> &Store {
        &self.store
    }

    pub(crate) fn handle(&self, peer: DaemonId, command: SpawnCommand) -> SpawnReply {
        let _lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let payload = match command.digest() {
            Ok(payload) => payload,
            Err(error) => {
                return SpawnReply::Refused(SpawnRefusal::new(
                    SpawnRefusalKind::Unsupported,
                    error.to_string(),
                ));
            }
        };
        if let Ok(Some(existing)) = self.store.receipt(peer, command.op) {
            return if existing.payload == payload {
                SpawnReply::Receipt(existing)
            } else {
                SpawnReply::Refused(SpawnRefusal::new(
                    SpawnRefusalKind::OpConflict,
                    "this operation ID was used with a different payload",
                ))
            };
        }
        let result = match &command.body {
            SpawnOperation::Prepare(request) => self.prepare(peer, command.op, payload, request),
            SpawnOperation::Commit(request) => self.commit(peer, command.op, payload, request),
            SpawnOperation::Stop(request) => self.stop(peer, command.op, payload, request),
            SpawnOperation::Report(_) => Err(Refusal::new(
                SpawnRefusalKind::Unsupported,
                "this daemon hosts workers; the coordinator handles reports",
            )),
        };
        match result {
            Ok(outcome) => SpawnReply::Receipt(SpawnReceipt {
                op: command.op,
                payload,
                outcome,
            }),
            Err(refusal) => SpawnReply::Refused(refusal.wire()),
        }
    }

    fn prepare(
        &self,
        peer: DaemonId,
        op: OpId,
        payload: jcode_federation_types::Digest,
        request: &PrepareRequest,
    ) -> Result<SpawnOutcome, Refusal> {
        enroll::require_enrolled(&self.home, peer)?;
        if request.budget == jcode_federation_types::budget::Envelope::ZERO {
            return Err(Refusal::new(
                SpawnRefusalKind::BudgetRequired,
                "a remote spawn needs a non-zero budget",
            ));
        }
        if let Some(SeatBody::Host(current)) = self.store.current_seat_logged(request.attempt.seat)
        {
            if current.coordinator_daemon != peer {
                return Err(Refusal::new(
                    SpawnRefusalKind::NotVisible,
                    "this peer does not coordinate that seat",
                ));
            }
            if request.attempt.generation < current.attempt.generation {
                return Err(Refusal::new(
                    SpawnRefusalKind::StaleAttempt,
                    format!(
                        "attempt {} was superseded by attempt {}",
                        request.attempt.generation, current.attempt.generation
                    ),
                ));
            }
        }
        let workspace = enroll::workspace(
            &self.home,
            peer,
            request.workspace.as_deref(),
            request.attempt.seat,
            request.attempt.generation,
        )?;
        if let Some(SeatBody::Host(current)) = self.store.current_seat_logged(request.attempt.seat)
            && current.attempt == request.attempt
        {
            return match current.state {
                HostState::Stopped | HostState::Stopping => Err(Refusal::new(
                    SpawnRefusalKind::Stopped,
                    "the seat was stopped",
                )),
                HostState::Staged | HostState::Committed => Ok(SpawnOutcome::Prepared(Prepared {
                    attempt: current.attempt,
                    workspace: current.workspace,
                    model: current.model,
                    lease_length_ms: current.lease_length_ms,
                })),
            };
        }
        self.runtime
            .confirm_placement(&request.placement)
            .map_err(placement::placement_refusal)?;
        let model = request.placement.route.model().to_owned();
        if crate::session::WorkerModelApproval::required_for(&model) {
            return Err(Refusal::new(
                SpawnRefusalKind::ModelUnavailable,
                format!(
                    "remote spawn cannot use premium model {:?} without owner approval; choose another model",
                    model
                ),
            ));
        }
        let workspace_text = workspace.display().to_string();
        let lease_length_ms = jcode_federation_types::spawn::LEASE_LENGTH_MS;
        let prepared = Prepared {
            attempt: request.attempt,
            workspace: workspace_text.clone(),
            model: model.clone(),
            lease_length_ms,
        };
        let receipt = SpawnReceipt {
            op,
            payload,
            outcome: SpawnOutcome::Prepared(prepared.clone()),
        };
        let seat = HostSeat {
            attempt: request.attempt,
            coordinator: request.coordinator.clone(),
            coordinator_daemon: peer,
            coordinator_address: String::new(),
            address: String::new(),
            workspace: workspace_text,
            model,
            label: request.label.clone(),
            state: HostState::Staged,
            session: None,
            lease_length_ms,
            commit_op: None,
            stop_op: None,
            stop_sessions: Vec::new(),
            effort: request.placement.effort.clone(),
            initial_prompt: None,
            route_provider: request.placement.route.provider().to_owned(),
            api_method: request.placement.api_method.clone(),
            tools: Some(request.placement.tools.clone()),
            runtime_secs: request.runtime_secs,
            runtime_stopped: false,
        };
        self.store
            .commit(|tx| {
                self.store.save_seat(
                    tx,
                    seat.attempt.seat,
                    seat.attempt.generation,
                    &SeatBody::Host(seat.clone()),
                )?;
                self.store.save_receipt(tx, peer, &receipt)?;
                Ok(())
            })
            .map_err(|error| {
                crate::logging::warn(&format!("federation spawn prepare write: {error:#}"));
                Refusal::new(
                    SpawnRefusalKind::Unavailable,
                    "the executor could not store the prepare",
                )
            })?;
        Ok(SpawnOutcome::Prepared(prepared))
    }

    fn commit(
        &self,
        peer: DaemonId,
        op: OpId,
        payload: jcode_federation_types::Digest,
        request: &CommitRequest,
    ) -> Result<SpawnOutcome, Refusal> {
        let seat = match self.store.current_seat(request.attempt.seat) {
            Ok(Some(SeatBody::Host(seat))) => seat,
            _ => {
                return Err(Refusal::new(
                    SpawnRefusalKind::NotVisible,
                    format!(
                        "attempt {} was never prepared here",
                        request.attempt.generation
                    ),
                ));
            }
        };
        if seat.coordinator_daemon != peer {
            return Err(Refusal::new(
                SpawnRefusalKind::NotVisible,
                "this peer does not coordinate that seat",
            ));
        }
        if seat.attempt.generation != request.attempt.generation {
            return Err(Refusal::new(
                SpawnRefusalKind::StaleAttempt,
                format!(
                    "attempt {} was superseded by attempt {}",
                    request.attempt.generation, seat.attempt.generation
                ),
            ));
        }
        match seat.state {
            HostState::Stopped | HostState::Stopping => {
                return Err(Refusal::new(
                    SpawnRefusalKind::Stopped,
                    "the seat was stopped before commit",
                ));
            }
            HostState::Committed => {
                if seat.commit_op == Some(op)
                    && let Some(committed) = committed_outcome(&seat)
                {
                    return Ok(committed);
                }
                return Err(Refusal::new(
                    SpawnRefusalKind::OpConflict,
                    "this attempt is already committed",
                ));
            }
            HostState::Staged => {}
        }
        enroll::require_enrolled(&self.home, peer)?;
        let session = deterministic_session(&seat.attempt).map_err(|error| {
            crate::logging::warn(&format!("federation spawn session id: {error:#}"));
            Refusal::new(
                SpawnRefusalKind::Unavailable,
                "the executor could not name the worker session",
            )
        })?;
        self.runtime
            .bind_budget(&seat, &session, peer)
            .map_err(|error| {
                crate::logging::warn(&format!("federation spawn budget bind: {error:#}"));
                Refusal::new(
                    SpawnRefusalKind::Unavailable,
                    "the executor could not bind the seat budget",
                )
            })?;
        self.runtime
            .ensure_session(&seat, &session, &request.prompt)
            .map_err(|error| {
                crate::logging::warn(&format!("federation spawn session: {error:#}"));
                Refusal::new(
                    SpawnRefusalKind::Unavailable,
                    "the executor could not create the worker session",
                )
            })?;
        let mut next = seat.clone();
        next.state = HostState::Committed;
        next.session = Some(session.clone());
        next.commit_op = Some(op);
        next.coordinator_daemon = peer;
        next.coordinator_address = request.coordinator_address.clone();
        next.initial_prompt = Some(request.prompt.clone());
        next.address = request.address.clone();
        let Some(committed) = committed_outcome(&next) else {
            return Err(Refusal::new(
                SpawnRefusalKind::Unavailable,
                "the executor could not prepare the commit",
            ));
        };
        let receipt = SpawnReceipt {
            op,
            payload,
            outcome: committed.clone(),
        };
        self.store
            .commit(|tx| {
                self.store.save_seat(
                    tx,
                    next.attempt.seat,
                    next.attempt.generation,
                    &SeatBody::Host(next.clone()),
                )?;
                self.store.save_receipt(tx, peer, &receipt)?;
                Ok(())
            })
            .map_err(|error| {
                crate::logging::warn(&format!("federation spawn commit write: {error:#}"));
                Refusal::new(
                    SpawnRefusalKind::Unavailable,
                    "the executor could not store the commit",
                )
            })?;
        self.gates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                next.attempt.seat,
                TurnGate::new(Duration::from_millis(next.lease_length_ms)),
            );
        self.supersede_older_attempts(&next);
        self.runtime.write_execute_binding(&next);
        self.runtime.roster_waiting(&next, false);
        self.runtime
            .start_first_turn(&next, &session, &request.prompt);
        Ok(committed)
    }

    /// A new generation never inherits the old attempt's session or fence.
    fn supersede_older_attempts(&self, current: &HostSeat) {
        let Ok(seats) = self.store.all_seats() else {
            return;
        };
        for body in seats {
            let SeatBody::Host(old) = body else {
                continue;
            };
            if old.attempt.seat != current.attempt.seat
                || old.attempt.generation >= current.attempt.generation
                || !matches!(old.state, HostState::Committed | HostState::Stopping)
            {
                continue;
            }
            let sessions = match old
                .session
                .as_ref()
                .map(|session| self.runtime.stop_tree(session, true))
            {
                Some(Ok(sessions)) => sessions,
                Some(Err(error)) => {
                    crate::logging::warn(&format!("federation spawn supersede stop: {error:#}"));
                    Vec::new()
                }
                None => Vec::new(),
            };
            let mut stopped = old.clone();
            stopped.state = HostState::Stopped;
            stopped.stop_sessions = sessions;
            self.commit_logged(|tx| {
                self.store.save_seat_only(
                    tx,
                    stopped.attempt.seat,
                    stopped.attempt.generation,
                    &SeatBody::Host(stopped.clone()),
                )?;
                Ok(())
            });
        }
    }

    fn stop(
        &self,
        peer: DaemonId,
        op: OpId,
        payload: jcode_federation_types::Digest,
        request: &StopRequest,
    ) -> Result<SpawnOutcome, Refusal> {
        let Some(SeatBody::Host(seat)) = self.store.current_seat_logged(request.attempt.seat)
        else {
            return Err(Refusal::new(
                SpawnRefusalKind::NotVisible,
                "no attempt is known for this seat",
            ));
        };
        if seat.coordinator_daemon != peer {
            return Err(Refusal::new(
                SpawnRefusalKind::NotVisible,
                "this peer does not coordinate that seat",
            ));
        }
        if seat.attempt.generation != request.attempt.generation {
            return Err(Refusal::new(
                SpawnRefusalKind::StaleAttempt,
                format!(
                    "attempt {} was superseded by attempt {}",
                    request.attempt.generation, seat.attempt.generation
                ),
            ));
        }
        if seat.state == HostState::Stopped {
            let report = stop_report(&seat, &seat.stop_sessions);
            let receipt = SpawnReceipt {
                op,
                payload,
                outcome: SpawnOutcome::Stopped(report.clone()),
            };
            self.commit_logged(|tx| {
                self.store.save_receipt(tx, peer, &receipt)?;
                Ok(())
            });
            return Ok(SpawnOutcome::Stopped(report));
        }
        if seat.state == HostState::Staged {
            let mut next = seat.clone();
            next.state = HostState::Stopped;
            next.stop_op = Some(op);
            let report = stop_report(&next, &[]);
            let receipt = SpawnReceipt {
                op,
                payload,
                outcome: SpawnOutcome::Stopped(report.clone()),
            };
            self.store
                .commit(|tx| {
                    self.store.save_seat(
                        tx,
                        next.attempt.seat,
                        next.attempt.generation,
                        &SeatBody::Host(next.clone()),
                    )?;
                    self.store.save_receipt(tx, peer, &receipt)?;
                    Ok(())
                })
                .map_err(|error| {
                    crate::logging::warn(&format!("federation spawn stop write: {error:#}"));
                    Refusal::new(SpawnRefusalKind::Unavailable, "could not store the stop")
                })?;
            return Ok(SpawnOutcome::Stopped(report));
        }
        // Committed or Stopping: tombstone first so no turn or lease survives.
        let mut stopping = seat.clone();
        stopping.state = HostState::Stopping;
        stopping.stop_op = Some(op);
        self.store
            .commit(|tx| {
                self.store.save_seat(
                    tx,
                    stopping.attempt.seat,
                    stopping.attempt.generation,
                    &SeatBody::Host(stopping.clone()),
                )?;
                Ok(())
            })
            .map_err(|error| {
                crate::logging::warn(&format!("federation spawn stop tombstone: {error:#}"));
                Refusal::new(SpawnRefusalKind::Unavailable, "could not store the stop")
            })?;
        let sessions = match &stopping.session {
            Some(session) => self
                .runtime
                .stop_tree(session, request.subtree)
                .map_err(|error| {
                    crate::logging::warn(&format!("federation spawn stop tree: {error:#}"));
                    Refusal::new(
                        SpawnRefusalKind::Unavailable,
                        "the executor could not stop the worker tree",
                    )
                })?,
            None => Vec::new(),
        };
        let mut stopped = stopping;
        stopped.state = HostState::Stopped;
        stopped.stop_sessions = sessions.clone();
        let report = stop_report(&stopped, &sessions);
        let receipt = SpawnReceipt {
            op,
            payload,
            outcome: SpawnOutcome::Stopped(report.clone()),
        };
        self.store
            .commit(|tx| {
                self.store.save_seat(
                    tx,
                    stopped.attempt.seat,
                    stopped.attempt.generation,
                    &SeatBody::Host(stopped.clone()),
                )?;
                self.store.save_receipt(tx, peer, &receipt)?;
                Ok(())
            })
            .map_err(|error| {
                crate::logging::warn(&format!("federation spawn stop proof: {error:#}"));
                Refusal::new(
                    SpawnRefusalKind::Unavailable,
                    "the executor could not store the stop proof",
                )
            })?;
        self.runtime.roster_stopped(&stopped, op);
        Ok(SpawnOutcome::Stopped(report))
    }

    /// Refuse a message fenced to an attempt that is no longer current.
    pub(crate) fn check_message_attempt(
        &self,
        attempt: AttemptId,
        to: &SessionKey,
    ) -> Result<(), Refusal> {
        let Some(SeatBody::Host(seat)) = self.store.current_seat_logged(attempt.seat) else {
            return Err(Refusal::new(
                SpawnRefusalKind::NotVisible,
                "no such remote seat here",
            ));
        };
        if seat.attempt.generation != attempt.generation {
            return Err(Refusal::new(
                SpawnRefusalKind::StaleAttempt,
                format!(
                    "attempt {} was superseded by attempt {}",
                    attempt.generation, seat.attempt.generation
                ),
            ));
        }
        if seat.state != HostState::Committed {
            return Err(Refusal::new(
                SpawnRefusalKind::Stopped,
                "the seat is not running",
            ));
        }
        if seat.session.as_ref() != Some(to) {
            return Err(Refusal::new(
                SpawnRefusalKind::StaleAttempt,
                "the recipient does not belong to this attempt",
            ));
        }
        Ok(())
    }

    pub(crate) fn host_for_session(&self, session: &str) -> Option<HostSeat> {
        let seats = match self.store.all_seats() {
            Ok(seats) => seats,
            Err(error) => {
                crate::logging::warn(&format!("federation spawn seats: {error:#}"));
                return None;
            }
        };
        seats.into_iter().find_map(|seat| match seat {
            SeatBody::Host(host)
                if host.state == HostState::Committed
                    && host
                        .session
                        .as_ref()
                        .is_some_and(|key| key.as_str() == session) =>
            {
                Some(host)
            }
            _ => None,
        })
    }

    /// A live lease is required for every turn and every paid effect.
    pub(crate) fn lease_live(&self, session: &str, now: Duration) -> bool {
        let Some(seat) = self.host_for_session(session) else {
            return true;
        };
        let lease_live = self
            .gates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&seat.attempt.seat)
            .is_some_and(|gate| gate.lease.live(now));
        lease_live && (seat.runtime_secs.is_none() || !self.runtime.runtime_exhausted(&seat))
    }

    /// Stop committed seats whose runtime grant is used up. The daemon's
    /// runtime watch calls this; the stop proof and member status publish to R.
    pub(crate) fn enforce_runtime(&self) {
        let _lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let seats = match self.store.all_seats() {
            Ok(seats) => seats,
            Err(error) => {
                crate::logging::warn(&format!("federation spawn runtime seats: {error:#}"));
                return;
            }
        };
        for seat in seats.into_iter().filter_map(|body| match body {
            SeatBody::Host(seat) => Some(seat),
            SeatBody::Coordinator(_) => None,
        }) {
            if self.current_generation(seat.attempt.seat) != Some(seat.attempt.generation) {
                continue;
            }
            if !matches!(seat.state, HostState::Committed | HostState::Stopping) {
                continue;
            }
            if seat.session.is_none()
                || seat.runtime_secs.is_none()
                || !self.runtime.runtime_exhausted(&seat)
            {
                continue;
            }
            self.stop_expired_runtime(seat);
        }
    }

    fn stop_expired_runtime(&self, seat: HostSeat) {
        let Some(session) = seat.session.clone() else {
            return;
        };
        let op = seat.stop_op.unwrap_or_else(super::store::fresh_op);
        let stopping = if seat.state == HostState::Stopping {
            seat
        } else {
            let mut stopping = seat;
            stopping.state = HostState::Stopping;
            stopping.stop_op = Some(op);
            stopping.runtime_stopped = true;
            self.commit_logged(|tx| {
                self.store.save_seat(
                    tx,
                    stopping.attempt.seat,
                    stopping.attempt.generation,
                    &SeatBody::Host(stopping.clone()),
                )?;
                Ok(())
            });
            stopping
        };
        let sessions = match self.runtime.stop_tree(&session, true) {
            Ok(sessions) => sessions,
            Err(error) => {
                crate::logging::warn(&format!("federation spawn runtime stop tree: {error:#}"));
                return;
            }
        };
        let mut stopped = stopping;
        stopped.state = HostState::Stopped;
        stopped.stop_sessions = sessions;
        self.commit_logged(|tx| {
            self.store.save_seat(
                tx,
                stopped.attempt.seat,
                stopped.attempt.generation,
                &SeatBody::Host(stopped.clone()),
            )?;
            Ok(())
        });
        self.runtime.roster_stopped(&stopped, op);
    }

    pub(crate) fn accept_lease(&self, answer: &LeaseAnswer, now: Duration) -> bool {
        let Some(SeatBody::Host(seat)) = self.store.current_seat_logged(answer.attempt.seat) else {
            return false;
        };
        if seat.attempt != answer.attempt || seat.state != HostState::Committed {
            return false;
        }
        let mut gates = self.gates.lock().unwrap_or_else(PoisonError::into_inner);
        let gate = gates
            .entry(answer.attempt.seat)
            .or_insert_with(|| TurnGate::new(Duration::from_millis(seat.lease_length_ms)));
        let was_live = gate.lease.live(now);
        let accepted = gate.lease.accept(answer.nonce, now);
        if accepted
            && !was_live
            && let Some(session) = &seat.session
        {
            drop(gates);
            self.runtime.resume_wakes(session);
        }
        accepted
    }

    /// Start a one-shot lease challenge for an attempt. Un-enrolled peers get
    /// no challenge, so the lease runs out and the worker parks.
    pub(crate) fn begin_challenge(
        &self,
        attempt: AttemptId,
        now: Duration,
    ) -> Option<(DaemonId, LeaseChallenge)> {
        let SeatBody::Host(seat) = self.store.current_seat_logged(attempt.seat)? else {
            return None;
        };
        if seat.attempt != attempt || seat.state != HostState::Committed {
            return None;
        }
        if enroll::require_enrolled(&self.home, seat.coordinator_daemon).is_err() {
            return None;
        }
        let nonce = {
            let mut nonce = self.nonce.lock().unwrap_or_else(PoisonError::into_inner);
            *nonce += 1;
            *nonce
        };
        let mut gates = self.gates.lock().unwrap_or_else(PoisonError::into_inner);
        let gate = gates
            .entry(attempt.seat)
            .or_insert_with(|| TurnGate::new(Duration::from_millis(seat.lease_length_ms)));
        if !gate.lease.needs_renewal(now) {
            return None;
        }
        gate.lease.begin(nonce, now);
        Some((seat.coordinator_daemon, LeaseChallenge { attempt, nonce }))
    }

    pub(crate) fn recover_blocking(self: &Arc<Self>) {
        let hosted = Arc::clone(self);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || hosted.recover());
        } else {
            self.recover();
        }
    }

    /// W restart: every committed seat comes back restarted with no live
    /// lease, announced as Waiting, never stopped or Unreachable.
    pub(crate) fn recover(&self) {
        let Ok(seats) = self.store.all_seats() else {
            return;
        };
        for body in seats {
            let SeatBody::Host(seat) = body else {
                continue;
            };
            if Some(seat.attempt.generation) != self.current_generation(seat.attempt.seat) {
                continue;
            }
            match seat.state {
                HostState::Committed => {
                    self.gates
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(
                            seat.attempt.seat,
                            TurnGate::new(Duration::from_millis(seat.lease_length_ms)),
                        );
                    self.runtime.mark_restarted(&seat);
                    self.runtime.write_execute_binding(&seat);
                    if let (Some(session), Some(prompt)) =
                        (&seat.session, seat.initial_prompt.as_deref())
                    {
                        self.runtime.start_first_turn(&seat, session, prompt);
                    }
                    if !self.runtime.roster_waiting(&seat, true) {
                        self.announce
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(seat.clone());
                    }
                }
                HostState::Stopping => {
                    if let Some(session) = &seat.session
                        && let Ok(sessions) = self.runtime.stop_tree(session, true)
                    {
                        let mut stopped = seat.clone();
                        stopped.state = HostState::Stopped;
                        stopped.stop_sessions = sessions;
                        self.commit_logged(|tx| {
                            self.store.save_seat(
                                tx,
                                stopped.attempt.seat,
                                stopped.attempt.generation,
                                &SeatBody::Host(stopped.clone()),
                            )?;
                            Ok(())
                        });
                        if let Some(op) = stopped.stop_op {
                            self.runtime.roster_stopped(&stopped, op);
                        }
                    }
                }
                HostState::Staged | HostState::Stopped => {}
            }
        }
    }

    fn current_generation(&self, seat: SeatId) -> Option<u64> {
        match self.store.current_seat_logged(seat)? {
            SeatBody::Host(host) => Some(host.attempt.generation),
            SeatBody::Coordinator(_) => None,
        }
    }

    /// Retry the restart announcement until the roster has loaded the seat.
    pub(crate) fn retry_announcements(&self) {
        let pending = {
            let mut pending = self.announce.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *pending)
        };
        if pending.is_empty() {
            return;
        }
        let mut keep = Vec::new();
        for seat in pending {
            if !self.runtime.roster_waiting(&seat, true) {
                keep.push(seat);
            }
        }
        if !keep.is_empty() {
            self.announce
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(keep);
        }
    }

    pub(crate) fn owns_seat(&self, seat: SeatId) -> bool {
        matches!(
            self.store.current_seat_logged(seat),
            Some(SeatBody::Host(_))
        )
    }

    pub(crate) fn committed_seats(&self) -> Vec<HostSeat> {
        let seats = match self.store.all_seats() {
            Ok(seats) => seats,
            Err(error) => {
                crate::logging::warn(&format!("federation spawn seats: {error:#}"));
                return Vec::new();
            }
        };
        seats
            .into_iter()
            .filter_map(|seat| match seat {
                SeatBody::Host(host) if host.state == HostState::Committed => Some(host),
                _ => None,
            })
            .collect()
    }

    /// Seats whose member status still has to reach R: committed seats and
    /// stopped seats whose final report may still be unacknowledged.
    pub(crate) fn reportable_seats(&self) -> Vec<HostSeat> {
        let seats = match self.store.all_seats() {
            Ok(seats) => seats,
            Err(error) => {
                crate::logging::warn(&format!("federation spawn seats: {error:#}"));
                return Vec::new();
            }
        };
        seats
            .into_iter()
            .filter_map(|seat| match seat {
                SeatBody::Host(host)
                    if host.session.is_some()
                        && self.current_generation(host.attempt.seat)
                            == Some(host.attempt.generation)
                        && matches!(host.state, HostState::Committed | HostState::Stopped)
                        && (host.state == HostState::Committed
                            || host.runtime_stopped && !self.stopped_seat_reported(&host)) =>
                {
                    Some(host)
                }
                _ => None,
            })
            .collect()
    }

    fn stopped_seat_reported(&self, seat: &HostSeat) -> bool {
        match self.store.report_acked(seat.attempt) {
            Ok(acked) => acked,
            Err(error) => {
                crate::logging::warn(&format!(
                    "federation spawn retired seat report ack: {error:#}"
                ));
                false
            }
        }
    }

    #[cfg(test)]
    pub(super) fn gate_seats(&self) -> Vec<SeatId> {
        let gates = self.gates.lock().unwrap_or_else(PoisonError::into_inner);
        let mut seats: Vec<SeatId> = gates.keys().copied().collect();
        seats.sort();
        seats
    }

    fn commit_logged(&self, change: impl FnOnce(&rusqlite::Transaction<'_>) -> anyhow::Result<()>) {
        if let Err(error) = self.store.commit(change) {
            crate::logging::warn(&format!("federation spawn store write: {error:#}"));
        }
    }
}

fn stop_report(seat: &HostSeat, sessions: &[SessionKey]) -> StopReport {
    StopReport {
        attempt: seat.attempt,
        seat: seat.attempt.seat,
        sessions: sessions.to_vec(),
        best_effort: true,
    }
}

fn committed_outcome(seat: &HostSeat) -> Option<SpawnOutcome> {
    Some(SpawnOutcome::Committed(Committed {
        attempt: seat.attempt,
        session: seat.session.clone()?,
        workspace: seat.workspace.clone(),
        model: seat.model.clone(),
        lease_length_ms: seat.lease_length_ms,
    }))
}

/// Deterministic per attempt, so a retried commit or a crash before the
/// receipt reuses the same session instead of creating a second one.
pub(crate) fn deterministic_session(attempt: &AttemptId) -> anyhow::Result<SessionKey> {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"jcode-spawn-session:");
    hasher.update(attempt.seat.0.to_string().as_bytes());
    hasher.update(b":");
    hasher.update(attempt.generation.to_le_bytes());
    let digest = hasher.finalize();
    let hex: String = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("session_spawn_{hex}")
        .parse()
        .map_err(|error| anyhow::anyhow!("invalid spawn session id: {error}"))
}

impl HostSeat {
    #[allow(dead_code)]
    pub(crate) fn coordinator_session(&self) -> &SessionKey {
        &self.coordinator
    }
}
