use crate::agent::Agent;

/// Route identity of a fallback selection.
///
/// `claude-oauth:opus` and `claude-api:opus` are the same model on two
/// credential routes, and only one of them may be out of quota, so a repeat is
/// decided on the route as well as the model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FallbackTarget {
    route: Option<String>,
    pub(super) model: String,
}

impl FallbackTarget {
    /// Parse a `route:model` spec or a `model@route-pin` selection.
    pub(super) fn parse(spec: &str) -> Self {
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
    pub(super) fn covers(&self, candidate: &Self) -> bool {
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
pub(super) fn current_target(agent: &Agent) -> FallbackTarget {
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

pub(super) struct WorkerFallbackPolicy<'a> {
    pub(super) fallbacks: &'a [String],
    pub(super) allowed_models: &'a [String],
}

pub(super) fn is_policy_rejection(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    [
        "cyber_policy",
        "content_policy_violation",
        "policy_violation",
    ]
    .iter()
    .any(|code| error.contains(code))
}
