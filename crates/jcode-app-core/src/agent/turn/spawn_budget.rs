use crate::session::Session;
use crate::turn_cancel_registry::{self, ActiveTurnGuard, StopIntent, TurnInterruptionReason};
use anyhow::{Context, Result, bail};
use jcode_base::worker_budget::{self, ProviderRequest};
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

pub(super) struct WorkerBudget<'turn> {
    cancel: &'turn ActiveTurnGuard,
    noticed: Option<Limit>,
    closing: Option<(Limit, u64)>,
    legacy_runtime: Option<LegacyRuntime>,
    native_requests: bool,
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

impl<'turn> WorkerBudget<'turn> {
    pub(super) fn for_turn(session: &Session, cancel: &'turn ActiveTurnGuard) -> Result<Self> {
        let mut budget = Self {
            cancel,
            noticed: None,
            closing: None,
            legacy_runtime: None,
            native_requests: false,
            replay_verdicts: None,
        };
        if let Some(limits) = session.spawn_limits()
            && (limits.requests.is_some() || limits.runtime_secs.is_some())
        {
            if let Some(native) = worker_budget::effective_limits(session.id())? {
                budget.native_requests = native.requests.is_some();
            } else if let Some(limit) = limits.runtime_secs {
                budget.legacy_runtime = Some(LegacyRuntime::new(session, limit));
            }
        }
        Ok(budget)
    }

    /// A swarm worker's model and effort are pinned. A budgeted worker's
    /// provider must ask before it replays a request that failed mid-stream.
    pub(super) fn request_scope(&mut self, session: &Session) -> WorkerRequest {
        let (gate, verdicts) = jcode_provider_core::request_scope::replay_gate();
        let budgeted = session.is_swarm_worker() || session.spawn_limits().is_some();
        self.replay_verdicts = budgeted.then_some(verdicts);
        WorkerRequest {
            pinned: session.is_swarm_worker(),
            replay_gate: budgeted.then_some(gate),
        }
    }

    /// A provider replay is another billable request: it passes the same
    /// admission and reservation as a new round before the provider sends it.
    pub(super) async fn admit_replay(
        &mut self,
        session: &mut Session,
        estimated_tokens: u64,
    ) -> Result<()> {
        let admitted = match self.before_round(session) {
            Ok(_) => self.reserve_request(session, estimated_tokens).await,
            Err(err) => Err(err),
        };
        if let Some(verdicts) = &self.replay_verdicts {
            let _ = verdicts.send(matches!(admitted, Ok(true)));
        }
        admitted.map(|_| ())
    }

    pub(super) fn before_round(&mut self, session: &mut Session) -> Result<Option<String>> {
        if session.is_swarm_worker() || session.spawn_grant().is_some() {
            session.settle_interrupted_spawn_attempts()?;
        }
        let Some(mut limits) = session.spawn_limits() else {
            return if session.is_swarm_worker() {
                jcode_base::worker_budget::take_warning(session.id())
            } else {
                Ok(None)
            };
        };
        if self.native_requests {
            limits.requests = None;
        }
        let usage = session.spawn_usage();
        // An incomplete cost total fails closed, including in the closing window.
        if usage.has_unaccounted_cost() && limits.cost_usd_milli.is_some() {
            session.stop_spawn_budget(Limit::Cost)?;
            let reason = if usage.unknown_cost_attempts > 0 {
                "previous attempt has unknown cost"
            } else {
                "previous attempt has no pricing tariff"
            };
            bail!("{} ({reason})", Limit::Cost);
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
        if let Some(reason) = usage.stopped_by.filter(|reason| match reason {
            Limit::Runtime => self.legacy_runtime.is_some(),
            Limit::Requests => !self.native_requests,
            _ => true,
        }) {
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

    pub(super) async fn reserve_request(
        &self,
        session: &mut Session,
        estimated_prompt_tokens: u64,
    ) -> Result<bool> {
        let Some(limits) = session.spawn_limits() else {
            if session.is_swarm_worker() {
                session.reserve_spawn_request()?;
            }
            return Ok(true);
        };
        if limits
            .context_tokens
            .is_some_and(|cap| estimated_prompt_tokens > cap)
        {
            session.stop_spawn_budget(Limit::Context)?;
            bail!(Limit::Context);
        }
        if self.native_requests {
            loop {
                if self.cancel.stop_intent() == StopIntent::Abort
                    || session.migration_lease_block().is_some()
                {
                    return Ok(false);
                }
                match worker_budget::reserve_provider_request(
                    session.id(),
                    session.spawn_usage().requests,
                )? {
                    ProviderRequest::Allowed => break,
                    ProviderRequest::Pending => {}
                    ProviderRequest::Exhausted { used, limit } => {
                        crate::tool::request_provider_budget(session.id(), used, limit)
                            .await
                            .with_context(|| {
                                format!(
                                    "{0} ({used}/{limit}): could not request an extension",
                                    Limit::Requests
                                )
                            })?;
                    }
                    ProviderRequest::Denied(reason) => bail!(
                        "{}: coordinator denied the extension: {reason}",
                        Limit::Requests
                    ),
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
        session
            .reserve_spawn_request()
            .context("could not persist worker request reservation")?;
        Ok(true)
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
                usage.cost_for_budget(),
                max.saturating_mul(1000),
            )
        }),
    ]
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
