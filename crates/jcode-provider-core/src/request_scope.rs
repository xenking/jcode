//! Request-scoped settings a provider's stream task needs but cannot inherit.
//!
//! Callers set them with task-locals around `Provider::complete*`. Providers run
//! their retry loop in a spawned task, which does not inherit task-locals, so
//! they capture a [`RequestScope`] where the request is built and run the task
//! inside it.

use anyhow::Result;
use jcode_message_types::{PersistentBudgets, StreamEvent};
use std::future::Future;
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};

tokio::task_local! {
    static ACCOUNT_LIMITS_FAIL_FAST: ();
    static REPLAY_GATE: ReplayGate;
    static PERSISTENT_BUDGETS: PersistentBudgets;
}

pub async fn with_persistent_budgets<F: Future>(
    budgets: PersistentBudgets,
    request: F,
) -> F::Output {
    PERSISTENT_BUDGETS.scope(budgets, request).await
}

pub fn persistent_budgets() -> PersistentBudgets {
    PERSISTENT_BUDGETS
        .try_with(Clone::clone)
        .unwrap_or_else(|_| PersistentBudgets::default())
}

/// Run a provider request that must surface an account limit (rate limit or
/// usage exhaustion) on its first occurrence. The routing service sets this
/// when another eligible account can take the turn, so retrying the limited
/// one only burns time. Transient 5xx and network retries are unaffected.
pub async fn with_account_limit_fail_fast<F: Future>(fail_fast: bool, request: F) -> F::Output {
    if fail_fast {
        ACCOUNT_LIMITS_FAIL_FAST.scope((), request).await
    } else {
        request.await
    }
}

/// Whether the request being built runs under [`with_account_limit_fail_fast`].
pub fn account_limit_fail_fast() -> bool {
    ACCOUNT_LIMITS_FAIL_FAST.try_with(|_| ()).is_ok()
}

/// The provider's side of a replay admission. A funded executor requires a
/// verdict even if the failed request returned no output.
#[derive(Clone)]
pub struct ReplayGate {
    verdicts: Arc<Mutex<mpsc::UnboundedReceiver<bool>>>,
    every_attempt: bool,
}

/// The owner's side: one verdict per `RetryRollback` it receives.
pub type ReplayVerdicts = mpsc::UnboundedSender<bool>;

pub fn replay_gate() -> (ReplayGate, ReplayVerdicts) {
    new_replay_gate(false)
}

pub fn replay_gate_for_every_attempt() -> (ReplayGate, ReplayVerdicts) {
    new_replay_gate(true)
}

fn new_replay_gate(every_attempt: bool) -> (ReplayGate, ReplayVerdicts) {
    let (verdicts, gate) = mpsc::unbounded_channel();
    (
        ReplayGate {
            verdicts: Arc::new(Mutex::new(gate)),
            every_attempt,
        },
        verdicts,
    )
}

pub fn retry_requires_replay(saw_output: bool) -> bool {
    saw_output
        || REPLAY_GATE
            .try_with(|gate| gate.every_attempt)
            .is_ok_and(|required| required)
}

/// Run a provider request whose replays the owner admits through `gate`.
pub async fn with_replay_gate<F: Future>(gate: Option<ReplayGate>, request: F) -> F::Output {
    match gate {
        Some(gate) => REPLAY_GATE.scope(gate, request).await,
        None => request.await,
    }
}

/// What a provider's stream task inherits from the request that spawned it.
#[derive(Clone, Default)]
pub struct RequestScope {
    fail_fast: bool,
    replay_gate: Option<ReplayGate>,
    persistent_budgets: PersistentBudgets,
}

impl RequestScope {
    /// Read where the request is built, in the caller's task.
    pub fn capture() -> Self {
        Self {
            fail_fast: account_limit_fail_fast(),
            persistent_budgets: persistent_budgets(),
            replay_gate: REPLAY_GATE.try_with(Clone::clone).ok(),
        }
    }

    /// Run the provider's stream task with the captured settings in effect.
    pub async fn run<F: Future>(self, task: F) -> F::Output {
        with_replay_gate(
            self.replay_gate,
            with_persistent_budgets(
                self.persistent_budgets,
                with_account_limit_fail_fast(self.fail_fast, task),
            ),
        )
        .await
    }
}

/// Before replaying a request whose failed attempt already streamed output: roll
/// that output back on the consumer, then wait for the owner to admit the replay.
/// False means the replay must not be sent. Without a gate in scope the replay is
/// admitted, as before.
pub async fn roll_back_for_replay(
    tx: &mpsc::Sender<Result<StreamEvent>>,
    attempt: u32,
    max: u32,
) -> bool {
    if tx
        .send(Ok(StreamEvent::RetryRollback { attempt, max }))
        .await
        .is_err()
    {
        return false;
    }
    let Ok(gate) = REPLAY_GATE.try_with(Clone::clone) else {
        return true;
    };
    let mut verdicts = gate.verdicts.lock().await;
    tokio::select! {
        biased;
        verdict = verdicts.recv() => verdict.unwrap_or(false),
        _ = tx.closed() => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn federation_budget_gates_retry_with_no_stream_output() {
        let (funded, _) = replay_gate_for_every_attempt();
        let (local, _) = replay_gate();
        for (gate, expected) in [(None, false), (Some(local), false), (Some(funded), true)] {
            let scope = with_replay_gate(gate, async { RequestScope::capture() }).await;
            let starts_without_admission = tokio::spawn(scope.run(async {
                assert!(retry_requires_replay(true));
                !retry_requires_replay(false)
            }))
            .await
            .unwrap();
            assert_eq!(starts_without_admission, !expected);
        }
    }

    /// Spawn a provider stream task under `scope`, roll back once, and answer
    /// with `verdict` (`None` leaves the owner silent). Returns whether the
    /// consumer saw the rollback and whether the replay was admitted.
    async fn replay(scope: RequestScope, verdicts: Option<(ReplayVerdicts, bool)>) -> (bool, bool) {
        let (tx, mut rx) = mpsc::channel(4);
        let task = tokio::spawn(scope.run(async move { roll_back_for_replay(&tx, 2, 3).await }));
        let rolled_back = matches!(
            rx.recv().await,
            Some(Ok(StreamEvent::RetryRollback { attempt: 2, max: 3 }))
        );
        if let Some((verdicts, verdict)) = verdicts {
            verdicts.send(verdict).unwrap();
        }
        (rolled_back, task.await.unwrap())
    }

    fn gated(gate: ReplayGate) -> RequestScope {
        RequestScope {
            replay_gate: Some(gate),
            ..RequestScope::default()
        }
    }

    #[tokio::test]
    async fn a_replay_waits_for_the_owner_and_obeys_its_verdict() {
        assert_eq!(replay(RequestScope::default(), None).await, (true, true));
        for verdict in [true, false] {
            let (gate, verdicts) = replay_gate();
            assert_eq!(
                replay(gated(gate), Some((verdicts, verdict))).await,
                (true, verdict)
            );
        }
        let (gate, verdicts) = replay_gate();
        drop(verdicts);
        assert_eq!(replay(gated(gate), None).await, (true, false));
    }

    #[tokio::test]
    async fn a_captured_scope_carries_the_gate_into_a_spawned_task() {
        let (gate, _verdicts) = replay_gate();
        let scope = with_replay_gate(Some(gate), async { RequestScope::capture() }).await;
        assert!(scope.replay_gate.is_some());
        assert!(RequestScope::capture().replay_gate.is_none());
    }
}
