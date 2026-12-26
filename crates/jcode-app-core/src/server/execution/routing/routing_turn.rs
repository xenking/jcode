//! The server's turn path to the routing service: decide before a turn, bind
//! the chosen credential, hold the turn at a gate, and re-decide when the
//! account fails.
//!
//! `[routing] mode = "off"` (the default) returns before any work, so a daemon
//! without routing runs exactly the code it ran before.

use crate::agent::{Agent, PreMoveCompaction};
use crate::protocol::ServerEvent;
use async_trait::async_trait;
use jcode_base::routing_service::{self, GateSink, Plan, Seam, TurnInput};
use jcode_provider_core::ResolvedCredential;
use jcode_routing_policy::config::RoutingMode;
use jcode_routing_policy::{AccountId, Role};
use tokio::sync::mpsc;

#[path = "gate_catalog.rs"]
mod gate_catalog;

struct EventSink<'a> {
    events: &'a mpsc::UnboundedSender<ServerEvent>,
    agent: &'a Agent,
    source: &'a str,
    prompt_tokens: usize,
}

#[async_trait]
impl GateSink for EventSink<'_> {
    fn send(&self, event: ServerEvent) {
        let _ = self.events.send(event);
    }

    fn routes(&self) -> Option<Vec<routing_service::GateRoute>> {
        Some(gate_catalog::routes(
            self.agent,
            self.source,
            self.prompt_tokens,
        ))
    }

    async fn closed(&self) {
        self.events.closed().await;
    }
}

pub(super) fn error_wants_failover(error: &str) -> bool {
    if crate::network_retry::hosted_turn_stop(error).is_some() {
        return false;
    }
    if crate::provider::parse_failover_prompt_message(error).is_some() {
        return true;
    }
    matches!(
        jcode_provider_core::classify_failover_error_message(error),
        jcode_provider_core::FailoverDecision::RetryAndMarkUnavailable
    )
}

fn routing_enabled() -> bool {
    crate::config::config().routing.mode != RoutingMode::Off
}

/// The account `agent` serves requests with now.
pub(super) fn current_account(agent: &Agent) -> Option<AccountId> {
    let provider = agent.provider_handle();
    let runtime_key = provider
        .direct_openai_compatible_route_parts()
        .and_then(|(_, method, _)| jcode_provider_core::route_pool_key(&method));
    let serving_key = provider
        .serving_api_key_account()
        .and_then(|account| AccountId::parse(&account));
    // A persisted route can describe a previous model or just the transport
    // slot. Prefer the live profile and its serving credential when known.
    if let Some(key) = runtime_key
        .as_deref()
        .filter(|key| *key != "openrouter" && crate::auth::api_key_provider_takes_labels(key))
    {
        return serving_key
            .filter(|account| account.provider() == key)
            .or_else(|| crate::auth::active_api_key_account(key))
            .or_else(|| AccountId::parse(key));
    }
    if serving_key.is_some() {
        return serving_key;
    }
    let from_route = agent
        .session_route_api_method()
        .as_deref()
        .and_then(jcode_provider_core::route_pool_key)
        .or(runtime_key);
    match from_route.as_deref() {
        Some("anthropic-api") => return AccountId::parse("claude"),
        Some("openai-api") => return AccountId::parse("openai"),
        Some(key) if key.contains(':') => return AccountId::parse(key),
        Some(key) => {
            let profile = agent.session_provider_key();
            let key = if key == "openrouter" {
                profile
                    .as_deref()
                    .filter(|profile| crate::auth::api_key_provider_takes_labels(profile))
                    .unwrap_or(key)
            } else {
                key
            };
            return crate::auth::active_api_key_account(key).or_else(|| AccountId::parse(key));
        }
        None => {}
    }
    let name = provider.name();
    match jcode_provider_core::parse_provider_hint(name) {
        Some(jcode_provider_core::ActiveProvider::Claude) => {
            oauth_account(agent, "claude", crate::auth::claude::active_account_label)
        }
        Some(jcode_provider_core::ActiveProvider::OpenAI) => {
            oauth_account(agent, "openai", crate::auth::codex::active_account_label)
        }
        _ => AccountId::parse(&name.trim().to_ascii_lowercase().replace(' ', "-")),
    }
}

fn oauth_account(
    agent: &Agent,
    provider: &str,
    active_label: fn() -> Option<String>,
) -> Option<AccountId> {
    let handle = agent.provider_handle();
    if agent.active_resolved_credential() == Some(ResolvedCredential::ApiKey) {
        return AccountId::parse(provider);
    }
    let label = handle.serving_oauth_account_label().or_else(active_label);
    match label {
        Some(label) => AccountId::parse(&format!("{provider}:{label}")),
        None => AccountId::parse(provider),
    }
}

pub(super) fn role_of(agent: &Agent) -> Role {
    if agent.is_swarm_worker() {
        Role::Subagent
    } else if crate::tool::interactive::sender(agent.session_id()).is_some() {
        Role::Interactive
    } else {
        Role::Headless
    }
}

fn turn_input(agent: &Agent, seam: Seam) -> Option<TurnInput> {
    let current = current_account(agent);
    let provider = current
        .as_ref()
        .map(|account| account.provider().to_string())?;
    Some(TurnInput {
        session_id: agent.session_id().to_string(),
        parent_session: agent.routing_parent_id(),
        model: agent.provider_handle().model(),
        cache: agent.routing_cache(&provider),
        provider,
        role: role_of(agent),
        current,
        seam,
    })
}

/// Binds `account` to the session. The unlabelled Claude and OpenAI ids are the
/// API-key routes, which a session moves onto like a saved OAuth login.
fn bind(
    agent: &mut Agent,
    account: &AccountId,
    event_tx: &mpsc::UnboundedSender<ServerEvent>,
) -> anyhow::Result<()> {
    match (account.provider(), account.label()) {
        ("claude" | "anthropic", Some(label)) => {
            super::provider_control::bind_oauth_account(agent, "anthropic", label, event_tx)
        }
        ("openai", Some(label)) => {
            super::provider_control::bind_oauth_account(agent, "openai", label, event_tx)
        }
        ("claude" | "anthropic", None) => {
            super::provider_control::bind_api_key_route(agent, "anthropic", event_tx)
        }
        ("openai", None) => super::provider_control::bind_api_key_route(agent, "openai", event_tx),
        (provider, label) => {
            if !crate::auth::api_key_provider_takes_labels(provider) {
                anyhow::bail!(
                    "{provider} does not take account labels, cannot move onto {account}"
                );
            }
            let serving = agent
                .provider_handle()
                .serving_api_key_account()
                .and_then(|serving| AccountId::parse(&serving));
            if serving.is_some_and(|serving| serving.provider() != provider) {
                anyhow::bail!(
                    "this session does not run on {provider}, cannot move onto {account}"
                );
            }
            agent.provider_handle().set_api_key_account(label)?;
            agent.reset_provider_session();
            Ok(())
        }
    }
}

pub(super) enum RoutingAdmission {
    Ready,
    Cancelled,
}

/// Decides which credential serves the turn about to run and binds it. An
/// error fails the turn: the routing policy blocked it, or the human cancelled
/// at the gate.
pub(super) async fn before_turn(
    agent: &mut Agent,
    event_tx: &mpsc::UnboundedSender<ServerEvent>,
    pending_tokens: usize,
) -> anyhow::Result<RoutingAdmission> {
    agent.ensure_model_selected()?;
    if !routing_enabled() {
        agent.retry_limits_in_place();
        return Ok(RoutingAdmission::Ready);
    }
    let Some(input) = turn_input(agent, agent.routing_seam()) else {
        agent.retry_limits_in_place();
        return Ok(RoutingAdmission::Ready);
    };
    let service = routing_service::global();
    if service.applies(&input.provider, &input.model)
        && let Some(account) = &input.current
        && let Some(proxy) = jcode_base::egress::required_proxy_unavailable(account).await
    {
        let session_id = agent.session_id();
        let cancel = agent.graceful_shutdown_signal();
        let _turn = crate::turn_cancel_registry::register_active_turn(session_id, cancel.clone());
        if !crate::egress_wait::until_reachable(
            session_id,
            &proxy,
            &cancel,
            |phase| {
                let _ = event_tx.send(ServerEvent::ConnectionPhase { phase });
            },
            || {
                let _ = event_tx.send(crate::egress_wait::keepalive());
            },
        )
        .await
        {
            return Ok(RoutingAdmission::Cancelled);
        }
    }
    let prompt_tokens = agent
        .routing_context_tokens()
        .saturating_add(pending_tokens);
    // A gate holds the agent lock for up to hours: it is a running turn.
    let cancel = agent.graceful_shutdown_signal();
    let fired = cancel.epoch();
    let routed = {
        let _turn =
            crate::turn_cancel_registry::register_active_turn(agent.session_id(), cancel.clone());
        let sink = EventSink {
            events: event_tx,
            agent,
            source: &input.provider,
            prompt_tokens,
        };
        tokio::select! {
            biased;
            () = cancel.notified() => None,
            plan = service.route(&input, &sink) => Some(plan),
        }
    };
    let Some(plan) = routed.filter(|_| cancel.epoch() == fired) else {
        return Ok(RoutingAdmission::Cancelled);
    };
    let plan =
        plan.map_err(|error| anyhow::Error::new(error).context("Routing blocked this turn"))?;
    let owns_the_account = matches!(
        plan,
        Plan::Stay(_) | Plan::Move(_) | Plan::CompactThenMove(_) | Plan::GateSwitch { .. }
    );
    apply(agent, plan, event_tx).await.map_err(|error| {
        anyhow::Error::new(routing_service::RouteError::Blocked(error.to_string()))
            .context("Routing blocked this turn")
    })?;
    if owns_the_account && let Some(account) = current_account(agent) {
        agent.record_routed_account(&account);
    }
    Ok(RoutingAdmission::Ready)
}

/// Makes the routing service the one account decider of every provider in this
/// process (the daemon, and `jcode run`, which has no daemon session).
pub fn install_routing_decider() {
    crate::provider::set_routing_decider(|provider, model| {
        jcode_base::routing_service::global().applies(provider, model)
    });
}

/// The routing decision for a turn that runs in this process with no daemon
/// session, such as `jcode run`. Nobody can answer a gate there, so a reached
/// limit blocks the turn with its reason.
pub async fn route_unattached_turn(agent: &mut Agent) -> anyhow::Result<()> {
    install_routing_decider();
    let (tx, _events) = mpsc::unbounded_channel();
    let routed = before_turn(agent, &tx, 0).await;
    // Nothing here re-routes after a failure, so the provider keeps its own
    // same-account retries.
    agent.retry_limits_in_place();
    anyhow::ensure!(
        matches!(routed?, RoutingAdmission::Ready),
        "turn cancelled while waiting for egress proxy"
    );
    Ok(())
}

/// A limit reaches routing at once only while another account can serve.
fn limits_fail_fast_when(agent: &mut Agent, another_account_can_serve: bool) {
    if another_account_can_serve {
        agent.fail_fast_on_limits();
    } else {
        agent.retry_limits_in_place();
    }
}

async fn apply(
    agent: &mut Agent,
    plan: Plan,
    event_tx: &mpsc::UnboundedSender<ServerEvent>,
) -> anyhow::Result<()> {
    // A limit reaches routing at once only while another account can serve.
    limits_fail_fast_when(
        agent,
        match &plan {
            Plan::Stay(outcome) | Plan::Move(outcome) | Plan::CompactThenMove(outcome) => {
                outcome.alternative
            }
            _ => false,
        },
    );
    match plan {
        Plan::Stay(outcome) => {
            let _ = event_tx.send(outcome.event());
        }
        Plan::Move(outcome) => move_to(agent, outcome, event_tx)?,
        Plan::CompactThenMove(mut outcome) => {
            compact_for_move(agent, &mut outcome).await;
            move_to(agent, outcome, event_tx)?;
        }
        Plan::GateSwitch {
            mut outcome,
            selection,
            compact,
        } => {
            if compact {
                compact_for_move(agent, &mut outcome).await;
            }
            apply_gate_switch(agent, &outcome, &selection, event_tx)?;
        }
        Plan::Inactive
        | Plan::Observed
        | Plan::Gate(_)
        | Plan::Redeem { .. }
        | Plan::Block { .. } => {}
    }
    Ok(())
}

async fn compact_for_move(agent: &mut Agent, outcome: &mut routing_service::Outcome) {
    let from = current_account(agent)
        .map_or_else(|| "the current account".to_string(), |id| id.to_string());
    match agent.compact_on_current_account().await {
        Ok(PreMoveCompaction::Compacted { before, after }) => {
            outcome.reason = format!(
                "compacted ~{}K to ~{}K on warm {from} first, then {}",
                before / 1000,
                after / 1000,
                outcome.reason
            );
        }
        Ok(PreMoveCompaction::Skipped(why)) => crate::logging::info(&format!(
            "routing: no compaction before moving {}: {why}",
            agent.session_id()
        )),
        Err(error) => outcome
            .warnings
            .push(format!("moved without compacting first: {error}")),
    }
}

/// A failed bind must not send this turn on the account routing just rejected.
fn move_to(
    agent: &mut Agent,
    outcome: routing_service::Outcome,
    event_tx: &mpsc::UnboundedSender<ServerEvent>,
) -> anyhow::Result<()> {
    agent.set_setting_cause(format!("routing: {}", outcome.reason));
    let bound = bind(agent, &outcome.account, event_tx);
    agent.clear_setting_cause();
    bound.map_err(|error| anyhow::anyhow!("could not move to {}: {error}", outcome.account))?;
    let _ = event_tx.send(outcome.event());
    Ok(())
}

fn apply_gate_switch(
    agent: &mut Agent,
    outcome: &routing_service::Outcome,
    selection: &crate::provider::RouteSelection,
    event_tx: &mpsc::UnboundedSender<ServerEvent>,
) -> anyhow::Result<()> {
    agent.finish_turn_failover();
    agent.set_setting_cause(format!("routing: {}", outcome.reason));
    let switched = (|| {
        agent.set_route_selection(selection)?;
        if crate::auth::api_key_provider_takes_labels(outcome.account.provider()) {
            agent
                .provider_handle()
                .set_api_key_account(outcome.account.label())?;
        }
        anyhow::ensure!(
            current_account(agent).as_ref() == Some(&outcome.account),
            "could not bind the selected account {}",
            outcome.account
        );
        anyhow::ensure!(
            agent.provider_model() == selection.model,
            "could not select the offered model {}",
            selection.model
        );
        agent.reset_provider_session();
        Ok(())
    })();
    agent.clear_setting_cause();
    switched?;
    agent.record_routed_account(&outcome.account);
    if let Err(error) = routing_service::global().commit_gate_switch(agent.session_id(), outcome) {
        crate::logging::warn(&format!(
            "routing: could not remember the gate switch: {error}"
        ));
    }
    let _ = event_tx.send(ServerEvent::ModelChanged {
        id: 0,
        model: agent.provider_model(),
        provider_name: Some(agent.provider_name()),
        context_window: Some(agent.provider_context_window() as u64),
        error: None,
        resolved_credential: agent.active_resolved_credential(),
        provider_oauth_email: super::provider_oauth_email(agent.provider_handle().as_ref()),
        provider_oauth_masked_email: crate::provider_identity::provider_oauth_masked_email(
            agent.provider_handle().as_ref(),
        ),
        provider_oauth_account_label: agent.provider_handle().serving_oauth_account_label(),
        reasoning_effort: agent.provider_reasoning_effort(),
    });
    let _ = event_tx.send(outcome.event());
    Ok(())
}

/// A completed turn clears the account's failure streak.
pub(super) fn after_turn(agent: &Agent) {
    if !routing_enabled() {
        return;
    }
    if let Some(account) = current_account(agent) {
        routing_service::global().record_success(&account);
    }
}

/// Whether routing, not the pool rotation, owns failover for this session.
pub(super) fn owns_failover(agent: &Agent) -> bool {
    routing_enabled()
        && turn_input(agent, Seam::Cold)
            .is_some_and(|input| routing_service::global().applies(&input.provider, &input.model))
}

pub(super) enum FailureRoute {
    /// The turn moved to another account. Run it again.
    Retry,
    /// Routing found nothing better. Fail with the original error, adding this
    /// context when present.
    Surface(Option<String>),
}

/// Feeds a limit or credential failure to the health tracker and decides again.
/// `None` leaves the failure to the pool rotation: routing is off, does not
/// cover this provider, or the error is not an account failure.
pub(super) async fn on_failure(
    agent: &mut Agent,
    message: &str,
    event_tx: &mpsc::UnboundedSender<ServerEvent>,
) -> Option<FailureRoute> {
    if !routing_enabled() || !error_wants_failover(message) {
        return None;
    }
    // A failed turn is always a seam: the account cannot serve it anyway.
    let input = turn_input(agent, Seam::Cold)?;
    let service = routing_service::global();
    if !service.applies(&input.provider, &input.model) {
        return None;
    }
    if let Some(current) = &input.current {
        // A spent allowance or rejected credential takes the account out for
        // the eviction window at once. A throttle that reached here after the
        // provider's own retries counts toward `evict_after` like any failure.
        service.record_failure(current, message);
    }
    let prompt_tokens = agent.routing_context_tokens();
    match service
        .route(
            &input,
            &EventSink {
                events: event_tx,
                agent,
                source: &input.provider,
                prompt_tokens,
            },
        )
        .await
    {
        Ok(Plan::GateSwitch {
            outcome, selection, ..
        }) => match apply_gate_switch(agent, &outcome, &selection, event_tx) {
            Ok(()) => {
                limits_fail_fast_when(agent, outcome.alternative);
                Some(FailureRoute::Retry)
            }
            Err(error) => Some(FailureRoute::Surface(Some(format!(
                "routing could not apply the selected route: {error}"
            )))),
        },
        Ok(Plan::Move(outcome) | Plan::CompactThenMove(outcome)) => {
            let target = outcome.account.clone();
            if let Err(error) = bind(agent, &target, event_tx) {
                crate::logging::warn(&format!(
                    "routing: could not fail over to {target}: {error}"
                ));
                return Some(FailureRoute::Surface(Some(format!(
                    "routing could not move to {target}: {error}"
                ))));
            }
            let _ = event_tx.send(outcome.event());
            let _ = event_tx.send(ServerEvent::ConnectionPhase {
                phase: format!("retrying on {target}"),
            });
            limits_fail_fast_when(agent, outcome.alternative);
            Some(FailureRoute::Retry)
        }
        Ok(_) => Some(FailureRoute::Surface(Some(
            "routing has no other account to move to".into(),
        ))),
        Err(reason) => Some(FailureRoute::Surface(Some(format!("routing: {reason}")))),
    }
}

#[cfg(test)]
#[path = "routing_turn_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "routing_headless_decider_tests.rs"]
mod headless_decider_tests;
