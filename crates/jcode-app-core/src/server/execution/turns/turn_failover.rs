//! Server-side account router for clients that cannot run the TUI's
//! client-side countdown (Jcode Desktop and SDK clients via the harness API).
//!
//! The TUI catches a usage/rate-limit failure, picks the next pool-approved
//! route with the shared ranking, and resends after a cancellable countdown.
//! API clients only ever saw the raw error card. When a client opts in with
//! `supports_server_failover`, the server performs the same switch itself and
//! re-runs the failed turn on the new route, without duplicating the user
//! message. The same pool rules apply: the source must be in the auto-switch
//! pool, the target must be pool-approved, and `cross_provider_failover` must
//! be in countdown (automatic) mode.

use super::provider_control::{automatic_switch_denial, automatic_target_allowed};
use super::routing_turn;
pub(super) use super::routing_turn::error_wants_failover;
use super::turn_execution::MessageTurn;
use crate::agent::Agent;
use crate::protocol::ServerEvent;
use crate::provider::RouteSelection;
use jcode_provider_core::{ResolvedCredential, route_pool_key, route_pool_key_for_provider};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};

/// Distinct accounts to try after the first failure before giving up.
const MAX_SERVER_FAILOVERS: usize = 3;

/// Describe the usage limit and the selected failover outcome.
pub(super) fn usage_limit_event(
    agent: &Agent,
    error: &str,
    action: &str,
    target: Option<&str>,
) -> Option<ServerEvent> {
    let details = jcode_provider_core::failover::usage_limit_details(error)?;
    let window = details.window;
    let reset = details.reset.unwrap_or_else(|| "unknown".to_string());
    let provider = agent.provider_name();
    let model = agent.provider_model();
    let account = super::routing_turn::current_account(agent)
        .and_then(|account| account.label().map(str::to_owned));
    let account_display = account.as_deref().unwrap_or("unknown account");
    let outcome = target
        .map(|target| format!("failed over to {target}"))
        .unwrap_or_else(|| "stopped".into());
    let message = format!(
        "{provider} / {model} / {account_display}: {window} usage window, reset {reset}; {outcome}."
    );
    Some(ServerEvent::UsageLimit {
        provider,
        model,
        account,
        window: window.into(),
        reset,
        action: action.into(),
        target: target.map(str::to_string),
        message,
    })
}

/// One planned switch: how to apply it and how to describe it.
pub(super) struct FailoverTarget {
    pub selection: Option<RouteSelection>,
    pub spec: String,
    pub label: String,
}

fn describe_route(route: &crate::provider::ModelRoute) -> String {
    let method = crate::provider::ModelRouteApiMethod::parse(&route.api_method).display_label();
    format!("{} via {} ({})", route.model, method, route.provider)
}

fn failover_source_key(agent: &Agent, method: &str) -> Option<String> {
    let provider = agent.provider_handle();
    let name = provider.name().to_ascii_lowercase();
    let route_key = route_pool_key_for_provider(method, &agent.provider_name());
    match (name.as_str(), provider.active_resolved_credential()) {
        // A native model switch can leave an old session method behind.
        // The live credential, not the saved method, backs this request.
        ("openai", Some(ResolvedCredential::ApiKey)) => Some("openai-api".into()),
        ("claude" | "anthropic", Some(ResolvedCredential::ApiKey)) => Some("anthropic-api".into()),
        _ if route_key.is_some() => route_key,
        ("openai", Some(ResolvedCredential::Oauth)) => provider
            .oauth_account_label()
            .or_else(crate::auth::codex::active_account_label)
            .map(|label| format!("openai:{label}")),
        ("claude" | "anthropic", Some(ResolvedCredential::Oauth)) => provider
            .oauth_account_label()
            .or_else(crate::auth::claude::active_account_label)
            .map(|label| format!("claude:{label}")),
        ("serverless", _) => {
            let family = jcode_provider_core::AuthRoute::parse(method)?
                .provider
                .bare_model_prefix();
            Some(format!("{family}:{}", provider.oauth_account_label()?))
        }
        _ => Some(name),
    }
}

/// A catalog selection retains provider-specific methods (e.g. Antigravity
/// ACP and compatible profiles). An off-catalog prompt only has its spec.
fn target_pool_key(spec: &str, selection: Option<&RouteSelection>) -> Option<String> {
    selection
        .and_then(|route| match route.runtime_key {
            // Legacy catalog methods such as `api-key` and `openai-key`
            // resolve to the same metered keys as today's routed specs.
            jcode_provider_core::RuntimeKey::AnthropicApiKey
            | jcode_provider_core::RuntimeKey::OpenAIApiKey => {
                route_pool_key(&route.runtime_key.stable_id())
            }
            _ => route_pool_key_for_provider(&route.api_method, &route.provider_label),
        })
        .or_else(|| route_pool_key(spec.split_once(':')?.0))
}

/// Pick the next pool-approved route for `agent` after `error`, or `None`
/// when automatic switching is disabled or nothing eligible remains.
#[cfg(test)]
pub(super) fn pick_failover_target(agent: &Agent, error: &str) -> Option<FailoverTarget> {
    pick_fresh_failover_target(agent, error, &mut std::collections::HashSet::new())
}

fn pick_fresh_failover_target(
    agent: &Agent,
    error: &str,
    attempted: &mut std::collections::HashSet<String>,
) -> Option<FailoverTarget> {
    if agent.provider_handle().speed_mode() != jcode_provider_core::SpeedMode::Standard {
        return None;
    }
    let config = crate::config::Config::load().provider;
    if config.cross_provider_failover != crate::config::CrossProviderFailoverMode::Countdown {
        return None;
    }
    if is_policy_rejection(error) || !error_wants_failover(error) {
        return None;
    }
    // With routing in auto the service is the one decider of account moves.
    if super::routing_turn::owns_failover(agent) {
        return None;
    }
    if !super::provider_control::automatic_failover_source_is_pool_member(agent) {
        return None;
    }
    let current_api_method = agent.session_route_api_method().unwrap_or_default();
    attempted.extend(failover_source_key(agent, &current_api_method));
    let routes = agent.model_routes();
    let current_model = agent.provider_model();
    let prompt = crate::provider::parse_failover_prompt_message(error);
    let reason = prompt
        .as_ref()
        .map_or(error, |prompt| prompt.reason.as_str());
    let model_allowed = |target| {
        jcode_provider_core::failover::automatic_failover_model_allowed(
            reason,
            &current_model,
            target,
        )
    };
    let route_for_spec = |spec: &str| {
        routes
            .iter()
            .filter(|route| route.available)
            .find(|route| RouteSelection::from_model_route(route).routed_model_spec() == spec)
    };

    // The provider router already chose an exact target. Honor it.
    if let Some(prompt) = prompt.as_ref()
        && let Some(spec) = prompt.target_route.as_deref()
        && model_allowed(spec)
        && !config.failover_model_excluded(spec)
        && (target_is_same_model(spec, &current_model)
            || crate::provider::model_subset::allows_automatic(spec, None))
        && target_pool_key(spec, None).is_none_or(|key| !attempted.contains(&key))
        && automatic_target_allowed(agent, spec)
    {
        let route = route_for_spec(spec);
        return Some(FailoverTarget {
            selection: route.map(RouteSelection::from_model_route),
            spec: spec.to_string(),
            label: route
                .map(describe_route)
                .unwrap_or_else(|| prompt.to_label.clone()),
        });
    }

    // Otherwise use the same shared ranking the TUI uses.
    let source_key = jcode_provider_core::route_pool_key_for_provider(
        &current_api_method,
        &agent.provider_name(),
    );
    let pool = crate::auth::account_pool::AccountPool::load();
    let ranked = jcode_provider_core::rank_fallback_routes(
        &routes,
        &current_model,
        &agent.provider_name(),
        &current_api_method,
        crate::provider::FallbackPickOptions {
            credential_failure: true,
        },
        &pool.ordered_members(),
    );
    ranked
        .into_iter()
        .map(|index| &routes[index])
        .find(|route| {
            let spec = RouteSelection::from_model_route(route).routed_model_spec();
            model_allowed(&route.model)
                && target_pool_key(&spec, Some(&RouteSelection::from_model_route(route)))
                    .is_none_or(|key| !attempted.contains(&key))
                && automatic_target_allowed(agent, &spec)
                && !config.failover_model_excluded(&route.model)
                && jcode_provider_core::route_pool_key_for_provider(
                    &route.api_method,
                    &route.provider,
                ) != source_key
        })
        .map(|route| {
            let selection = RouteSelection::from_model_route(route);
            FailoverTarget {
                spec: selection.routed_model_spec(),
                selection: Some(selection),
                label: describe_route(route),
            }
        })
}

fn target_is_same_model(spec: &str, current: &str) -> bool {
    spec.split_once(':').map_or(spec, |(_, model)| model) == current
}

/// Effective worker model allowlist for a turn whose caller has no spawn-time
/// knowledge (server wake, followup poke, planned task).
///
/// The session's persisted `is_swarm_worker` flag decides, not its current
/// model: a worker that predates the allowlist (or that ran on a model since
/// removed from it) must still be unable to fail over outside the list. A
/// user-started session is never restricted.
pub(super) fn effective_worker_allowed_models(agent: &Agent) -> Vec<String> {
    if !agent.is_swarm_worker() {
        return Vec::new();
    }
    crate::config::config()
        .agents
        .failover_policy()
        .allowed_models
}

/// Configured model fallbacks for a swarm worker turn, inside its allowlist.
/// Every server-run worker turn (assign, wake, reload resume, direct message)
/// uses them; a user-started session never switches models on its own.
pub(super) fn effective_worker_fallbacks(agent: &Agent) -> Vec<String> {
    if !agent.is_swarm_worker() {
        return Vec::new();
    }
    let policy = crate::config::config().agents.failover_policy();
    super::spawn_model_selection::worker_allowed_fallbacks(
        &policy.allowed_models,
        &policy.fallbacks,
    )
}

/// Whether an account-router target is inside the worker model allowlist.
/// A non-worker turn passes an empty list and is unrestricted.
fn worker_target_allowed(target: &FailoverTarget, allowed_models: &[String]) -> bool {
    if allowed_models.is_empty() {
        return true;
    }
    let agents = crate::config::AgentsConfig {
        spawn_allowed_models: allowed_models.to_vec(),
        ..Default::default()
    };
    agents.worker_may_use_model(&target.spec)
}

/// Both the client countdown and the daemon must recheck consent at dispatch.
/// An automatically chosen login is not a manual `/model` account pin.
pub(super) fn apply_automatic_switch(
    agent: &mut Agent,
    spec: &str,
    selection: Option<&RouteSelection>,
) -> anyhow::Result<()> {
    if let Some(reason) = automatic_switch_denial(agent, spec) {
        anyhow::bail!("Auto-switch canceled: {reason}.");
    }
    if agent.provider_handle().name() == "serverless"
        && let Some((method, _)) = spec.split_once(':')
        && jcode_provider_core::oauth_account_label(method).is_some()
    {
        return agent.set_hosted_automatic_failover_model(spec, method);
    }
    match selection {
        Some(selection) => agent.set_route_selection(selection),
        None => agent.set_model(spec),
    }
}

/// Apply `target` to the agent and tell every attached client.
pub(super) fn apply_failover_target(
    agent: &mut Agent,
    target: &FailoverTarget,
    event_tx: &mpsc::UnboundedSender<ServerEvent>,
) -> anyhow::Result<()> {
    if let Some(reason) = automatic_switch_denial(agent, &target.spec) {
        anyhow::bail!("Auto-switch canceled: {reason}.");
    }
    agent.set_turn_failover(&target.spec, target.selection.as_ref())?;
    crate::telemetry::record_model_switch();
    crate::logging::event_info(
        "server_account_failover",
        vec![
            ("target", target.spec.clone()),
            ("model", agent.provider_model()),
            ("provider", agent.provider_name()),
        ],
    );
    emit_model_changed(agent, event_tx);
    let _ = event_tx.send(ServerEvent::ConnectionPhase {
        phase: format!("retrying on {} for this turn only", target.label),
    });
    Ok(())
}

struct TurnFailoverScope<'a> {
    agent: &'a mut Agent,
    events: &'a mpsc::UnboundedSender<ServerEvent>,
}

impl Drop for TurnFailoverScope<'_> {
    fn drop(&mut self) {
        if self.agent.finish_turn_failover() {
            emit_model_changed(self.agent, self.events);
        }
    }
}

pub(super) fn capture_transcript_model(agent: &Agent) -> Option<String> {
    crate::server::harness_listener::federation::governance::observes(agent.session_id())
        .then(|| agent.transcript_model())
}
fn emit_model_changed(agent: &Agent, event_tx: &mpsc::UnboundedSender<ServerEvent>) {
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
}

/// Run a message turn, and when enabled, transparently fail over to the next
/// pool-approved account and retry the same turn on a usage/rate-limit error.
#[cfg(test)]
pub(super) async fn process_message_with_server_failover(
    agent: Arc<Mutex<Agent>>,
    content: &str,
    images: Vec<(String, String)>,
    system_reminder: Option<String>,
    event_tx: mpsc::UnboundedSender<ServerEvent>,
    enabled: bool,
) -> anyhow::Result<()> {
    let lease = agent.lock().await.claim_server_turn()?;
    process_reserved_message_with_server_failover(
        agent,
        &lease,
        content,
        images,
        system_reminder,
        event_tx,
        enabled,
        false,
        None,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn process_reserved_message_with_server_failover(
    agent: Arc<Mutex<Agent>>,
    lease: &crate::agent::TurnLease,
    content: &str,
    images: Vec<(String, String)>,
    system_reminder: Option<String>,
    event_tx: mpsc::UnboundedSender<ServerEvent>,
    enabled: bool,
    reuse_input: bool,
    display_role: Option<crate::session::StoredDisplayRole>,
    queued_client_id: Option<Vec<String>>,
    attachment_data: Option<jcode_session_types::MessageAttachments>,
) -> anyhow::Result<()> {
    let reminder = system_reminder.clone();
    let mut guard = agent.lock().await;
    let attempt_start = guard.message_count();
    if reuse_input {
        let result = guard
            .continue_turn_after_failover(lease, system_reminder, event_tx)
            .await;
        let model = capture_transcript_model(&guard);
        guard.finish_transcript_turn_observed(result.as_ref().err(), model);
        return result;
    }
    let (result, pending) = MessageTurn::new(content, images, system_reminder)
        .with_provenance(display_role, queued_client_id, attachment_data)
        .attempt(&mut guard, lease, event_tx.clone())
        .await;
    let fallbacks = effective_worker_fallbacks(&guard);
    // The routing policy handles account failures for every client, not just
    // the ones that asked for server-side failover.
    let enabled = enabled || (result.is_err() && super::routing_turn::owns_failover(&guard));
    if !enabled && result.is_err() && fallbacks.is_empty() {
        let result = seal_failed_turn(&mut guard, result);
        let model = capture_transcript_model(&guard);
        guard.finish_transcript_turn_observed(result.as_ref().err(), model);
        return result;
    }
    let allowed = effective_worker_allowed_models(&guard);
    let (result, model) = if enabled {
        retry_turn_with_server_failover(
            &mut guard,
            lease,
            result,
            attempt_start,
            reminder.clone(),
            event_tx.clone(),
            &allowed,
        )
        .await
    } else {
        (result, capture_transcript_model(&guard))
    };
    let (result, model) = retry_turn_with_model_fallbacks(
        &mut guard,
        lease,
        result,
        attempt_start,
        pending,
        event_tx.clone(),
        WorkerFallbackPolicy {
            fallbacks: &fallbacks,
            allowed_models: &allowed,
        },
        model,
    )
    .await;
    let result = seal_failed_turn(&mut guard, result);
    guard.finish_transcript_turn_observed(result.as_ref().err(), model);
    result?;
    let reload = is_reload_continuation(guard.session_id(), content, reminder.as_deref());
    run_reserved_followups(&mut guard, lease, event_tx, reload).await
}

/// Server-initiated turn (swarm spawn/assign, wake, headless reload recovery)
/// on an already locked agent. No client runs a countdown for these turns, so
/// the server always applies the account router itself.
pub(super) async fn process_reserved_resume_with_server_failover(
    agent: Arc<Mutex<Agent>>,
    lease: &crate::agent::TurnLease,
    event_tx: mpsc::UnboundedSender<ServerEvent>,
    boundary: Option<&[String]>,
) -> anyhow::Result<crate::agent::ResumeOutcome> {
    let mut guard = agent.lock().await;
    // The interrupted assistant text already ends the transcript; only output
    // produced by this attempt rules out a retry on another route.
    let attempt_start = guard.message_count();
    let attempt_events = event_tx.clone();
    let attempt = super::route_pins::run_effective(&mut guard, async move |agent| {
        Box::pin(agent.resume_interrupted_turn_mpsc(lease, attempt_events, true, boundary)).await
    })
    .await;
    let outcome = attempt
        .as_ref()
        .copied()
        .unwrap_or(crate::agent::ResumeOutcome::Continued);
    if outcome == crate::agent::ResumeOutcome::NothingToResume {
        return Ok(outcome);
    }
    // A failed attempt is retried on another route with the same continuation,
    // never with a new prompt.
    let allowed = effective_worker_allowed_models(&guard);
    let (result, model) = retry_turn_with_server_failover(
        &mut guard,
        lease,
        attempt.map(|_| ()),
        attempt_start,
        None,
        event_tx.clone(),
        &allowed,
    )
    .await;
    let fallbacks = effective_worker_fallbacks(&guard);
    let (result, model) = retry_turn_with_model_fallbacks(
        &mut guard,
        lease,
        result,
        attempt_start,
        None,
        event_tx.clone(),
        WorkerFallbackPolicy {
            fallbacks: &fallbacks,
            allowed_models: &allowed,
        },
        model,
    )
    .await;
    let result = seal_failed_turn(&mut guard, result);
    guard.finish_transcript_turn_observed(result.as_ref().err(), model);
    result?;
    run_reserved_followups(&mut guard, lease, event_tx, true).await?;
    Ok(outcome)
}

#[cfg(test)]
pub(super) async fn process_locked_message_with_server_failover(
    agent: &mut Agent,
    content: &str,
    images: Vec<(String, String)>,
    system_reminder: Option<String>,
    event_tx: mpsc::UnboundedSender<ServerEvent>,
) -> anyhow::Result<()> {
    let lease = agent.claim_server_turn()?;
    process_reserved_locked_message_with_server_failover(
        agent,
        &lease,
        content,
        images,
        system_reminder,
        event_tx,
    )
    .await
}

pub(super) async fn process_reserved_locked_message_with_server_failover(
    agent: &mut Agent,
    lease: &crate::agent::TurnLease,
    content: &str,
    images: Vec<(String, String)>,
    system_reminder: Option<String>,
    event_tx: mpsc::UnboundedSender<ServerEvent>,
) -> anyhow::Result<()> {
    let fallbacks = effective_worker_fallbacks(agent);
    let allowed = effective_worker_allowed_models(agent);
    process_reserved_locked_message_with_swarm_fallbacks(
        agent,
        lease,
        content,
        images,
        system_reminder,
        event_tx,
        &fallbacks,
        &allowed,
    )
    .await
}

/// [`process_reserved_locked_message_with_server_failover`] for swarm workers
/// that also honor `agents.swarm_model_fallbacks`. After the account router has
/// had its chance, provider failures (region/entitlement, auth, transport,
/// quota) can move the turn to the next eligible worker fallback.
///
/// `allowed_models` is the worker's hard model allowlist
/// (`agents.spawn_allowed_models`). When it is non-empty, neither the account
/// router nor the configured fallbacks may move the worker outside it.
#[allow(clippy::too_many_arguments)]
pub(super) async fn process_reserved_locked_message_with_swarm_fallbacks(
    agent: &mut Agent,
    lease: &crate::agent::TurnLease,
    content: &str,
    images: Vec<(String, String)>,
    system_reminder: Option<String>,
    event_tx: mpsc::UnboundedSender<ServerEvent>,
    fallbacks: &[String],
    allowed_models: &[String],
) -> anyhow::Result<()> {
    agent.validate_server_turn(lease)?;
    let reminder = system_reminder.clone();
    let attempt_start = agent.message_count();
    let (result, pending) = MessageTurn::new(content, images, system_reminder)
        .attempt(agent, lease, event_tx.clone())
        .await;
    let (result, model) = retry_turn_with_server_failover(
        agent,
        lease,
        result,
        attempt_start,
        reminder.clone(),
        event_tx.clone(),
        allowed_models,
    )
    .await;
    let (result, model) = retry_turn_with_model_fallbacks(
        agent,
        lease,
        result,
        attempt_start,
        pending,
        event_tx.clone(),
        WorkerFallbackPolicy {
            fallbacks,
            allowed_models,
        },
        model,
    )
    .await;
    let result = seal_failed_turn(agent, result);
    agent.finish_transcript_turn_observed(result.as_ref().err(), model);
    result?;
    let reload = is_reload_continuation(agent.session_id(), content, reminder.as_deref());
    run_reserved_followups(agent, lease, event_tx, reload).await
}

fn seal_failed_turn(agent: &mut Agent, result: anyhow::Result<()>) -> anyhow::Result<()> {
    if result.is_err() {
        agent.seal_ended_turn_tools();
    }
    result
}

/// Route identity of a fallback selection.
///
/// `claude-oauth:opus` and `claude-api:opus` are the same model on two
/// credential routes, and only one of them may be out of quota, so a repeat is
/// decided on the route as well as the model.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FallbackTarget {
    route: Option<String>,
    model: String,
}

impl FallbackTarget {
    /// Parse a `route:model` spec or a `model@route-pin` selection.
    fn parse(spec: &str) -> Self {
        let spec = spec.trim();
        let (route, model) = match spec.split_once(':') {
            Some((route, model)) if !route.trim().is_empty() && !model.trim().is_empty() => {
                (Some(route), model)
            }
            _ => (None, spec),
        };
        // An explicit provider pin (`model@openai`) is a route identity too.
        let (route, model) = match model.split_once('@') {
            Some((model, pin)) if !pin.trim().is_empty() && !model.trim().is_empty() => {
                (Some(pin), model)
            }
            _ => (route, model),
        };
        Self {
            route: route.map(normalize_route),
            model: model.trim().to_string(),
        }
    }

    /// Whether this target already covers `candidate`, so attempting the
    /// candidate could not reach a route that has not been tried.
    fn covers(&self, candidate: &Self) -> bool {
        if self.model != candidate.model {
            return false;
        }
        match (self.route.as_deref(), candidate.route.as_deref()) {
            (Some(tried), Some(next)) => same_route(tried, next),
            // A spec without a route re-uses whatever route is active.
            (_, None) => true,
            // The active route is unknown, so an explicit route may differ.
            (None, Some(_)) => false,
        }
    }
}

/// Whether two route names select the same credential route. The vocabularies
/// overlap (`claude` is the OAuth route in automatic mode, `claude-api` and
/// `anthropic-api` both name the API key), so compare canonically.
fn same_route(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    match (
        jcode_provider_core::AuthRoute::parse(left),
        jcode_provider_core::AuthRoute::parse(right),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

/// Compare route names without their account suffix (`claude-oauth@work`) or
/// provider profile (`openai-compatible:nvidia-nim`).
fn normalize_route(route: &str) -> String {
    let route = route.split_once(':').map_or(route, |(base, _)| base);
    let route = route.split_once('@').map_or(route, |(base, _)| base);
    route.trim().to_ascii_lowercase()
}

/// The model and route the agent is running right now.
fn current_target(agent: &Agent) -> FallbackTarget {
    let mut target = FallbackTarget::parse(&agent.provider_model());
    if target.route.is_none() {
        target.route = [
            agent.session_route_api_method(),
            agent.session_provider_key(),
        ]
        .into_iter()
        .flatten()
        .map(|method| normalize_route(&method))
        .find(|route| !route.is_empty());
    }
    target
}

struct WorkerFallbackPolicy<'a> {
    fallbacks: &'a [String],
    allowed_models: &'a [String],
}

fn is_policy_rejection(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    [
        "cyber_policy",
        "content_policy_violation",
        "policy_violation",
    ]
    .iter()
    .any(|code| error.contains(code))
}

/// While the turn keeps failing, switch to each configured fallback model in
/// order (skipping the model already in use) and retry the same turn.
#[allow(clippy::too_many_arguments)]
async fn retry_turn_with_model_fallbacks(
    agent: &mut Agent,
    lease: &crate::agent::TurnLease,
    result: anyhow::Result<()>,
    attempt_start: usize,
    pending: Option<MessageTurn<'_>>,
    event_tx: mpsc::UnboundedSender<ServerEvent>,
    policy: WorkerFallbackPolicy<'_>,
    model_in: Option<String>,
) -> (anyhow::Result<()>, Option<String>) {
    if result
        .as_ref()
        .is_err_and(|error| error.is::<super::route_pins::PinFailure>())
    {
        return (result, model_in);
    }
    if result.is_ok() {
        return (result, model_in);
    }
    let scope = TurnFailoverScope {
        agent,
        events: &event_tx,
    };
    let result = try_model_fallbacks(
        scope.agent,
        lease,
        result,
        attempt_start,
        pending,
        scope.events,
        policy,
    )
    .await;
    let served = match scope.agent.turn_failover.is_some() {
        true => capture_transcript_model(scope.agent).or(model_in),
        false => model_in,
    };
    (result, served)
}
async fn try_model_fallbacks(
    agent: &mut Agent,
    lease: &crate::agent::TurnLease,
    result: anyhow::Result<()>,
    mut attempt_start: usize,
    mut pending: Option<MessageTurn<'_>>,
    event_tx: &mpsc::UnboundedSender<ServerEvent>,
    WorkerFallbackPolicy {
        fallbacks,
        allowed_models,
    }: WorkerFallbackPolicy<'_>,
) -> anyhow::Result<()> {
    let Err(first_error) = result else {
        return Ok(());
    };
    let mut failure = crate::util::format_error_chain(&first_error);
    if fallbacks.is_empty()
        || first_error.chain().any(|cause| {
            matches!(
                cause.downcast_ref::<jcode_base::routing_service::RouteError>(),
                Some(jcode_base::routing_service::RouteError::Cancelled)
            )
        })
        || first_error.is::<crate::agent::UncheckpointedNativeTool>()
        || is_policy_rejection(&failure)
        || jcode_base::egress::RequiredProxyUnavailable::from_error(&first_error).is_some()
        || attempt_produced_reply(agent, attempt_start)
    {
        return Err(first_error);
    }
    // Defence in depth: the spawn path already filters the configured
    // fallbacks, but a config change mid-turn must not leak a model outside the
    // worker allowlist.
    let fallbacks =
        super::spawn_model_selection::worker_allowed_fallbacks(allowed_models, fallbacks);
    let mut tried: Vec<FallbackTarget> = vec![current_target(agent)];

    for fallback in &fallbacks {
        let candidate = FallbackTarget::parse(fallback);
        if crate::config::Config::load()
            .provider
            .failover_model_excluded(&candidate.model)
        {
            crate::logging::warn(&format!(
                "Swarm failover: excluded fallback {fallback:?} by provider.failover_excluded_models"
            ));
            continue;
        }
        if candidate.model.is_empty() || tried.iter().any(|target| target.covers(&candidate)) {
            continue;
        }
        let limit_event = usage_limit_event(agent, &failure, "failed_over", Some(fallback));
        if let Err(switch_error) = agent.set_turn_failover(fallback, None) {
            crate::logging::warn(&format!(
                "Swarm fallback model {fallback} unavailable: {switch_error}"
            ));
            // No request was made on this route, so it stays untried: a later
            // candidate that reaches it again must still get its chance.
            continue;
        }
        let pending_tokens = pending
            .as_ref()
            .map_or(0, |turn| turn.pending_tokens(agent));
        match routing_turn::before_turn(agent, event_tx, pending_tokens).await {
            Ok(routing_turn::RoutingAdmission::Ready) => {}
            Ok(routing_turn::RoutingAdmission::Cancelled) => return Ok(()),
            Err(error) => {
                crate::logging::warn(&format!("Swarm fallback {fallback} skipped: {error:#}"));
                continue;
            }
        }
        if let Err(error) = agent.enforce_worker_request() {
            crate::logging::warn(&format!("Swarm fallback {fallback} refused: {error:#}"));
            continue;
        }
        if let Some(event) = limit_event {
            let _ = event_tx.send(event);
        }
        tried.push(candidate);
        agent.log_turn_failover(&failure);
        emit_model_changed(agent, event_tx);
        let _ = event_tx.send(ServerEvent::ConnectionPhase {
            phase: format!("retrying on fallback {fallback} for this turn only"),
        });
        attempt_start = agent.message_count();
        let result = match pending.take() {
            Some(turn) => turn.run_admitted(agent, lease, event_tx.clone()).await,
            None => {
                let result = agent
                    .continue_turn_after_failover(lease, None, event_tx.clone())
                    .await;
                if result.is_ok() {
                    routing_turn::after_turn(agent);
                }
                result
            }
        };
        let Err(error) = result else {
            return Ok(());
        };
        failure = crate::util::format_error_chain(&error);
        crate::logging::warn(&format!("Swarm fallback {fallback} failed: {failure}"));
        if attempt_produced_reply(agent, attempt_start) {
            return Err(error);
        }
        if is_policy_rejection(&failure)
            || error.is::<crate::agent::UncheckpointedNativeTool>()
            || jcode_base::egress::RequiredProxyUnavailable::from_error(&error).is_some()
        {
            return Err(error);
        }
    }
    Err(first_error
        .context("Automatic failover exhausted or excluded by provider.failover_excluded_models"))
}

/// A server wake has no local user echo. Persist it as a context entry and
/// publish its delivery before streaming, including when receipt notifications
/// were disabled. Failover retries reuse that entry rather than publishing it
/// again.
pub(super) async fn process_reserved_locked_context_with_server_failover(
    agent: &mut Agent,
    lease: &crate::agent::TurnLease,
    input: crate::wake_store::WakeInput,
    delivery_ids: Option<Vec<String>>,
    event_tx: mpsc::UnboundedSender<ServerEvent>,
) -> anyhow::Result<()> {
    agent.validate_server_turn(lease)?;
    let content = input.message.as_str();
    let images = input.images;
    let system_reminder = input.system_reminder;
    let display_role = input
        .display_role
        .unwrap_or(crate::session::StoredDisplayRole::System);
    let reminder = system_reminder.clone();
    let attempt_start = agent.message_count();
    let attempt_events = event_tx.clone();
    let result = super::route_pins::run_effective(agent, async move |agent| {
        Box::pin(agent.run_reserved_streaming_mpsc(
            lease,
            content,
            images,
            system_reminder,
            attempt_events,
            Some(display_role),
            delivery_ids,
            None,
        ))
        .await
    })
    .await;
    if result.is_ok() {
        crate::runtime_memory_log::emit_event(
            crate::runtime_memory_log::RuntimeMemoryLogEvent::new(
                "turn_completed",
                "message_turn_finished",
            )
            .with_session_id(agent.session_id().to_string())
            .force_attribution(),
        );
        crate::process_memory::release_retained_heap_debounced(
            "server_turn_completed",
            std::time::Duration::from_secs(30),
        );
    }
    let allowed = effective_worker_allowed_models(agent);
    let (result, model) = retry_turn_with_server_failover(
        agent,
        lease,
        result,
        attempt_start,
        reminder.clone(),
        event_tx.clone(),
        &allowed,
    )
    .await;
    let fallbacks = effective_worker_fallbacks(agent);
    let (result, model) = retry_turn_with_model_fallbacks(
        agent,
        lease,
        result,
        attempt_start,
        None,
        event_tx.clone(),
        WorkerFallbackPolicy {
            fallbacks: &fallbacks,
            allowed_models: &allowed,
        },
        model,
    )
    .await;
    let result = seal_failed_turn(agent, result);
    agent.finish_transcript_turn_observed(result.as_ref().err(), model);
    result?;
    let reload = is_reload_continuation(agent.session_id(), content, reminder.as_deref());
    run_reserved_followups(agent, lease, event_tx, reload).await
}

fn is_reload_continuation(session_id: &str, content: &str, reminder: Option<&str>) -> bool {
    if reminder.is_some_and(|text| {
        text == crate::tool::selfdev::ReloadContext::interrupted_session_continuation_message()
            || text.starts_with("Reload complete. Resuming your task.\n\n")
    }) {
        return true;
    }
    [reminder, Some(content)].into_iter().flatten().any(|text| {
        !text.is_empty()
            && super::reload_recovery::is_delivered_continuation(session_id, text).unwrap_or(false)
    })
}

/// [`process_locked_message_with_server_failover`] for callers holding an
/// `Arc<Mutex<Agent>>`.
#[cfg(test)]
pub(super) async fn process_server_initiated_message(
    agent: Arc<Mutex<Agent>>,
    content: &str,
    images: Vec<(String, String)>,
    system_reminder: Option<String>,
    event_tx: mpsc::UnboundedSender<ServerEvent>,
) -> anyhow::Result<()> {
    let mut guard = agent.lock().await;
    process_locked_message_with_server_failover(
        &mut guard,
        content,
        images,
        system_reminder,
        event_tx,
    )
    .await
}

/// Whether the failed attempt that began at `attempt_start` messages already
/// persisted assistant output. A resumed turn may end on the interrupted
/// assistant text from before the restart; that is not this attempt's reply.
fn attempt_produced_reply(agent: &Agent, attempt_start: usize) -> bool {
    agent.message_count() > attempt_start
        && agent.last_message_role() != Some(crate::message::Role::User)
}

pub(super) async fn run_reserved_followups(
    agent: &mut Agent,
    lease: &crate::agent::TurnLease,
    event_tx: mpsc::UnboundedSender<ServerEvent>,
    reload_continuation: bool,
) -> anyhow::Result<()> {
    use super::runtime_ssh_loops::{
        apply_effects, decide_followup, initialize_remote_session, maybe_flag_sync_wait,
        merge_live_background_tasks, pause_followups, record_followup, snapshot,
        turn_had_tool_calls,
    };
    use crate::reminder_queue::{self as reminders, Snapshot};
    use crate::todo::followup::FollowUpKind;
    let clear_todo = |session: &str| reminders::remove_subject(session, "todo");
    agent.validate_server_turn(lease)?;
    let session_id = agent.session_id().to_string();
    initialize_remote_session(&session_id, crate::config::config().features.auto_poke)?;
    agent.start_auto_poke_tracking(false);
    // Bound retries by unchanged todo state, not total productive turns. A long
    // cloud campaign can legitimately make progress across hundreds of turns.
    // The persisted policy still limits no-progress retries and quality gates.
    loop {
        if lease.was_interrupted(&agent.graceful_shutdown_signal())
            || crate::turn_activity::session_is_stopped(&session_id)
        {
            return Ok(());
        }
        let mut snapshot = snapshot(&session_id)?;
        maybe_flag_sync_wait(agent, &session_id, &snapshot, &event_tx)?;
        let live = crate::background::global()
            .list()
            .await
            .into_iter()
            .filter(|task| {
                task.session_id == session_id
                    && matches!(task.status, crate::bus::BackgroundTaskStatus::Running)
            })
            .map(|task| task.task_id)
            .collect();
        merge_live_background_tasks(&mut snapshot, live);
        snapshot.running_swarm_members =
            super::swarm_working_members::running_members_for(&session_id).await;
        merge_live_background_tasks(
            &mut snapshot,
            super::pending_await_members_for_session(&session_id)
                .into_iter()
                .map(|state| state.dependency_id())
                .collect(),
        );
        // The daemon has all dependency IDs. Do not treat unrelated workers or
        // awaits as a reason to skip an actionable todo.
        snapshot.pending_swarm_await = Some(false);
        let decision = if !reload_continuation && agent.auto_poke_stopped() {
            crate::todo::followup::Decision {
                notice: Some(crate::todo::TOOL_FREE_POKE_NOTICE.into()),
                ..Default::default()
            }
        } else {
            decide_followup(&session_id, &snapshot, reload_continuation)?
        };
        if !decision.effects.mark_long_session_review_delivered {
            apply_effects(&session_id, &decision.effects)?;
        }
        let Some(followup) = decision.follow_up else {
            if !reload_continuation && !snapshot.has_actionable_todos() {
                clear_todo(&session_id);
            }
            if let Some(notice) = decision.notice {
                crate::logging::info(&format!(
                    "Remote continuation paused for session {session_id}: {notice}"
                ));
                if let Err(error) = event_tx.send(ServerEvent::Notification {
                    from_session: "runtime".into(),
                    from_name: Some("cloud continuation".into()),
                    notification_type: crate::protocol::NotificationType::Message {
                        scope: Some("runtime".into()),
                        channel: None,
                        tldr: None,
                    },
                    message: notice,
                }) {
                    crate::logging::debug(&format!(
                        "Could not broadcast remote continuation pause for {session_id}: {error}"
                    ));
                }
            }
            return Ok(());
        };
        if matches!(
            followup.kind,
            FollowUpKind::IncompleteTodos | FollowUpKind::LongSessionReview
        ) {
            let (subject, summary) = if followup.kind == FollowUpKind::IncompleteTodos {
                let count = snapshot
                    .todos
                    .iter()
                    .filter(|todo| crate::todo::is_incomplete_todo(todo))
                    .count();
                ("todo", format!("{count} open"))
            } else {
                ("todo-review", "review the plan".into())
            };
            reminders::register(
                &session_id,
                subject.into(),
                Snapshot::Todo {
                    summary,
                    text: followup.message,
                },
            );
            return Ok(());
        }
        clear_todo(&session_id);
        // Publish continuation as progress, never a terminal event. Every
        // observer sees the same harness decision without dispatching a poke.
        let _ = event_tx.send(ServerEvent::Notification {
            from_session: "runtime".into(),
            from_name: Some("daemon continuation".into()),
            notification_type: crate::protocol::NotificationType::Message {
                scope: Some("runtime".into()),
                channel: None,
                tldr: None,
            },
            message: followup.notice.clone(),
        });
        crate::logging::info(&format!(
            "AUTO_POKE_DECISION owner=daemon session={session_id} action=continue kind={:?}",
            followup.kind
        ));
        // Persisted budgets are committed before the request. A daemon restart
        // cannot turn a failing continuation into an unlimited retry loop.
        agent.start_auto_poke_tracking(true);
        let messages_before = agent.message_count();
        let (result, _) =
            super::turn_execution::MessageTurn::new(&followup.message, Vec::new(), None)
                .with_provenance(
                    Some(crate::session::StoredDisplayRole::AutomaticWake(
                        jcode_session_types::WakeKind::TodoContinuation.into(),
                    )),
                    None,
                    None,
                )
                .attempt(agent, lease, event_tx.clone())
                .await;
        let allowed_models = effective_worker_allowed_models(agent);
        let (result, model) = retry_turn_with_server_failover(
            agent,
            lease,
            result,
            messages_before,
            None,
            event_tx.clone(),
            &allowed_models,
        )
        .await;
        agent.finish_transcript_turn_observed(result.as_ref().err(), model);
        if result.is_ok() {
            // A poke that made no tool calls changed nothing. Block repeats of
            // the same open state instead of looping on "nothing to do".
            let had_tool_calls = turn_had_tool_calls(agent.iter_messages_since(messages_before));
            record_followup(&session_id, had_tool_calls)?;
        }
        if let Err(error) = &result {
            pause_followups(&session_id, error)?;
        }
        result?;
    }
}

/// Given the result of a turn attempt, switch to the next pool-approved
/// account and re-run the same turn while it keeps failing with a
/// usage/rate-limit error. `attempt_start` is the message count before the
/// failed attempt.
pub(super) async fn retry_turn_with_server_failover(
    agent: &mut Agent,
    lease: &crate::agent::TurnLease,
    mut result: anyhow::Result<()>,
    mut attempt_start: usize,
    reminder: Option<String>,
    event_tx: mpsc::UnboundedSender<ServerEvent>,
    allowed_models: &[String],
) -> (anyhow::Result<()>, Option<String>) {
    if let Err(error) = agent.validate_server_turn(lease) {
        return (Err(error), None);
    }
    let scope = TurnFailoverScope {
        agent,
        events: &event_tx,
    };
    let agent = &mut *scope.agent;
    let mut attempts = 0;
    let mut attempted_accounts = std::collections::HashSet::new();
    while let Err(error) = &result {
        if attempts >= MAX_SERVER_FAILOVERS
            || error.is::<super::route_pins::PinFailure>()
            || error.is::<jcode_base::routing_service::RouteError>()
            || error.is::<crate::agent::UncheckpointedNativeTool>()
            || jcode_base::egress::RequiredProxyUnavailable::from_error(error).is_some()
        {
            break;
        }
        let message = crate::util::format_error_chain(error);
        if is_policy_rejection(&message) {
            break;
        }
        // Only retry a turn whose failed attempt produced no assistant output.
        // Never re-ask after the model already produced a partial reply.
        if attempt_produced_reply(agent, attempt_start) {
            break;
        }
        // With routing in `auto` mode the policy owns account choice, so the
        // pool rotation below stays out of the way for covered providers.
        match super::routing_turn::on_failure(agent, &message, &event_tx).await {
            Some(super::routing_turn::FailureRoute::Retry) => {
                attempts += 1;
                attempt_start = agent.message_count();
                result = agent
                    .continue_turn_after_failover(lease, reminder.clone(), event_tx.clone())
                    .await;
                continue;
            }
            Some(super::routing_turn::FailureRoute::Surface(context)) => {
                if let Some(context) = context {
                    result = result.map_err(|error| error.context(context));
                }
                break;
            }
            None => {}
        }
        let Some(target) = pick_fresh_failover_target(agent, &message, &mut attempted_accounts)
        else {
            if crate::provider::parse_failover_prompt_message(&message).is_none()
                && error_wants_failover(&message)
                && crate::config::Config::load()
                    .provider
                    .cross_provider_failover
                    == crate::config::CrossProviderFailoverMode::Countdown
            {
                result = result.map_err(|error| error.context("Automatic failover has no eligible route; use /login to restore access or /model to switch explicitly"));
            }
            break;
        };
        // A worker may only ever move inside its allowlist, even when the
        // account router found a pool-approved route outside it.
        if !worker_target_allowed(&target, allowed_models) {
            crate::logging::warn(&format!(
                "Server account failover: refusing {} for a worker outside agents.spawn_allowed_models",
                target.spec
            ));
            break;
        }
        let limit_event = usage_limit_event(agent, &message, "failed_over", Some(&target.label));
        if let Err(switch_error) = apply_failover_target(agent, &target, &event_tx) {
            crate::logging::warn(&format!(
                "Server account failover to {} failed: {switch_error}",
                target.spec
            ));
            break;
        }
        agent.log_turn_failover(&message);
        if let Some(event) = limit_event {
            let _ = event_tx.send(event);
        }
        attempts += 1;
        attempt_start = agent.message_count();
        result = agent
            .continue_turn_after_failover(lease, reminder.clone(), event_tx.clone())
            .await;
    }
    let served = capture_transcript_model(scope.agent);
    (result, served)
}

#[cfg(test)]
#[path = "turn_failover_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "turn_failover_membership_tests.rs"]
mod membership_tests;

#[cfg(test)]
#[path = "turn_routing_failover_tests.rs"]
mod routing_tests;

#[cfg(test)]
#[path = "worker_failover_tests.rs"]
mod worker_tests;
