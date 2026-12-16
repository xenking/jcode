//! One in-process authority for turn admission, lifecycle and quiescence.
//!
//! Roster status and streaming describe presentation, not ownership. Participants
//! publish facts here before execution and retain their guards through cleanup.
//! Checkpoint acknowledgement is explicit and follows durable transcript saving.
use crate::protocol::{RolloutAdmissionHold, RolloutBlocker, RolloutHoldPhase};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// The tool whose pending call stands for a whole rollout wait.
pub(crate) const ROLLOUT_WAIT_TOOL: &str = "rollout_wait";

static GLOBAL: LazyLock<ActivityRegistry> = LazyLock::new(ActivityRegistry::default);

pub fn global() -> &'static ActivityRegistry {
    &GLOBAL
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnPhase {
    Admitted,
    InTool,
    AskBlocked,
    RolloutWaiting,
    BoundaryParked,
    CheckpointRequested,
    Checkpointed,
    Terminal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionActivity {
    pub session_id: String,
    pub phase: TurnPhase,
    pub reason: String,
    /// Checkpointing does not release execution or publication ownership.
    pub active: bool,
    pub checkpoint_pending: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_rollout: Option<String>,
    /// Seconds since the session's turn took its first lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_age_secs: Option<u64>,
    /// Why a requested checkpoint cannot be acknowledged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_error: Option<String>,
}

/// Sessions a replacement never waits for: the one that started the rollout and
/// those parked on it. Neither can finish before the rollout does.
#[derive(Clone, Copy, Debug, Default)]
pub struct RolloutExemption<'a> {
    pub rollout: Option<&'a str>,
    pub initiator: Option<&'a str>,
}

impl RolloutExemption<'_> {
    fn exempts(&self, session: &SessionActivity) -> bool {
        self.initiator == Some(session.session_id.as_str())
            || self
                .rollout
                .is_some_and(|id| session.waiting_rollout.as_deref() == Some(id))
    }
}

impl SessionActivity {
    pub fn is_busy(&self) -> bool {
        self.active
    }

    /// A pending ask can be interrupted into a durable checkpoint without a
    /// user answer. It still owns a lease, so it is not idle-upgrade quiescence.
    pub fn is_checkpointable(&self) -> bool {
        matches!(
            self.phase,
            TurnPhase::AskBlocked | TurnPhase::BoundaryParked | TurnPhase::Checkpointed
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ActivitySnapshot {
    pub revision: u64,
    pub admissions_closed: bool,
    pub sessions: Vec<SessionActivity>,
}

impl ActivitySnapshot {
    pub fn busy_sessions(&self) -> Vec<String> {
        self.sessions
            .iter()
            .filter(|session| session.is_busy())
            .map(|session| session.session_id.clone())
            .collect()
    }

    /// Reload drain waits for computation, not a user answer that can be
    /// durably checkpointed. Idle upgrades must use `busy_sessions` instead.
    pub fn drain_sessions(&self) -> Vec<String> {
        self.drain_blockers(RolloutExemption::default())
            .map(|session| session.session_id.clone())
            .collect()
    }

    pub fn drain_blockers<'a, 'e>(
        &'a self,
        exempt: RolloutExemption<'e>,
    ) -> impl Iterator<Item = &'a SessionActivity> + use<'a, 'e> {
        self.checkpoint_blockers()
            .filter(move |session| !exempt.exempts(session))
    }

    pub(crate) fn checkpoint_blockers(&self) -> impl Iterator<Item = &SessionActivity> {
        self.sessions
            .iter()
            .filter(|s| s.is_busy() && !s.is_checkpointable())
    }

    pub fn session(&self, session_id: &str) -> Option<&SessionActivity> {
        self.sessions.iter().find(|s| s.session_id == session_id)
    }

    /// Capture includes the initiator. Only the wait policy excludes it.
    pub fn recovery_sessions(&self, initiator: Option<&str>) -> Vec<String> {
        let mut sessions = self.busy_sessions();
        if let Some(initiator) = initiator {
            sessions.push(initiator.to_owned());
        }
        sessions.sort();
        sessions.dedup();
        sessions
    }
}

#[derive(Clone, Debug)]
enum Participant {
    Admission,
    Execution,
    Tool {
        name: String,
        call: String,
        foreground: bool,
    },
    RolloutWait {
        rollout: String,
        call: String,
    },
    AskWait {
        call: String,
    },
    Boundary {
        drain: u64,
        unstarted: Vec<String>,
    },
}

#[derive(Default)]
struct SessionState {
    participants: BTreeMap<u64, Participant>,
    checkpoint_requested: bool,
    checkpointed: bool,
    checkpoint_error: Option<String>,
    /// Set while the session has any participant.
    started: Option<Instant>,
}

impl SessionState {
    fn parked_ask_call(&self) -> Option<&str> {
        let mut waits = self.participants.values().filter_map(|p| match p {
            Participant::AskWait { call } => Some(call),
            _ => None,
        });
        let call = waits.next()?;
        if waits.next().is_some() {
            return None;
        }
        let mut admission = false;
        let mut execution = false;
        self.participants
            .values()
            .all(|p| match p {
                Participant::Admission => !std::mem::replace(&mut admission, true),
                Participant::Execution => !std::mem::replace(&mut execution, true),
                Participant::Tool { call: owned, .. } => owned == call,
                Participant::AskWait { .. } => true,
                Participant::RolloutWait { .. } | Participant::Boundary { .. } => false,
            })
            .then_some(call)
    }

    fn waiting_rollout(&self) -> Option<&str> {
        let mut admissions = 0;
        let mut executions = 0;
        let mut executing = false;
        let mut foreground = false;
        let (rollout, call) =
            self.participants
                .values()
                .find_map(|participant| match participant {
                    Participant::RolloutWait { rollout, call } => Some((rollout, call)),
                    _ => None,
                })?;
        for participant in self.participants.values() {
            match participant {
                Participant::Admission => admissions += 1,
                Participant::Execution => executions += 1,
                Participant::Tool {
                    name,
                    call: owned,
                    foreground: outer,
                } if name == ROLLOUT_WAIT_TOOL && call == owned => {
                    let seen = if *outer {
                        &mut foreground
                    } else {
                        &mut executing
                    };
                    if *seen {
                        return None;
                    }
                    *seen = true;
                }
                Participant::RolloutWait {
                    rollout: other,
                    call: owned,
                } if rollout == other && call == owned => (),
                _ => return None,
            }
        }
        (admissions <= 1 && executions <= 1 && foreground && executing).then_some(rollout)
    }

    fn snapshot(&self, session_id: &str) -> SessionActivity {
        let active = !self.participants.is_empty();
        let waiting_rollout = self.waiting_rollout().map(str::to_owned);
        let tool = self.participants.values().rev().find_map(|p| match p {
            Participant::Tool { name, .. } => Some(name.as_str()),
            _ => None,
        });
        let (phase, reason) = if self.checkpointed {
            (
                TurnPhase::Checkpointed,
                "durable checkpoint acknowledged".into(),
            )
        } else if let Some(error) = &self.checkpoint_error {
            (
                TurnPhase::CheckpointRequested,
                format!("checkpoint save failed: {error}"),
            )
        } else if self.checkpoint_requested {
            (
                TurnPhase::CheckpointRequested,
                match tool {
                    Some(tool) => format!("checkpoint requested while in tool {tool}"),
                    None if active => "checkpoint requested from admitted turn".into(),
                    None => "turn ended without checkpoint acknowledgement".into(),
                },
            )
        } else if let Some(rollout) = &waiting_rollout {
            (
                TurnPhase::RolloutWaiting,
                format!("passively waiting for rollout {rollout}"),
            )
        } else if self.parked_ask_call().is_some() {
            (
                TurnPhase::AskBlocked,
                "waiting for user answer, checkpointable on interruption".into(),
            )
        } else if let Some(tool) = tool {
            (TurnPhase::InTool, format!("executing tool {tool}"))
        } else if active {
            (
                TurnPhase::Admitted,
                "turn owns admission or publication lease".into(),
            )
        } else {
            (TurnPhase::Terminal, "all turn participants released".into())
        };
        SessionActivity {
            session_id: session_id.to_owned(),
            phase,
            reason,
            active,
            checkpoint_pending: self.checkpoint_requested && !self.checkpointed,
            waiting_rollout,
            turn_age_secs: self.started.map(|started| started.elapsed().as_secs()),
            checkpoint_error: self.checkpoint_error.clone(),
        }
    }
}

struct BoundaryRequest {
    token: u64,
    initiator: Option<String>,
}

impl BoundaryRequest {
    fn owns(&self, token: u64) -> bool {
        self.token == token
    }

    fn parked<'a>(&self, session: &'a SessionState) -> Option<&'a [String]> {
        if session
            .participants
            .values()
            .any(|participant| matches!(participant, Participant::Tool { .. }))
        {
            return None;
        }
        session
            .participants
            .values()
            .find_map(|participant| match participant {
                Participant::Boundary { drain, unstarted } if *drain == self.token => {
                    Some(unstarted.as_slice())
                }
                _ => None,
            })
    }
}

struct Hold {
    token: u64,
    /// `None` holds every session. Tests scope a hold to the sessions they own.
    sessions: Option<BTreeSet<String>>,
    rollout: Option<RolloutAdmissionHold>,
}

#[derive(Default)]
struct State {
    revision: u64,
    next_token: u64,
    hold: Option<Hold>,
    boundary: Option<BoundaryRequest>,
    /// Sessions with a start that waited on the hold, with how many queued
    /// prompts they had when last told. Released ones re-fire.
    deferred: BTreeMap<String, usize>,
    fence: Option<u64>,
    parked_asks_fenced: bool,
    sessions: BTreeMap<String, SessionState>,
    stopping: std::collections::HashSet<std::path::PathBuf>,
    /// Stopped sessions with explicit input that lifts the Stop once the
    /// stopped turn has exited.
    resume_after_exit: BTreeSet<String>,
}

impl State {
    fn start_boundary(&mut self, initiator: Option<&str>) -> Result<u64> {
        let token = self.start_hold(None, None)?;
        self.boundary = Some(BoundaryRequest {
            token,
            initiator: initiator.map(str::to_owned),
        });
        Ok(token)
    }
    fn boundary_token(&self, session: &str) -> Option<u64> {
        let drain = self.boundary.as_ref()?;
        (drain.initiator.as_deref() != Some(session)).then_some(drain.token)
    }
    fn parked_turns(&self, token: u64) -> BTreeMap<String, Vec<String>> {
        let Some(request) = self.boundary.as_ref().filter(|request| request.owns(token)) else {
            return BTreeMap::new();
        };
        self.sessions
            .iter()
            .filter_map(|(id, session)| {
                request
                    .parked(session)
                    .map(|unstarted| (id.clone(), unstarted.to_vec()))
            })
            .collect()
    }
    fn end_boundary(&mut self, token: u64) -> bool {
        if !self
            .boundary
            .as_ref()
            .is_some_and(|request| request.owns(token))
        {
            return false;
        }
        self.boundary = None;
        self.next();
        true
    }
    fn rollout_hold_available(&self) -> bool {
        self.hold
            .as_ref()
            .is_none_or(|hold| self.boundary.as_ref().is_some_and(|d| d.owns(hold.token)))
    }
    fn checkpoint_hold(&mut self, hold: RolloutAdmissionHold) -> Result<(u64, bool)> {
        if let Some(active) = self.hold.as_mut() {
            active.rollout = Some(hold);
            Ok((active.token, false))
        } else {
            Ok((self.start_hold(None, Some(hold))?, true))
        }
    }
    fn next(&mut self) -> u64 {
        loop {
            self.next_token = self.next_token.wrapping_add(1);
            if self.fence != Some(self.next_token)
                && !self
                    .sessions
                    .values()
                    .any(|session| session.participants.contains_key(&self.next_token))
            {
                break;
            }
        }
        // Revisions are change stamps, not ordered sequence numbers. Wrapping
        // must not stop guard cleanup, and live ownership tokens are never reused.
        self.revision = self.revision.wrapping_add(1);
        self.next_token
    }

    fn start_hold(
        &mut self,
        sessions: Option<BTreeSet<String>>,
        rollout: Option<RolloutAdmissionHold>,
    ) -> Result<u64> {
        ensure!(self.hold.is_none(), "new turns are already on hold");
        let token = self.next();
        self.hold = Some(Hold {
            token,
            sessions,
            rollout,
        });
        Ok(token)
    }

    fn rollout_hold(&self) -> Option<RolloutAdmissionHold> {
        self.hold.as_ref()?.rollout.clone()
    }

    fn is_held_for(&self, session_id: &str) -> bool {
        self.hold.as_ref().is_some_and(|hold| {
            hold.sessions
                .as_ref()
                .is_none_or(|sessions| sessions.contains(session_id))
        })
    }

    fn defer(&mut self, session_id: &str, queued: usize) -> Option<bool> {
        self.is_held_for(session_id).then(|| {
            let told = self.deferred.entry(session_id.to_owned()).or_default();
            let grew = queued > *told;
            *told = queued;
            grew
        })
    }

    /// Ends the hold with `token` (any hold when `None`) and returns the
    /// sessions that waited on it, or `None` when no such hold is active.
    fn end_hold(&mut self, token: Option<u64>) -> Option<BTreeMap<String, usize>> {
        let active = self.hold.as_ref()?.token;
        if token.is_some_and(|token| token != active) {
            return None;
        }
        self.hold = None;
        self.next();
        Some(std::mem::take(&mut self.deferred))
    }

    fn snapshot(&self) -> ActivitySnapshot {
        ActivitySnapshot {
            revision: self.revision,
            admissions_closed: self.fence.is_some(),
            sessions: self
                .sessions
                .iter()
                .map(|(id, s)| {
                    let mut activity = s.snapshot(id);
                    if self
                        .boundary
                        .as_ref()
                        .is_some_and(|request| request.parked(s).is_some())
                    {
                        activity.phase = TurnPhase::BoundaryParked;
                        activity.reason = "parked at a durable turn boundary".into();
                    }
                    activity
                })
                .collect(),
        }
    }

    /// Lift each deferred Stop whose session has no turn left, returning them.
    fn lift_exited_resumes(&mut self) -> Vec<String> {
        let mut lifted = Vec::new();
        if self.resume_after_exit.is_empty() {
            return lifted;
        }
        self.resume_after_exit.retain(|session_id| {
            let Ok(path) = stop_path(session_id) else {
                return false;
            };
            if self.stopping.contains(&path)
                || self
                    .sessions
                    .get(session_id)
                    .is_some_and(|session| !session.participants.is_empty())
            {
                return true;
            }
            match std::fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    crate::logging::warn(&format!(
                        "Cannot lift Stop for {session_id} after its turn exited: {error}"
                    ));
                }
                _ => lifted.push(session_id.clone()),
            }
            false
        });
        lifted
    }
}

#[derive(Clone, Default)]
pub struct ActivityRegistry {
    state: Arc<Mutex<State>>,
    changed: Arc<Notify>,
}

impl ActivityRegistry {
    pub(crate) fn begin_boundary_drain(&self, initiator: Option<&str>) -> Result<BoundaryDrain> {
        let mut state = self.lock();
        let token = state.start_boundary(initiator)?;
        Ok(BoundaryDrain {
            registry: self.clone(),
            token,
            _hold: NewTurnHold {
                registry: self.clone(),
                token,
            },
        })
    }

    pub(crate) fn boundary_request(&self, session: &str) -> Option<u64> {
        self.lock().boundary_token(session)
    }

    pub(crate) fn park_boundary(
        &self,
        session: &str,
        drain: u64,
        unstarted: Vec<String>,
    ) -> Option<AdmissionGuard> {
        let mut state = self.lock();
        if state.boundary_token(session) != Some(drain) {
            return None;
        }
        Some(self.insert(
            &mut state,
            session,
            Participant::Boundary { drain, unstarted },
        ))
    }

    pub(crate) async fn boundary_released(&self, session: &str, token: u64) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.boundary_request(session) != Some(token) {
                return;
            }
            changed.await;
        }
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn snapshot(&self) -> ActivitySnapshot {
        self.lock().snapshot()
    }

    /// Must succeed before a turn is accepted, including before Agent locking.
    pub fn admit(&self, session_id: &str) -> Result<AdmissionGuard> {
        self.admit_with(session_id, false)
    }

    fn admit_with(&self, session_id: &str, respect_hold: bool) -> Result<AdmissionGuard> {
        let mut state = self.lock();
        ensure!(
            !(respect_hold && state.is_held_for(session_id)),
            "new turns are paused while a runtime update drains, retry shortly"
        );
        ensure!(
            state.fence.is_none(),
            "turn admission is fenced for runtime replacement, retry after reconnect"
        );
        ensure!(!stop_path(session_id)?.try_exists()?, "Session is stopped");
        Ok(self.insert(&mut state, session_id, Participant::Admission))
    }

    pub(crate) fn new_turns_held(&self, session_id: &str) -> bool {
        self.lock().is_held_for(session_id)
    }

    pub(crate) fn rollout_hold(&self) -> Option<RolloutAdmissionHold> {
        self.lock().rollout_hold()
    }

    /// Whether a start for `session_id` must wait. A waiting session is
    /// remembered so the release re-triggers its queued work. The flag is true
    /// when `queued` prompts exceed what the session was last told about.
    pub(crate) fn defer_if_held(&self, session_id: &str, queued: usize) -> Option<bool> {
        self.lock().defer(session_id, queued)
    }

    /// Resolves once new turns may start for `session_id`.
    pub(crate) async fn wait_new_turns_open(&self, session_id: &str) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.new_turns_held(session_id) {
                return;
            }
            changed.await;
        }
    }

    /// Lift the hold early, for a replacement that has taken the fence: queued
    /// starts then meet the fence and fall back to durable storage.
    #[cfg(test)]
    pub(crate) fn release_new_turn_hold(&self) {
        self.end_hold(None);
    }

    fn release_hold(&self, token: u64) {
        self.end_hold(Some(token));
    }

    fn end_hold(&self, token: Option<u64>) {
        let Some(deferred) = self.lock().end_hold(token) else {
            return;
        };
        self.changed.notify_waiters();
        // Connections dispatch queued prompts when their session's turn is released.
        for session_id in deferred.into_keys() {
            crate::bus::Bus::global()
                .publish(crate::bus::BusEvent::RolloutAdmissionReleased(session_id));
        }
    }

    pub(crate) fn admissions_closed(&self) -> bool {
        self.lock().fence.is_some()
    }

    /// Admission of a new turn. Unlike `admit`, it refuses while a hold is active;
    /// starts that can wait are expected to have waited for the hold first.
    pub(crate) fn admit_turn(&self, session_id: &str) -> Result<AdmissionGuard> {
        self.admit_with(session_id, true)
    }

    /// Keep queue writes in stop's quiescence boundary. Unlike a new turn,
    /// writing deferred input is allowed during a runtime replacement fence,
    /// and explicit input is accepted while it waits to lift a Stop.
    pub(crate) fn admit_queue_delivery(&self, session_id: &str) -> Result<AdmissionGuard> {
        let mut state = self.lock();
        ensure!(
            state.resume_after_exit.contains(session_id) || !stop_path(session_id)?.try_exists()?,
            "Session is stopped"
        );
        Ok(self.insert(&mut state, session_id, Participant::Admission))
    }

    pub(crate) fn stop(&self, session_id: &str) -> Result<SessionStopGuard> {
        let path = stop_path(session_id)?;
        let mut state = self.lock();
        ensure!(
            !state.stopping.contains(&path),
            "Session is already stopping"
        );
        if !path.try_exists()? {
            // This independent marker cannot be overwritten by a turn saving
            // its transcript or by reload restoring an older swarm snapshot.
            crate::storage::write_json(&path, &session_id)?;
        }
        state.stopping.insert(path.clone());
        // A newer Stop outranks explicit input sent before it.
        state.resume_after_exit.remove(session_id);
        Ok(SessionStopGuard {
            registry: self.clone(),
            path,
        })
    }

    pub(crate) fn resume(&self, session_id: &str) -> Result<()> {
        let path = stop_path(session_id)?;
        let state = self.lock();
        if !path.try_exists()? {
            return Ok(());
        }
        ensure!(!state.stopping.contains(&path), "Session is still stopping");
        ensure!(
            !state
                .sessions
                .get(session_id)
                .is_some_and(|state| !state.participants.is_empty()),
            "Stopped turn has not finished yet"
        );
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Lift a Stop for input the user explicitly sent. While the stopped turn
    /// is still exiting, the Stop is lifted when its last participant releases,
    /// and `TurnReleased` then dispatches the queue. Returns whether the
    /// session was stopped.
    pub(crate) fn resume_after_exit(&self, session_id: &str) -> Result<bool> {
        let path = stop_path(session_id)?;
        let mut state = self.lock();
        if !path.try_exists()? {
            return Ok(false);
        }
        state.resume_after_exit.insert(session_id.to_owned());
        // An exited turn is lifted now; the caller dispatches the queue itself.
        state.lift_exited_resumes();
        Ok(true)
    }

    pub(crate) async fn wait_until_idle(&self, session_id: &str) {
        loop {
            let changed = self.changed.notified();
            if !self
                .lock()
                .sessions
                .get(session_id)
                .is_some_and(|state| !state.participants.is_empty())
            {
                return;
            }
            changed.await;
        }
    }

    /// Execution may already own admission. This also covers non-server turns.
    pub fn executing(&self, session_id: &str) -> AdmissionGuard {
        let mut state = self.lock();
        self.insert(&mut state, session_id, Participant::Execution)
    }

    pub fn in_tool_call(&self, session_id: &str, tool: &str, call: &str) -> AdmissionGuard {
        self.tool_participant(session_id, tool, call, false)
    }

    pub(crate) fn awaiting_tool(&self, session_id: &str, tool: &str, call: &str) -> AdmissionGuard {
        self.tool_participant(session_id, tool, call, true)
    }

    fn tool_participant(
        &self,
        session_id: &str,
        tool: &str,
        call: &str,
        foreground: bool,
    ) -> AdmissionGuard {
        let mut state = self.lock();
        self.insert(
            &mut state,
            session_id,
            Participant::Tool {
                name: tool.into(),
                call: call.into(),
                foreground,
            },
        )
    }

    pub(crate) fn rollout_wait(
        &self,
        session_id: &str,
        call: &str,
        rollout: &str,
    ) -> AdmissionGuard {
        let mut state = self.lock();
        self.insert(
            &mut state,
            session_id,
            Participant::RolloutWait {
                rollout: rollout.into(),
                call: call.into(),
            },
        )
    }

    fn insert(
        &self,
        state: &mut State,
        session_id: &str,
        participant: Participant,
    ) -> AdmissionGuard {
        let token = state.next();
        let session = state.sessions.entry(session_id.to_owned()).or_default();
        if session.participants.is_empty() {
            session.checkpoint_requested = false;
            session.checkpointed = false;
            session.checkpoint_error = None;
            session.started = Some(Instant::now());
        }
        session.participants.insert(token, participant);
        self.changed.notify_waiters();
        AdmissionGuard {
            registry: self.clone(),
            token: Some(token),
        }
    }

    pub(crate) fn park_ask(&self, session_id: &str, call: &str) -> AdmissionGuard {
        let mut state = self.lock();
        self.insert(
            &mut state,
            session_id,
            Participant::AskWait { call: call.into() },
        )
    }

    pub(crate) fn checkpointable_ask_calls(&self) -> Vec<(String, String)> {
        self.lock()
            .sessions
            .iter()
            .filter_map(|(session, activity)| {
                Some((session.clone(), activity.parked_ask_call()?.into()))
            })
            .collect()
    }

    /// Keep an answer from starting more work after a reviewed replacement has
    /// taken the fence. Reload can still cancel the enclosing ask future.
    pub(crate) async fn wait_for_ask<T>(
        &self,
        session_id: &str,
        call: &str,
        answer: impl std::future::Future<Output = T>,
    ) -> T {
        let mut parked = self.park_ask(session_id, call);
        let answer = answer.await;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut state = self.lock();
                if !state.parked_asks_fenced {
                    parked.release(&mut state);
                    return answer;
                }
            }
            changed.await;
        }
    }

    pub fn checkpoint_requested(&self, session_id: &str) {
        let mut state = self.lock();
        if let Some(session) = state.sessions.get_mut(session_id) {
            session.checkpoint_requested = true;
            session.checkpointed = false;
            session.checkpoint_error = None;
            state.next();
        }
        self.changed.notify_waiters();
    }

    /// Call when the checkpoint writer could not make the transcript durable, so
    /// the waiting replacement learns why now instead of at its timeout.
    pub fn checkpoint_failed(&self, session_id: &str, error: &str) {
        let mut state = self.lock();
        if let Some(session) = state.sessions.get_mut(session_id)
            && session.checkpoint_requested
        {
            session.checkpoint_error = Some(error.to_owned());
            state.next();
        }
        self.changed.notify_waiters();
    }

    /// Call only after the checkpoint writer reports successful durable saving.
    pub fn checkpointed(&self, session_id: &str) {
        let mut state = self.lock();
        if let Some(session) = state.sessions.get_mut(session_id)
            && session.checkpoint_requested
        {
            session.checkpointed = true;
            session.checkpoint_error = None;
            state.next();
        }
        self.changed.notify_waiters();
    }

    pub fn rename_session(&self, old: &str, new: &str) {
        if old == new {
            return;
        }
        let mut state = self.lock();
        if let Some(old) = state.sessions.remove(old) {
            let new = state.sessions.entry(new.to_owned()).or_default();
            new.participants.extend(old.participants);
            new.checkpoint_requested |= old.checkpoint_requested;
            new.checkpointed |= old.checkpointed;
            new.started = [new.started, old.started].into_iter().flatten().min();
            state.next();
        }
        self.changed.notify_waiters();
    }

    /// Forced reload closes admission even when interruption is required.
    pub fn close_admission(&self) -> Result<AdmissionFence> {
        self.fence(FencePolicy::Any, RolloutExemption::default())
    }

    /// Idle replacement must prove quiescence while atomically closing admission.
    pub fn try_quiescent(&self) -> Result<AdmissionFence> {
        self.fence(FencePolicy::Idle, RolloutExemption::default())
    }

    /// Turns must finish or park before exec. Closing the final fence and
    /// adopting the existing queue hold are atomic with the eligibility check.
    pub(crate) async fn wait_for_rollout_window(
        &self,
        rollout: &str,
        initiator: Option<&str>,
        force: bool,
        cancellable: bool,
        deadline: tokio::time::Instant,
    ) -> Result<RolloutWindow> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(window) =
                self.try_rollout_window(rollout, initiator, force, cancellable, deadline)?
            {
                return Ok(window);
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .map_err(|_| anyhow::anyhow!("no checkpointable rollout window before deadline"))?;
        }
    }

    fn try_rollout_window(
        &self,
        rollout: &str,
        initiator: Option<&str>,
        force: bool,
        cancellable: bool,
        deadline: tokio::time::Instant,
    ) -> Result<Option<RolloutWindow>> {
        let mut state = self.lock();
        let now = tokio::time::Instant::now();
        ensure!(
            now < deadline,
            "no checkpointable rollout window before deadline"
        );
        if state.fence.is_some() || !state.rollout_hold_available() {
            return Ok(None);
        }
        let snapshot = state.snapshot();
        let exempt = RolloutExemption {
            rollout: Some(rollout),
            initiator,
        };
        if !force && snapshot.drain_blockers(exempt).next().is_some() {
            return Ok(None);
        }
        // Invariant: the reload task must abort preparation (and drop this
        // fence and hold) or start exec by this deadline, never the drain deadline.
        let deadline = deadline.min(now + ROLLOUT_HOLD_LIMIT);
        let deadline_unix_ms = crate::durable_state::now_unix_ms()
            .saturating_add(u64::try_from((deadline - now).as_millis()).unwrap_or(u64::MAX));
        let blockers = snapshot
            .sessions
            .into_iter()
            .filter(|session| session.is_busy() && !exempt.exempts(session))
            .map(|session| RolloutBlocker {
                session_id: session.session_id,
                turn_age_secs: session.turn_age_secs,
            })
            .collect();
        let hold = RolloutAdmissionHold {
            rollout_id: rollout.into(),
            phase: RolloutHoldPhase::Checkpointing,
            blockers,
            deadline_unix_ms,
            cancellable,
        };
        let (token, owns_hold) = state.checkpoint_hold(hold)?;
        state.fence = Some(token);
        state.parked_asks_fenced = !force;
        Ok(Some(RolloutWindow {
            deadline,
            _fence: AdmissionFence {
                registry: self.clone(),
                token,
            },
            _hold: owns_hold.then(|| NewTurnHold {
                registry: self.clone(),
                token,
            }),
        }))
    }

    fn fence(&self, policy: FencePolicy, exempt: RolloutExemption<'_>) -> Result<AdmissionFence> {
        let mut state = self.lock();
        ensure!(state.fence.is_none(), "turn admission already fenced");
        if policy != FencePolicy::Any {
            let snapshot = state.snapshot();
            let busy = match policy {
                FencePolicy::Any => unreachable!(),
                FencePolicy::Idle => snapshot.busy_sessions(),
                FencePolicy::Checkpointable => snapshot
                    .drain_blockers(exempt)
                    .map(|s| s.session_id.clone())
                    .collect(),
            };
            ensure!(busy.is_empty(), "turns are active: {}", busy.join(", "));
        }
        let token = state.next();
        state.fence = Some(token);
        state.parked_asks_fenced = policy == FencePolicy::Checkpointable;
        Ok(AdmissionFence {
            registry: self.clone(),
            token,
        })
    }

    /// Uses lifecycle notifications, not roster transitions. Timeouts carry all
    /// unfinished sessions and reasons, including participants with no sender.
    pub async fn wait_for_checkpoints(
        &self,
        sessions: &[String],
        timeout: Duration,
    ) -> Vec<SessionActivity> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let snapshot = self.snapshot();
            let mut unfinished: Vec<_> = sessions
                .iter()
                .filter_map(|id| match snapshot.session(id) {
                    Some(session) if session.checkpoint_pending => Some(session.clone()),
                    Some(_) => None,
                    None => Some(SessionActivity {
                        session_id: id.clone(),
                        phase: TurnPhase::CheckpointRequested,
                        reason: "checkpoint participant missing from lifecycle snapshot".into(),
                        active: false,
                        checkpoint_pending: true,
                        waiting_rollout: None,
                        turn_age_secs: None,
                        checkpoint_error: None,
                    }),
                })
                .collect();
            unfinished.sort_by(|a, b| a.session_id.cmp(&b.session_id));
            if unfinished.is_empty() {
                return unfinished;
            }
            // A failed save will not recover by waiting.
            if unfinished
                .iter()
                .any(|session| session.checkpoint_error.is_some())
                || tokio::time::Instant::now() >= deadline
            {
                return unfinished;
            }
            // Re-snapshot even at timeout so an acknowledgement racing the
            // deadline is not reported using a stale unfinished list.
            let _deadline_reached = tokio::time::timeout_at(deadline, notified).await;
        }
    }
}

const ROLLOUT_HOLD_LIMIT: Duration = Duration::from_secs(30);

pub(crate) struct RolloutWindow {
    pub deadline: tokio::time::Instant,
    // Drop the fence before notifying the held queues.
    _fence: AdmissionFence,
    _hold: Option<NewTurnHold>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FencePolicy {
    Any,
    Idle,
    Checkpointable,
}

fn stop_path(session_id: &str) -> Result<std::path::PathBuf> {
    use sha2::{Digest, Sha256};
    let key = Sha256::digest(session_id.as_bytes());
    Ok(crate::storage::jcode_dir()?
        .join("stopped-sessions")
        .join(format!("{key:x}.json")))
}

pub(crate) fn session_is_stopped(session_id: &str) -> bool {
    stop_path(session_id)
        .and_then(|path| Ok(path.try_exists()?))
        .unwrap_or(true)
}

pub(crate) struct SessionStopGuard {
    registry: ActivityRegistry,
    path: std::path::PathBuf,
}

impl Drop for SessionStopGuard {
    fn drop(&mut self) {
        let lifted = {
            let mut state = self.registry.lock();
            state.stopping.remove(&self.path);
            state.lift_exited_resumes()
        };
        for session_id in lifted {
            crate::bus::Bus::global().publish(crate::bus::BusEvent::TurnReleased(session_id));
        }
    }
}

/// Lifecycle ownership survives execution, cleanup and queued publication.
#[must_use]
pub struct AdmissionGuard {
    registry: ActivityRegistry,
    token: Option<u64>,
}

impl AdmissionGuard {
    fn release(&mut self, state: &mut State) {
        let Some(token) = self.token.take() else {
            return;
        };
        let mut changed = false;
        for session in state.sessions.values_mut() {
            changed |= session.participants.remove(&token).is_some();
            if session.participants.is_empty() {
                session.started = None;
            }
        }
        if changed {
            state.next();
        }
        self.registry.changed.notify_waiters();
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        if self.token.is_some() {
            let registry = self.registry.clone();
            let lifted = {
                let mut state = registry.lock();
                self.release(&mut state);
                state.lift_exited_resumes()
            };
            // Lifting a Stop is a release of its own: the queue may now start.
            for session_id in lifted {
                crate::bus::Bus::global().publish(crate::bus::BusEvent::TurnReleased(session_id));
            }
        }
    }
}

/// Owns the current request until exec or deferral. Dropping it releases the
/// original futures rather than starting replacement turns in the old image.
pub(crate) struct BoundaryDrain {
    registry: ActivityRegistry,
    token: u64,
    _hold: NewTurnHold,
}

impl BoundaryDrain {
    pub(crate) fn parked_turns(&self) -> BTreeMap<String, Vec<String>> {
        self.registry.lock().parked_turns(self.token)
    }
}

impl Drop for BoundaryDrain {
    fn drop(&mut self) {
        if self.registry.lock().end_boundary(self.token) {
            self.registry.changed.notify_waiters();
        }
    }
}

/// Pauses new turns while alive; dropping it releases them.
#[must_use]
pub struct NewTurnHold {
    registry: ActivityRegistry,
    token: u64,
}

impl Drop for NewTurnHold {
    fn drop(&mut self) {
        self.registry.release_hold(self.token);
    }
}

/// Keep alive through capture and exec, or release when replacement is deferred.
#[must_use]
pub struct AdmissionFence {
    registry: ActivityRegistry,
    token: u64,
}

impl AdmissionFence {
    pub fn snapshot(&self) -> ActivitySnapshot {
        self.registry.snapshot()
    }

    pub fn ensure_quiescent(&self) -> Result<()> {
        self.while_quiescent(|| Ok(()))
    }

    /// No logging, publication or lifecycle mutation may run inside this final
    /// synchronous fence. New participants cannot appear between proof and exec.
    pub fn while_quiescent<T>(&self, operation: impl FnOnce() -> Result<T>) -> Result<T> {
        let state = self.registry.lock();
        ensure!(
            state.fence == Some(self.token),
            "turn admission fence was lost"
        );
        let busy = state.snapshot().busy_sessions();
        ensure!(
            busy.is_empty(),
            "turns became active before exec: {}",
            busy.join(", ")
        );
        let result = operation();
        drop(state);
        result
    }
}

impl Drop for AdmissionFence {
    fn drop(&mut self) {
        let mut state = self.registry.lock();
        if state.fence == Some(self.token) {
            state.fence = None;
            state.parked_asks_fenced = false;
            for session in state.sessions.values_mut() {
                session.checkpoint_requested = false;
                session.checkpointed = false;
                session.checkpoint_error = None;
            }
            state.next();
        }
        self.registry.changed.notify_waiters();
    }
}

#[cfg(test)]
#[path = "turn_activity_tests.rs"]
mod tests;
