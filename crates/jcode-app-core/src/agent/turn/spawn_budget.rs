use super::Agent;
use crate::turn_cancel_registry::{self, TurnInterruptionReason};
use anyhow::{Context, Result, bail};
use jcode_provider_core::request_scope::{ReplayGate, ReplayVerdicts};
use jcode_session_types::{SpawnLimitKind as Limit, SpawnLimits, SpawnUsage};
use std::time::Duration;

const CLOSING_REQUESTS: u64 = 5;
const RUNTIME_CLOSING_GRACE: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct WorkerBudget {
    noticed: Option<Limit>,
    closing: Option<(Limit, u64)>,
    _runtime: Option<tokio_util::task::AbortOnDropHandle<()>>,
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
    pub(super) fn for_turn(agent: &Agent) -> Self {
        let runtime = agent
            .session
            .spawn_grant()
            .and_then(|grant| grant.limits.runtime_secs);
        let _runtime = runtime.map(|limit| {
            let session_id = agent.session.id().to_owned();
            let hard = at_finish(limit);
            let wait = Duration::from_secs(hard.saturating_sub(age_secs(agent)));
            tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                turn_cancel_registry::request_finish(&session_id, &Limit::Runtime.to_string());
                tokio::time::sleep(RUNTIME_CLOSING_GRACE).await;
                turn_cancel_registry::mark_interruption(
                    &session_id,
                    TurnInterruptionReason::Cancel,
                );
                for signal in turn_cancel_registry::active_turn_signals(&session_id) {
                    signal.fire();
                }
            }))
        });
        Self {
            _runtime,
            ..Self::default()
        }
    }

    /// A swarm worker's model and effort are pinned. A budgeted worker's
    /// provider must ask before it replays a request that failed mid-stream.
    pub(super) fn request_scope(&mut self, session: &crate::session::Session) -> WorkerRequest {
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
    pub(super) fn admit_replay(&mut self, agent: &mut Agent, estimated_tokens: u64) -> Result<()> {
        let admitted = self
            .before_round(agent)
            .and_then(|_| agent.reserve_swarm_request(estimated_tokens));
        if let Some(verdicts) = &self.replay_verdicts {
            let _ = verdicts.send(admitted.is_ok());
        }
        admitted
    }

    pub(super) fn before_round(&mut self, agent: &mut Agent) -> Result<Option<String>> {
        let Some(limits) = agent.session.spawn_grant().map(|grant| grant.limits) else {
            return Ok(None);
        };
        agent.session.settle_interrupted_spawn_attempts()?;
        let usage = agent.session.spawn_usage();
        // Unknown cost fails closed in every state, the closing window included.
        if usage.unknown_cost_attempts > 0 && limits.cost_usd_milli.is_some() {
            agent.session.stop_spawn_budget(Limit::Cost)?;
            bail!("{} (previous attempt has unknown cost)", Limit::Cost);
        }
        if let Some((reason, started_at)) = self.closing {
            if usage.requests.saturating_sub(started_at) >= CLOSING_REQUESTS {
                turn_cancel_registry::mark_interruption(
                    agent.session.id(),
                    TurnInterruptionReason::Cancel,
                );
                for signal in turn_cancel_registry::active_turn_signals(agent.session.id()) {
                    signal.fire();
                }
                bail!(reason);
            }
            return Ok(None);
        }
        if let Some(reason) = usage.stopped_by {
            bail!(reason);
        }
        let checks = measurements(limits, usage, age_secs(agent));
        if let Some((reason, _, max)) = checks
            .iter()
            .flatten()
            .find(|(_, used, max)| *used >= at_finish(*max))
        {
            agent.session.stop_spawn_budget(*reason)?;
            // A zero limit granted no request, so there is no work to close.
            if *max == 0 {
                bail!(*reason);
            }
            self.closing = Some((*reason, usage.requests));
            turn_cancel_registry::request_finish(agent.session.id(), &reason.to_string());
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
        Ok(None)
    }

    pub(super) fn runtime_ended(&self, agent: &mut Agent) -> Result<()> {
        if let Some(limit) = agent
            .session
            .spawn_grant()
            .and_then(|grant| grant.limits.runtime_secs)
            && age_secs(agent) >= at_finish(limit)
        {
            agent.session.stop_spawn_budget(Limit::Runtime)?;
        }
        Ok(())
    }
}

fn age_secs(agent: &Agent) -> u64 {
    let age = chrono::Utc::now().signed_duration_since(agent.session.created_at());
    age.num_seconds().max(0).unsigned_abs()
}

fn at_finish(limit: u64) -> u64 {
    limit.saturating_add(limit.div_ceil(2))
}

fn measurements(
    limits: SpawnLimits,
    usage: SpawnUsage,
    age: u64,
) -> [Option<(Limit, u64, u64)>; 3] {
    [
        limits
            .requests
            .map(|max| (Limit::Requests, usage.requests, u64::from(max))),
        limits.runtime_secs.map(|max| (Limit::Runtime, age, max)),
        limits.cost_usd_milli.map(|max| {
            (
                Limit::Cost,
                usage.known_cost_usd_micros,
                max.saturating_mul(1000),
            )
        }),
    ]
}

impl Agent {
    pub(super) fn reserve_swarm_request(&mut self, estimated_prompt_tokens: u64) -> Result<()> {
        let Some(grant) = self.session.spawn_grant() else {
            return Ok(());
        };
        if grant
            .limits
            .context_tokens
            .is_some_and(|cap| estimated_prompt_tokens > cap)
        {
            self.session.stop_spawn_budget(Limit::Context)?;
            bail!(Limit::Context);
        }
        self.session
            .reserve_spawn_request()
            .context("could not persist worker request reservation")
    }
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
            context_tokens: None,
        };
        let usage = SpawnUsage {
            requests: 2,
            known_cost_usd_micros: 500,
            ..Default::default()
        };
        assert_eq!(
            measurements(limits, usage, 4),
            [
                Some((Limit::Requests, 2, 3)),
                Some((Limit::Runtime, 4, 10)),
                Some((Limit::Cost, 500, 7000))
            ]
        );
        assert_eq!(at_finish(3), 5);
        assert_eq!(at_finish(u64::MAX), u64::MAX);
    }
}
