//! Local catalog policy. This never validates or dispatches an explicit selection.

use crate::config::{Config, config};
use jcode_provider_core::{ModelCatalogSnapshot, ModelRouteApiMethod, auth_mode::AuthRoute};
use jcode_provider_core::{ModelRoute, Provider, models::provider_for_model};
use std::collections::HashSet;

pub(super) fn route_is_offered(config: &Config, route: &ModelRoute) -> bool {
    allows_model(config, route_provider(route).as_ref(), route_model(route))
}

pub(super) fn has_model_subset(config: &Config) -> bool {
    config.configured_model_ids().next().is_some()
}

fn allows_model(config: &Config, provider: &str, model: &str) -> bool {
    let mut allowed = config
        .configured_model_ids()
        .filter_map(|(key, id)| (key == provider).then_some(id))
        .peekable();
    allowed.peek().is_none() || allowed.any(|id| id == model)
}

pub(super) fn unmatched(config: &Config, routes: &[ModelRoute]) -> Vec<String> {
    config
        .configured_model_ids()
        .filter(|(provider, id)| {
            !routes.iter().any(|route| {
                route_model(route) == *id && route_provider(route).as_ref() == *provider
            })
        })
        .map(|(provider, model)| format!("{provider}:{model}"))
        .collect()
}

fn route_model(route: &ModelRoute) -> &str {
    if matches!(route.api_method.as_str(), "grok-build" | "grok-build-acp") {
        route
            .model
            .strip_prefix("grok-build:")
            .unwrap_or(&route.model)
    } else {
        &route.model
    }
}

fn route_provider(route: &ModelRoute) -> std::borrow::Cow<'_, str> {
    use ModelRouteApiMethod as Method;
    match route.api_method_kind() {
        Method::ClaudeOAuth | Method::AnthropicApiKey => "claude".into(),
        Method::OpenAIOAuth | Method::OpenAIApiKey => "openai".into(),
        Method::OpenAiCompatible {
            profile_id: Some(id),
        } => id.into(),
        Method::OpenRouter => "openrouter".into(),
        Method::JcodeSubscription => "jcode".into(),
        Method::Copilot => "copilot".into(),
        Method::Cursor => "cursor".into(),
        Method::Bedrock => "bedrock".into(),
        Method::CodeAssistOAuth => "gemini".into(),
        Method::AntigravityHttps => "antigravity".into(),
        Method::GrokBuild => "grok-build".into(),
        _ => provider_key(&route.provider),
    }
}

fn provider_key(provider: &str) -> std::borrow::Cow<'_, str> {
    let base = provider.split_once('@').map_or(provider, |(base, _)| base);
    if let Some(route) = AuthRoute::parse(base) {
        return route.provider.bare_model_prefix().into();
    }
    if let Some(key) = jcode_provider_core::models::provider_key_from_hint(Some(base)) {
        return key.into();
    }
    if base.bytes().any(|b| b.is_ascii_uppercase() || b == b' ') {
        base.to_ascii_lowercase().replace(' ', "-").into()
    } else {
        base.into()
    }
}

/// Whether an automatic candidate is eligible. A prefix is the provider route,
/// not part of its model id. The optional hint is for bare ids with a known runtime.
pub fn allows_automatic(spec: &str, provider_hint: Option<&str>) -> bool {
    let config = config();
    if !has_model_subset(config) {
        return true;
    }
    let (provider, model) = spec.split_once(':').map_or_else(
        || (provider_hint.or_else(|| provider_for_model(spec)), spec),
        |(provider, model)| (Some(provider), model),
    );
    provider.is_none_or(|provider| allows_model(config, provider_key(provider).as_ref(), model))
}

/// Filter a synthesized catalog with the same policy as discovered routes.
pub fn offered_routes(mut routes: Vec<ModelRoute>) -> Vec<ModelRoute> {
    let config = config();
    if has_model_subset(config) {
        routes.retain(|route| route_is_offered(config, route));
    }
    routes
}

pub fn offered_switching_models(provider: &dyn Provider) -> Vec<String> {
    let mut models = provider.available_models_for_switching();
    if has_model_subset(config()) {
        let method = provider.direct_openai_compatible_route_parts();
        let provider_key = method
            .as_ref()
            .and_then(|(_, method, _)| method.strip_prefix("openai-compatible:"))
            .unwrap_or_else(|| provider.name());
        models.retain(|model| allows_automatic(model, Some(provider_key)));
    }
    models
}

pub fn select_implicit_default(provider: &dyn Provider, explicit_provider: Option<&str>) {
    if !has_model_subset(config()) {
        return;
    }
    let method = provider.direct_openai_compatible_route_parts();
    let provider_key = explicit_provider
        .or_else(|| {
            method
                .as_ref()
                .and_then(|(_, method, _)| method.strip_prefix("openai-compatible:"))
        })
        .unwrap_or_else(|| provider.name());
    if !allows_automatic(&provider.model(), Some(provider_key)) {
        for model in provider
            .available_models_for_switching()
            .into_iter()
            .filter(|model| allows_automatic(model, Some(provider_key)))
        {
            if provider.set_model(&model).is_ok() {
                return;
            }
        }
    }
}

pub fn offered_model_names(provider: &dyn Provider) -> Vec<String> {
    if !has_model_subset(config()) {
        provider.available_models_display()
    } else {
        offered_catalog(provider).available_models
    }
}

/// The catalog exposed by clients. Also handles stand-alone runtimes that do not
/// go through the multiprovider memo.
pub fn offered_catalog(provider: &dyn Provider) -> ModelCatalogSnapshot {
    let mut catalog = provider.model_catalog_snapshot();
    let config = config();
    if has_model_subset(config) {
        let mut removed = HashSet::new();
        catalog.model_routes.retain(|route| {
            if route_is_offered(config, route) {
                true
            } else {
                removed.insert(route.model.clone());
                false
            }
        });
        let offered: HashSet<_> = catalog
            .model_routes
            .iter()
            .map(|route| route.model.as_str())
            .collect();
        catalog.available_models.retain(|model| {
            offered.contains(model.as_str())
                || (!removed.contains(model) && allows_automatic(model, Some(provider.name())))
        });
    }
    catalog
}
