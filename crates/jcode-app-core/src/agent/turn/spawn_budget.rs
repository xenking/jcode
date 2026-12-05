use crate::session::Session;
use crate::turn_cancel_registry::{self, TurnInterruptionReason};
use anyhow::{Context, Result, bail};
use jcode_provider_core::request_scope::{ReplayGate, ReplayVerdicts};
use jcode_session_types::{SpawnLimitKind as Limit, SpawnLimits, SpawnUsage};
use std::time::Duration;
use tokio_util::task::AbortOnDropHandle;

const CLOSING_REQUESTS: u64 = 5;
const RUNTIME_CLOSING_GRACE: Duration = Duration::from_secs(5);

struct LegacyRuntime {
    limit: u64,
    _watchdog: AbortOnDropHandle<()>,
}

impl LegacyRuntime {
    fn new(session: &Session, limit: u64) -> Self {
        let session_id = session.id().to_owned();
        let wait = Duration::from_secs(at_finish(limit).saturating_sub(age_secs(session)));
        let watchdog = tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            turn_cancel_registry::request_finish(&session_id, &Limit::Runtime.to_string());
            tokio::time::sleep(RUNTIME_CLOSING_GRACE).await;
            turn_cancel_registry::mark_interruption(&session_id, TurnInterruptionReason::Cancel);
            for signal in turn_cancel_registry::active_turn_signals(&session_id) {
                signal.fire();
            }
        });
        Self {
            limit,
            _watchdog: AbortOnDropHandle::new(watchdog),
        }
    }
}

#[derive(Default)]
pub(super) struct WorkerBudget {
    noticed: Option<Limit>,
    closing: Option<(Limit, u64)>,
    legacy_runtime: Option<LegacyRuntime>,
    /// How the current dispatch answers its provider's replay requests.
    replay_verdicts: Option<ReplayVerdicts>,
}

/// The provider request policy for one dispatch.
pub(super) struct WorkerRequest {
    pinned: bool,
    replay_gate: Option<ReplayGate>,
}

impl WorkerRequest {
    pub(super) async fn run<F: std::future::Future>(self, request: F) -> F::Output {
        jcode_provider_core::request_scope::with_replay_gate(
            self.replay_gate,
            jcode_provider_core::with_pinned_worker_request(self.pinned, request),
        )
        .await
    }
}

impl WorkerBudget {
    pub(super) fn for_turn(session: &Session) -> Result<Self> {
        let mut budget = Self::default();
        if let Some(limit) = session
            .spawn_grant()
            .and_then(|grant| grant.limits.runtime_secs)
            && jcode_base::worker_budget::effective_limits(session.id())?.is_none()
        {
            budget.legacy_runtime = Some(LegacyRuntime::new(session, limit));
        }
        Ok(budget)
    }

    /// A swarm worker's model and effort are pinned. A budgeted worker's
    /// provider must ask before it replays a request that failed mid-stream.
    pub(super) fn request_scope(&mut self, session: &Session) -> WorkerRequest {
        let (gate, verdicts) = jcode_provider_core::request_scope::replay_gate();
        let budgeted = session.spawn_grant().is_some();
        self.replay_verdicts = budgeted.then_some(verdicts);
        WorkerRequest {
            pinned: session.is_swarm_worker(),
            replay_gate: budgeted.then_some(gate),
        }
    }

    /// A provider replay is another billable request: it passes the same
    /// admission and reservation as a new round before the provider sends it.
    pub(super) fn admit_replay(
        &mut self,
        session: &mut Session,
        estimated_tokens: u64,
    ) -> Result<()> {
        let admitted = self
            .before_round(session)
            .and_then(|_| reserve_request(session, estimated_tokens));
        if let Some(verdicts) = &self.replay_verdicts {
            let _ = verdicts.send(admitted.is_ok());
        }
        admitted
    }

    pub(super) fn before_round(&mut self, session: &mut Session) -> Result<Option<String>> {
        let Some(limits) = session.spawn_grant().map(|grant| grant.limits) else {
            return if session.is_swarm_worker() {
                jcode_base::worker_budget::take_warning(session.id())
            } else {
                Ok(None)
            };
        };
        session.settle_interrupted_spawn_attempts()?;
        let usage = session.spawn_usage();
        // Unknown cost fails closed in every state, the closing window included.
        if usage.unknown_cost_attempts > 0 && limits.cost_usd_milli.is_some() {
            session.stop_spawn_budget(Limit::Cost)?;
            bail!("{} (previous attempt has unknown cost)", Limit::Cost);
        }
        if let Some((reason, started_at)) = self.closing {
            if usage.requests.saturating_sub(started_at) >= CLOSING_REQUESTS {
                turn_cancel_registry::mark_interruption(
                    session.id(),
                    TurnInterruptionReason::Cancel,
                );
                for signal in turn_cancel_registry::active_turn_signals(session.id()) {
                    signal.fire();
                }
                bail!(reason);
            }
            return Ok(None);
        }
        if let Some(reason) = usage
            .stopped_by
            .filter(|reason| *reason != Limit::Runtime || self.legacy_runtime.is_some())
        {
            bail!(reason);
        }
        let runtime = self
            .legacy_runtime
            .as_ref()
            .map(|legacy| (age_secs(session), legacy.limit));
        let checks = measurements(limits, usage, runtime);
        if let Some((reason, _, max)) = checks
            .iter()
            .flatten()
            .find(|(_, used, max)| *used >= at_finish(*max))
        {
            session.stop_spawn_budget(*reason)?;
            // A zero limit granted no request, so there is no work to close.
            if *max == 0 {
                bail!(*reason);
            }
            self.closing = Some((*reason, usage.requests));
            turn_cancel_registry::request_finish(session.id(), &reason.to_string());
            return Ok(None);
        }
        if let Some((reason, _, _)) = checks
            .into_iter()
            .flatten()
            .find(|(_, used, max)| used >= max)
            && self.noticed != Some(reason)
        {
            self.noticed = Some(reason);
            return Ok(Some(format!(
                "<system-reminder>Worker budget reached ({reason}). Finish your work and report what remains.</system-reminder>"
            )));
        }
        jcode_base::worker_budget::take_warning(session.id())
    }

    pub(super) fn runtime_ended(&self, session: &mut Session) -> Result<()> {
        if let Some(legacy) = &self.legacy_runtime
            && age_secs(session) >= at_finish(legacy.limit)
        {
            session.stop_spawn_budget(Limit::Runtime)?;
        }
        Ok(())
    }
}

fn age_secs(session: &Session) -> u64 {
    chrono::Utc::now()
        .signed_duration_since(session.created_at())
        .num_seconds()
        .max(0)
        .unsigned_abs()
}

fn at_finish(limit: u64) -> u64 {
    limit.saturating_add(limit.div_ceil(2))
}

fn measurements(
    limits: SpawnLimits,
    usage: SpawnUsage,
    legacy_runtime: Option<(u64, u64)>,
) -> [Option<(Limit, u64, u64)>; 3] {
    [
        limits
            .requests
            .map(|max| (Limit::Requests, usage.requests, u64::from(max))),
        legacy_runtime.map(|(age, max)| (Limit::Runtime, age, max)),
        limits.cost_usd_milli.map(|max| {
            (
                Limit::Cost,
                usage.known_cost_usd_micros,
                max.saturating_mul(1000),
            )
        }),
    ]
}

pub(super) fn reserve_request(session: &mut Session, estimated_prompt_tokens: u64) -> Result<()> {
    let Some(grant) = session.spawn_grant() else {
        return Ok(());
    };
    if grant
        .limits
        .context_tokens
        .is_some_and(|cap| estimated_prompt_tokens > cap)
    {
        session.stop_spawn_budget(Limit::Context)?;
        bail!(Limit::Context);
    }
    session
        .reserve_spawn_request()
        .context("could not persist worker request reservation")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_budget_measures_each_limit_in_its_own_units() {
        let limits = SpawnLimits {
            requests: Some(3),
            runtime_secs: Some(10),
            cost_usd_milli: Some(7),
            ..Default::default()
        };
        let usage = SpawnUsage {
            requests: 2,
            known_cost_usd_micros: 500,
            ..Default::default()
        };
        assert_eq!(
            measurements(limits, usage, Some((4, 10))),
            [
                Some((Limit::Requests, 2, 3)),
                Some((Limit::Runtime, 4, 10)),
                Some((Limit::Cost, 500, 7000))
            ]
        );
        assert_eq!(measurements(limits, usage, None)[1], None);
        assert_eq!(at_finish(3), 5);
        assert_eq!(at_finish(u64::MAX), u64::MAX);
    }
}
