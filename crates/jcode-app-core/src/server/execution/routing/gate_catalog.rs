use crate::agent::Agent;
use crate::provider::{ModelRoute, RouteSelection};
use jcode_base::routing_service::GateRoute;
use jcode_routing_policy::AccountId;

/// The picker catalog supplies the model, runtime and auth method. Labelled
/// key profiles have a shared catalog, so only expand their real saved keys.
pub(super) fn routes(agent: &Agent, source: &str, prompt_tokens: usize) -> Vec<GateRoute> {
    let provider = agent.provider_handle();
    let current_model = agent.provider_model();
    let current_window = agent.provider_context_window();
    let routes = crate::provider::model_subset::offered_routes(provider.model_routes());
    let saved = jcode_base::routing_view::current_saved_accounts();
    routes
        .iter()
        .filter(|route| route.available)
        .flat_map(|route| {
            let current_model = &current_model;
            accounts(route, &saved)
                .into_iter()
                .filter_map(move |account| {
                    let window = crate::provider_catalog::openai_compatible_profile_context_limit(
                        account.provider(),
                        &route.model,
                    )
                    .or_else(|| {
                        crate::provider::context_limit_for_model_with_provider(
                            &route.model,
                            Some(account.provider()),
                        )
                    })
                    .or_else(|| {
                        (route.model == *current_model && source == account.provider())
                            .then_some(current_window)
                    })?;
                    (prompt_tokens < window).then(|| GateRoute {
                        account,
                        selection: RouteSelection::from_model_route(route),
                    })
                })
        })
        .collect()
}

fn accounts(
    route: &ModelRoute,
    saved: &[jcode_base::routing_view::SavedAccount],
) -> Vec<AccountId> {
    let Some(key) = jcode_provider_core::route_pool_key(&route.api_method) else {
        return Vec::new();
    };
    // The pool distinguishes the native API slots from their OAuth families.
    let provider = match key.as_str() {
        "anthropic-api" => "claude",
        "openai-api" => "openai",
        key => key,
    };
    if crate::provider_catalog::api_key_provider_takes_labels(provider) {
        return saved
            .iter()
            .filter(|account| account.api_key)
            .filter_map(|account| AccountId::parse(&account.id))
            .filter(|account| account.provider() == provider)
            .collect();
    }
    AccountId::parse(provider).into_iter().collect()
}
