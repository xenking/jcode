use crate::agent::Agent;
use crate::protocol::{RoutingIntentAction, RoutingRoutePin, RoutingRoutePinScope, ServerEvent};
use crate::provider::{Provider, RouteSelection};
use anyhow::{Context, Result, bail, ensure};
use jcode_provider_core::{ResolvedCredential, RuntimeKey};
use jcode_routing_policy::AccountId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Pins {
    sessions: BTreeMap<String, RoutingRoutePin>,
    server: Option<RoutingRoutePin>,
}

impl Pins {
    fn load(path: &Path, now: u64) -> Result<Self> {
        let mut pins: Self = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("Invalid route pin store")?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(err) => return Err(err).context("Could not read route pin store"),
        };
        pins.sessions
            .retain(|_, pin| pin.expires_at.is_none_or(|until| now < until));
        if pins
            .server
            .as_ref()
            .is_some_and(|pin| pin.expires_at.is_none_or(|until| now >= until))
        {
            pins.server = None;
        }
        Ok(pins)
    }

    fn effective(&self, session: &str) -> Option<&RoutingRoutePin> {
        self.sessions.get(session).or(self.server.as_ref())
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn store_path() -> Result<std::path::PathBuf> {
    Ok(crate::storage::jcode_dir()?.join("route-pins.json"))
}

static EDITS: Mutex<()> = Mutex::new(());

pub(super) fn effective(session: &str) -> Result<Option<RoutingRoutePin>> {
    Ok(Pins::load(&store_path()?, now())?
        .effective(session)
        .cloned())
}

pub(super) fn reply(
    id: u64,
    session: &str,
    provider: &dyn Provider,
    allow_server_change: bool,
    action: RoutingIntentAction,
) -> ServerEvent {
    match apply(session, provider, allow_server_change, action) {
        Ok(pin) => ServerEvent::RoutePinStatus { id, pin },
        Err(error) => ServerEvent::Error {
            id,
            message: error.to_string(),
            retry_after_secs: None,
        },
    }
}

fn apply(
    session: &str,
    provider: &dyn Provider,
    allow_server_change: bool,
    action: RoutingIntentAction,
) -> Result<Option<RoutingRoutePin>> {
    apply_at(
        &store_path()?,
        now(),
        session,
        provider,
        allow_server_change,
        action,
    )
}

fn apply_at(
    path: &Path,
    at: u64,
    session: &str,
    provider: &dyn Provider,
    allow_server_change: bool,
    action: RoutingIntentAction,
) -> Result<Option<RoutingRoutePin>> {
    use RoutingIntentAction::*;
    use RoutingRoutePinScope::{Server, Session};

    ensure!(
        allow_server_change || !action.changes_server_route_pin(),
        "A host-authorized connection is required to change the server route pin"
    );
    let mutating = !matches!(action, RoutePinStatus | RoutePinStatusForServer);
    let _edit = mutating.then(|| EDITS.lock().unwrap_or_else(|err| err.into_inner()));
    let mut pins = Pins::load(path, at)?;
    let resulting_scope = match action {
        PinRoute {
            model,
            provider: name,
            api_method,
            account,
            duration_secs,
        } => {
            let pin = make_pin(
                provider,
                model,
                name,
                api_method,
                account,
                Session,
                duration_secs,
                at,
            )?;
            pins.sessions.insert(session.to_owned(), pin);
            Session
        }
        PinRouteForServer {
            model,
            provider: name,
            api_method,
            account,
            duration_secs,
        } => {
            let pin = make_pin(
                provider,
                model,
                name,
                api_method,
                account,
                Server,
                Some(duration_secs),
                at,
            )?;
            pins.server = Some(pin);
            Server
        }
        UnpinRoute => {
            pins.sessions.remove(session);
            Session
        }
        UnpinRouteForServer => {
            pins.server = None;
            Server
        }
        RoutePinStatus => Session,
        RoutePinStatusForServer => Server,
        _ => bail!("Expected a route pin action"),
    };
    if mutating {
        crate::storage::assert_not_real_home(path);
        crate::storage::write_json_secret(path, &pins).context("Could not save route pin")?;
    }
    Ok(match resulting_scope {
        Session => pins.effective(session).cloned(),
        Server => pins.server,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "route fields come from the shared wire action"
)]
fn make_pin(
    provider: &dyn Provider,
    model: String,
    name: String,
    api_method: String,
    account: String,
    scope: RoutingRoutePinScope,
    duration_secs: Option<u64>,
    at: u64,
) -> Result<RoutingRoutePin> {
    let expires_at = duration_secs
        .map(|secs| {
            ensure!(secs > 0, "Route pin duration must be positive");
            at.checked_add(secs)
                .context("Route pin duration is too large")
        })
        .transpose()?;
    let mut pin = RoutingRoutePin {
        model,
        provider: name,
        api_method,
        account,
        scope,
        expires_at,
    };
    let selection = catalog_selection(provider, &pin)?;
    pin.provider.clone_from(&selection.provider_label);
    let _ = bind(provider, &pin, &selection)?;
    Ok(pin)
}

fn catalog_selection(provider: &dyn Provider, pin: &RoutingRoutePin) -> Result<RouteSelection> {
    let mut routes = provider.model_routes().into_iter().filter(|route| {
        route.available
            && route.model == pin.model
            && (pin.provider.is_empty() || route.provider == pin.provider)
            && route.api_method == pin.api_method
            && route
                .account
                .as_ref()
                .is_none_or(|account| account == &pin.account)
    });
    let route = routes
        .next()
        .context("The exact model route is not available in this server's catalog")?;
    ensure!(
        routes.all(|other| other.provider == route.provider && other.account == route.account),
        "The model route is ambiguous in this server's catalog"
    );
    Ok(RouteSelection::from_model_route(&route))
}

fn bind(
    provider: &dyn Provider,
    pin: &RoutingRoutePin,
    selection: &RouteSelection,
) -> Result<Arc<dyn Provider>> {
    let account = AccountId::parse(&pin.account).context("Invalid route pin account")?;
    match &selection.runtime_key {
        RuntimeKey::ClaudeOAuth | RuntimeKey::OpenAIOAuth => {
            let source = if matches!(selection.runtime_key, RuntimeKey::ClaudeOAuth) {
                "claude"
            } else {
                "openai"
            };
            ensure!(
                account.provider() == source
                    && selection.account_label().is_some()
                    && selection.account_label() == account.label(),
                "Pin requires the exact saved OAuth account from the model route"
            );
        }
        RuntimeKey::AnthropicApiKey => {
            ensure!(
                matches!(account.as_str(), "anthropic-api" | "claude"),
                "Account does not match the Anthropic API route"
            );
        }
        RuntimeKey::OpenAIApiKey => {
            ensure!(
                matches!(account.as_str(), "openai-api" | "openai"),
                "Account does not match the OpenAI API route"
            );
        }
        RuntimeKey::OpenAiCompatible {
            profile_id: Some(profile),
        } => {
            ensure!(
                account.provider() == profile,
                "Account does not belong to the selected provider profile"
            );
        }
        _ => bail!("This model route does not support an exact credential pin"),
    }

    let fork = provider.fork_for_route_pin(selection)?;
    ensure!(
        fork.model() == pin.model,
        "The provider did not select the requested model"
    );
    match &selection.runtime_key {
        RuntimeKey::ClaudeOAuth | RuntimeKey::OpenAIOAuth => {
            ensure!(
                fork.oauth_account_label().as_deref() == account.label()
                    && fork.active_resolved_credential() == Some(ResolvedCredential::Oauth),
                "The provider did not bind the requested OAuth credential"
            );
        }
        RuntimeKey::AnthropicApiKey | RuntimeKey::OpenAIApiKey => {
            ensure!(
                fork.active_resolved_credential() == Some(ResolvedCredential::ApiKey),
                "The provider did not bind the requested API key"
            );
        }
        RuntimeKey::OpenAiCompatible { .. } => {
            fork.set_api_key_account(account.label())?;
            ensure!(
                fork.serving_api_key_account().as_deref() == Some(account.as_str()),
                "The provider did not bind the requested API key account"
            );
        }
        _ => unreachable!("unsupported route rejected before binding"),
    }
    fork.set_automatic_account_failover(false);
    fork.set_speed_mode(jcode_provider_core::SpeedMode::Standard)?;
    Ok(fork)
}

/// A route pin is a serving override, not a mutation of the selected route.
struct ActiveTurn<'a>(&'a mut Agent);

impl<'a> ActiveTurn<'a> {
    fn start(agent: &'a mut Agent, pin: &RoutingRoutePin) -> Result<Self> {
        let provider = agent.provider_handle();
        let selection = catalog_selection(provider.as_ref(), pin)?;
        let fork = agent.pinned_provider(pin, |provider| bind(provider, pin, &selection))?;
        agent.set_pinned_turn_route(fork, &selection)?;
        Ok(Self(agent))
    }
}

impl Drop for ActiveTurn<'_> {
    fn drop(&mut self) {
        self.0.finish_turn_failover();
    }
}

#[derive(Debug)]
pub(super) struct PinFailure(pub anyhow::Error);

impl std::fmt::Display for PinFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use jcode_session_types::routing::ROUTE_PIN_STOPPED_PREFIX;
        write!(
            f,
            "{ROUTE_PIN_STOPPED_PREFIX}{}. Change or unpin the route to try another account",
            self.0
        )
    }
}

impl std::error::Error for PinFailure {}

pub(super) async fn run_pinned<T>(
    agent: &mut Agent,
    pin: &RoutingRoutePin,
    run: impl AsyncFnOnce(&mut Agent) -> Result<T>,
) -> Result<T> {
    use jcode_provider_core::ModelRouteApiMethod;
    use jcode_routing_policy::config::AccountKind;
    let (policy_account, default_kind) = match ModelRouteApiMethod::parse(&pin.api_method) {
        ModelRouteApiMethod::ClaudeOAuth | ModelRouteApiMethod::OpenAIOAuth => {
            (&*pin.account, AccountKind::Subscription)
        }
        ModelRouteApiMethod::AnthropicApiKey => ("claude", AccountKind::Metered),
        ModelRouteApiMethod::OpenAIApiKey => ("openai", AccountKind::Metered),
        _ => (&*pin.account, AccountKind::Metered),
    };
    let account = AccountId::parse(policy_account)
        .context("Invalid route pin account")
        .map_err(PinFailure)?;
    jcode_base::routing_service::global()
        .admit_exact_pin(
            &account,
            &pin.model,
            super::routing_turn::role_of(agent),
            default_kind,
        )
        .await
        .map_err(PinFailure)?;
    let mut scope = ActiveTurn::start(agent, pin).map_err(PinFailure)?;
    jcode_provider_core::with_pinned_worker_request(true, run(&mut scope.0))
        .await
        .map_err(|error| PinFailure(error).into())
}

pub(super) async fn run_effective<T>(
    agent: &mut Agent,
    run: impl AsyncFnOnce(&mut Agent) -> Result<T>,
) -> Result<T> {
    match effective(agent.session_id()).map_err(PinFailure)? {
        Some(pin) => run_pinned(agent, &pin, run).await,
        None => {
            agent.clear_pinned_provider();
            run(agent).await
        }
    }
}

pub async fn run_unattached_routed<T>(
    agent: &mut Agent,
    run: impl AsyncFnOnce(&mut Agent, bool) -> Result<T>,
) -> Result<T> {
    match effective(agent.session_id()).map_err(PinFailure)? {
        Some(pin) => run_pinned(agent, &pin, async move |agent| run(agent, true).await).await,
        None => {
            agent.clear_pinned_provider();
            super::routing_turn::route_unattached_turn(agent).await?;
            run(agent, false).await
        }
    }
}

#[cfg(test)]
#[path = "route_pins_tests.rs"]
mod tests;
