//! Runtime-local ownership protects acceptance, execution and publication.
use super::InterruptSignal;
use crate::protocol::{MAX_COMM_SUMMARY_TOOL_CALLS, ToolCallSummary, TurnIdentity};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use tokio::sync::{Mutex, OwnedMutexGuard, mpsc};

#[derive(Default)]
struct TurnState {
    latest: u64,
    active: Option<TurnIdentity>,
    text_snapshots: Option<mpsc::Sender<String>>,
}

#[derive(Clone)]
pub(crate) struct RecentToolCalls {
    session_id: String,
    pub(crate) captured_at_secs: u64,
    pub(crate) calls: Vec<ToolCallSummary>,
}

/// Read-only runtime snapshots, available while the Agent is locked.
#[derive(Clone)]
pub(crate) struct TurnObserver {
    generation: Arc<str>,
    state: Arc<StdMutex<TurnState>>,
    recent_tool_calls: Arc<StdMutex<Option<Arc<RecentToolCalls>>>>,
}

impl TurnObserver {
    pub(crate) fn recent_tool_calls(&self, session_id: &str) -> Option<Arc<RecentToolCalls>> {
        self.recent_tool_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|snapshot| snapshot.session_id == session_id)
            .cloned()
    }

    pub(crate) fn runtime_generation(&self) -> &str {
        &self.generation
    }

    pub(crate) async fn request_text_snapshot(&self, connection_id: &str) {
        let requests = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .text_snapshots
            .clone();
        if let Some(requests) = requests
            && requests.send(connection_id.to_owned()).await.is_err()
        {
            crate::logging::debug("Turn ended before accepting a text snapshot request");
        }
    }

    pub(crate) fn snapshot(&self) -> (u64, Option<TurnIdentity>) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.latest, state.active.clone())
    }

    #[cfg(test)]
    pub(crate) fn active(&self) -> Option<TurnIdentity> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn latest_turn_id(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .latest
    }
}

pub(super) struct TurnOwnership {
    gate: Arc<Mutex<()>>,
    observer: TurnObserver,
}

impl Default for TurnOwnership {
    fn default() -> Self {
        Self {
            gate: Arc::new(Mutex::new(())),
            observer: TurnObserver {
                generation: uuid::Uuid::new_v4().to_string().into(),
                state: Arc::new(StdMutex::new(TurnState::default())),
                recent_tool_calls: Default::default(),
            },
        }
    }
}

struct Reservation {
    activity: Option<crate::turn_activity::AdmissionGuard>,
    guard: Option<OwnedMutexGuard<()>>,
    observer: TurnObserver,
    identity: TurnIdentity,
    session_id: String,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        {
            let mut state = self
                .observer
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.active.as_ref() == Some(&self.identity) {
                state.active = None;
                state.text_snapshots = None;
            }
        }
        // Open the gate before announcing it: a listener that reacts by
        // claiming the next turn must not find this one still holding it.
        drop(self.guard.take());
        drop(self.activity.take());
        crate::bus::Bus::global().publish(crate::bus::BusEvent::TurnReleased(std::mem::take(
            &mut self.session_id,
        )));
    }
}

/// Exclusive bookkeeping capability, deliberately not an execution capability.
pub(crate) struct RuntimeMutationLease {
    _guard: OwnedMutexGuard<()>,
}

/// Non-cloneable execution capability for exactly one runtime and turn.
pub(crate) struct TurnLease {
    pub(super) hosted: Option<crate::serverless_client::continuity::Permit>,
    interrupt_baseline: OnceLock<InterruptBaseline>,
    pub(crate) swarm_nudge: super::interrupts::SwarmNudge,
    reservation: Arc<Reservation>,
}

struct InterruptBaseline {
    epoch: u64,
    pending: bool,
}

/// A queue may outlive an aborted producer, but must drain before handoff.
pub(crate) struct TurnPublicationPin {
    _reservation: Arc<Reservation>,
}

impl std::fmt::Debug for TurnPublicationPin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TurnPublicationPin")
            .field(&self._reservation.identity)
            .finish()
    }
}

impl TurnLease {
    pub(crate) fn identity(&self) -> &TurnIdentity {
        &self.reservation.identity
    }

    /// The first stream establishes the baseline for retries and follow-ups.
    /// ActiveTurnGuard clears the flag on exit, but not the fire epoch. A stop
    /// already pending on entry also belongs to this lease, not the next one.
    pub(crate) fn was_interrupted(&self, signal: &InterruptSignal) -> bool {
        let start = self.interrupt_baseline.get_or_init(|| InterruptBaseline {
            epoch: signal.epoch(),
            pending: signal.is_set(),
        });
        start.pending || signal.is_set() || signal.epoch() != start.epoch
    }

    pub(crate) fn text_snapshot_requests(&self) -> mpsc::Receiver<String> {
        let (requests, receiver) = mpsc::channel(16);
        self.reservation
            .observer
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .text_snapshots = Some(requests);
        receiver
    }

    pub(crate) fn publication_pin(&self) -> TurnPublicationPin {
        TurnPublicationPin {
            _reservation: Arc::clone(&self.reservation),
        }
    }
}

impl TurnOwnership {
    pub(super) fn replace_tool_call_snapshot(&self, session_id: &str, calls: Vec<ToolCallSummary>) {
        let snapshot = Arc::new(RecentToolCalls {
            session_id: session_id.to_owned(),
            captured_at_secs: chrono::Utc::now().timestamp().max(0) as u64,
            calls,
        });
        *self
            .observer
            .recent_tool_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(snapshot);
    }

    pub(super) fn append_tool_call_snapshot(&self, session_id: &str, calls: Vec<ToolCallSummary>) {
        if calls.is_empty() {
            return;
        }
        let mut slot = self
            .observer
            .recent_tool_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(snapshot) = slot
            .as_mut()
            .filter(|snapshot| snapshot.session_id == session_id)
        else {
            return;
        };
        let snapshot = Arc::make_mut(snapshot);
        let excess =
            (snapshot.calls.len() + calls.len()).saturating_sub(MAX_COMM_SUMMARY_TOOL_CALLS);
        snapshot.calls.drain(..excess);
        snapshot.calls.extend(calls);
        snapshot.captured_at_secs = chrono::Utc::now().timestamp().max(0) as u64;
    }

    pub(super) fn observer(&self) -> TurnObserver {
        self.observer.clone()
    }

    pub(super) fn claim_mutation(&self) -> anyhow::Result<RuntimeMutationLease> {
        Ok(RuntimeMutationLease {
            _guard: Arc::clone(&self.gate)
                .try_lock_owned()
                .map_err(|_| anyhow::anyhow!("Already processing a message"))?,
        })
    }

    pub(super) fn claim(&self, session_id: &str) -> anyhow::Result<TurnLease> {
        let guard = Arc::clone(&self.gate)
            .try_lock_owned()
            .map_err(|_| anyhow::anyhow!("Already processing a message"))?;
        let mut state = self
            .observer
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = state
            .latest
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("Turn identity exhausted"))?;
        let activity = crate::turn_activity::global().admit_turn(session_id)?;
        state.latest = next;
        let identity = TurnIdentity {
            runtime_generation: self.observer.runtime_generation().to_owned(),
            turn_id: state.latest,
        };
        state.active = Some(identity.clone());
        Ok(TurnLease {
            hosted: None,
            interrupt_baseline: OnceLock::new(),
            swarm_nudge: Default::default(),
            reservation: Arc::new(Reservation {
                activity: Some(activity),
                guard: Some(guard),
                observer: self.observer.clone(),
                identity,
                session_id: session_id.to_owned(),
            }),
        })
    }

    pub(super) fn validate(&self, lease: &TurnLease) -> anyhow::Result<()> {
        anyhow::ensure!(
            lease
                .reservation
                .guard
                .as_ref()
                .is_some_and(|guard| Arc::ptr_eq(&self.gate, OwnedMutexGuard::mutex(guard))),
            "Turn reservation belongs to another runtime"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/turn_ownership_gateway_tests.rs"]
mod gateway_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ownership_is_exclusive_runtime_local_and_released_on_drop() {
        let runtime = TurnOwnership::default();
        let other = TurnOwnership::default();
        let observer = runtime.observer();
        let lease = runtime.claim("turn-ownership-tests").unwrap();
        let first = lease.identity().clone();
        assert_eq!(observer.active(), Some(first.clone()));
        assert!(runtime.claim("turn-ownership-tests").is_err());
        assert!(runtime.validate(&lease).is_ok());
        assert!(other.validate(&lease).is_err());
        let independent = other.claim("turn-ownership-tests").unwrap();
        assert_ne!(
            first.runtime_generation,
            independent.identity().runtime_generation
        );
        drop(lease);
        assert!(observer.active().is_none());
        let next = runtime.claim("turn-ownership-tests").unwrap();
        assert!(next.identity().turn_id > first.turn_id);
        assert_eq!(observer.latest_turn_id(), next.identity().turn_id);
        assert!(other.claim("turn-ownership-tests").is_err());
        drop(independent);
    }

    #[test]
    fn stop_pending_at_stream_start_stays_with_that_lease() {
        let runtime = TurnOwnership::default();
        let signal = InterruptSignal::new();
        let lease = runtime.claim("turn-ownership-stop-baseline").unwrap();
        signal.fire();
        assert!(lease.was_interrupted(&signal));
        signal.reset();
        assert!(lease.was_interrupted(&signal));
        drop(lease);
        assert!(
            !runtime
                .claim("turn-ownership-stop-baseline")
                .unwrap()
                .was_interrupted(&signal)
        );
    }

    #[test]
    fn mutation_excludes_execution_without_publishing_phantom_turn() {
        let runtime = TurnOwnership::default();
        let observer = runtime.observer();
        let mutation = runtime.claim_mutation().unwrap();
        assert!(runtime.claim("turn-ownership-tests").is_err());
        assert!(runtime.claim_mutation().is_err());
        assert_eq!(observer.snapshot(), (0, None));
        drop(mutation);
        let turn = runtime.claim("turn-ownership-tests").unwrap();
        assert_eq!(turn.identity().turn_id, 1);
        assert!(runtime.claim_mutation().is_err());
        drop(turn);
        let mutation = runtime.claim_mutation().unwrap();
        assert_eq!(observer.snapshot(), (1, None));
        drop(mutation);
        assert_eq!(
            runtime
                .claim("turn-ownership-tests")
                .unwrap()
                .identity()
                .turn_id,
            2
        );
    }

    #[tokio::test]
    async fn task_abort_releases_reservation() {
        let runtime = TurnOwnership::default();
        let lease = runtime.claim("turn-ownership-tests").unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _lease = lease;
            ready_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        ready_rx.await.unwrap();
        assert!(runtime.claim("turn-ownership-tests").is_err());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(runtime.claim("turn-ownership-tests").is_ok());
    }
}
