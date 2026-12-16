use crate::server::harness_listener::federation::{BudgetEffect, BudgetPermit, has_budget_binding};
use crate::session::Session;
use crate::turn_cancel_registry::{self, ActiveTurnGuard, StopIntent, TurnInterruptionReason};
use anyhow::{Context, Result, bail};
use jcode_base::worker_budget::{self, ProviderRequest};
use jcode_provider_core::request_scope::{ReplayGate, ReplayVerdicts};
use jcode_session_types::{SpawnLimitKind as Limit, SpawnLimits, SpawnUsage};
use std::time::Duration;
use tokio_util::task::AbortOnDropHandle;

const CLOSING_REQUESTS: u64 = 5;

/// Counts the turn's running time against the worker's native runtime meter.
///
/// While it lives the meter advances, and a heartbeat persists the tick that
/// bounds what a kill or a host sleep can cost. The ledger enforces the limit
/// at tool admission, where the worker can still ask for more time.
struct RuntimeMeter {
    session_id: String,
    _heartbeat: AbortOnDropHandle<()>,
}

impl RuntimeMeter {
    fn start(session_id: &str) -> Result<Self> {
        worker_budget::begin_active(session_id)?;
        let id = session_id.to_owned();
        let heartbeat = tokio::spawn(async move {
            loop {
                tokio::time::sleep(worker_budget::HEARTBEAT).await;
                match worker_budget::heartbeat(&id) {
                    Ok(Some(_)) => {}
                    Ok(None) => return,
                    Err(error) => crate::logging::warn(&format!(
                        "Runtime heartbeat failed for {id}: {error:#}"
                    )),
                }
            }
        });
        Ok(Self {
            session_id: session_id.to_owned(),
            _heartbeat: AbortOnDropHandle::new(heartbeat),
        })
    }
}

impl Drop for RuntimeMeter {
    fn drop(&mut self) {
        if let Err(error) = worker_budget::end_active(&self.session_id) {
            crate::logging::warn(&format!(
                "Could not stop the runtime meter for {}: {error:#}",
                self.session_id
            ));
        }
    }
}

pub(super) struct WorkerBudget<'turn> {
    cancel: &'turn ActiveTurnGuard,
    noticed: Option<Limit>,
    closing: Option<(Limit, u64)>,
    _runtime: Option<RuntimeMeter>,
    native_requests: bool,
    federated: bool,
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
            _runtime: None,
            native_requests: false,
            federated: has_budget_binding(session.id())?,
            replay_verdicts: None,
        };
        if let Some(limits) = session.spawn_limits()
            && (limits.requests.is_some() || limits.runtime_secs.is_some())
        {
            let native = worker_budget::effective_limits(session.id())?;
            budget.native_requests = native
                .as_ref()
                .is_some_and(|native| native.requests.is_some());
            // One meter governs runtime. A session from before the ledger
            // joins it with the time it has already spent.
            if native.is_none()
                && let Some(limit) = limits.runtime_secs
            {
                worker_budget::adopt_runtime(
                    session.id(),
                    limit,
                    session.created_at().timestamp(),
                )?;
            }
        }
        // A worker with only a default budget carries no limits on its session,
        // so the ledger alone says whether this turn is on a runtime meter. An
        // unlimited worker is metered too: the owner can add a limit mid-turn.
        if worker_budget::effective_limits(session.id())?.is_some() {
            budget._runtime = Some(RuntimeMeter::start(session.id())?);
        }
        Ok(budget)
    }

    /// A swarm worker's model and effort are pinned. A budgeted worker's
    /// provider must ask before it replays a request that failed mid-stream.
    pub(super) fn request_scope(&mut self, session: &Session) -> WorkerRequest {
        let (gate, verdicts) = jcode_provider_core::request_scope::replay_gate();
        let budgeted =
            self.federated || session.is_swarm_worker() || session.spawn_limits().is_some();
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
        owns_agent_loop: bool,
        cancelled: impl Future<Output = ()>,
    ) -> Result<Option<BudgetPermit>> {
        let local = match self.before_round(session) {
            Ok(_) => self.reserve_request(session, estimated_tokens).await,
            Err(err) => Err(err),
        };
        let local_allows = matches!(local, Ok(true));
        let admitted = match local {
            Ok(true) if self.federated => {
                BudgetEffect::provider(session.id(), owns_agent_loop, cancelled)
                    .await
                    .map(Some)
            }
            Ok(_) => Ok(None),
            Err(err) => Err(err),
        };
        if let Some(verdicts) = &self.replay_verdicts {
            let _ = verdicts.send(local_allows && admitted.is_ok());
        }
        admitted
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
        // The ledger enforces runtime at tool admission, where a worker can
        // still ask for more. A runtime stop recorded by an older build ends here.
        session.resume_spawn_budget(Limit::Runtime)?;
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
            Limit::Requests => !self.native_requests,
            _ => true,
        }) {
            bail!(reason);
        }
        let checks = measurements(limits, usage);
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
}

impl super::Agent {
    pub(super) async fn prepare_provider_attempt(
        &mut self,
        budget: &WorkerBudget<'_>,
        messages: &[crate::message::Message],
        tools: &[crate::message::ToolDefinition],
        system: &crate::prompt::SplitSystemPrompt,
    ) -> Result<Option<super::streaming::StreamUsageRecorder>> {
        use super::streaming::StreamUsageRecorder;
        use jcode_base::request_usage::RequestPrefix;

        self.enforce_worker_request()?;
        let mut recorder = StreamUsageRecorder::new(
            &self.session,
            self.provider.as_ref(),
            messages,
            tools,
            system,
        );
        if !budget
            .reserve_request(&mut self.session, recorder.estimated_prompt_tokens())
            .await?
        {
            return Ok(None);
        }
        if budget.federated {
            recorder.permit = Some(
                BudgetEffect::provider(
                    self.session.id(),
                    self.provider.owns_agent_loop(),
                    self.graceful_shutdown.notified(),
                )
                .await?,
            );
        }
        if recorder.request_id().is_some() {
            let session_id = self.session.id();
            let prefix = (self.last_prefix_session.as_deref() != Some(session_id)).then(|| {
                self.last_prefix_session = Some(session_id.to_owned());
                RequestPrefix {
                    system_bytes: system.static_part.len() + system.dynamic_part.len(),
                    tools: tools.to_vec(),
                }
            });
            recorder.record_context(&self.session, prefix);
        }
        Ok(Some(recorder))
    }
}

fn at_finish(limit: u64) -> u64 {
    limit.saturating_add(limit.div_ceil(2))
}

fn measurements(limits: SpawnLimits, usage: SpawnUsage) -> [Option<(Limit, u64, u64)>; 2] {
    [
        limits
            .requests
            .map(|max| (Limit::Requests, usage.requests, u64::from(max))),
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
        // Runtime is the ledger's, so it has no slot here.
        assert_eq!(
            measurements(limits, usage),
            [
                Some((Limit::Requests, 2, 3)),
                Some((Limit::Cost, 500, 7000))
            ]
        );
        assert_eq!(at_finish(3), 5);
        assert_eq!(at_finish(u64::MAX), u64::MAX);
    }
}

#[cfg(test)]
#[path = "tests/spawn_budget_runtime_tests.rs"]
mod runtime_tests;
