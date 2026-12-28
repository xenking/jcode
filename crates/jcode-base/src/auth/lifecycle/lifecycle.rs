use crate::protocol::{AuthChanged, CatalogNamespace, RuntimeProviderKey};
use crate::provider_catalog::selectable_route;
use crate::provider_catalog::{
    globally_preferred_model_rank, newest_frontier_release, normalized_auth_provider_id,
    preferred_model_rank, provider_preferred_model_orders, ranked_flagship_for_provider,
};
use jcode_provider_bedrock::BedrockProvider;
use jcode_provider_core::ModelRoute;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuthActivationRequest {
    pub legacy_provider_hint: Option<String>,
    pub auth: Option<AuthChanged>,
}

impl AuthActivationRequest {
    pub fn new(legacy_provider_hint: Option<String>, auth: Option<AuthChanged>) -> Self {
        Self {
            legacy_provider_hint,
            auth,
        }
    }

    /// Whether this change plausibly saved a credential to an API-key env file.
    ///
    /// OAuth logins do not touch API-key env files, and process-env-preseeded
    /// auth means the env var itself is the intended source of truth.
    pub fn may_have_written_env_file(&self) -> bool {
        match self.auth.as_ref() {
            Some(auth) => {
                matches!(
                    auth.credential_source,
                    Some(crate::protocol::AuthCredentialSource::ApiKeyFile) | None
                ) && !matches!(
                    auth.auth_method,
                    Some(crate::protocol::AuthMethod::ProcessEnvPreseeded)
                        | Some(crate::protocol::AuthMethod::OAuthBrowser)
                        | Some(crate::protocol::AuthMethod::DeviceCode)
                )
            }
            // Legacy hint-only notifications carry no source metadata; syncing
            // is still the safe default because it only runs when the file has
            // a value that differs from the env var.
            None => true,
        }
    }

    pub fn provider_id(&self) -> Option<String> {
        self.auth
            .as_ref()
            .map(|auth| auth.provider.as_str().to_string())
            .or_else(|| self.legacy_provider_hint.clone())
            .and_then(|provider| {
                normalized_auth_provider_id(Some(provider.as_str())).map(str::to_string)
            })
    }

    pub fn expected_runtime(&self) -> Option<&RuntimeProviderKey> {
        self.auth
            .as_ref()
            .and_then(|auth| auth.expected_runtime.as_ref())
    }

    pub fn expected_catalog_namespace(&self) -> Option<&CatalogNamespace> {
        self.auth
            .as_ref()
            .and_then(|auth| auth.expected_catalog_namespace.as_ref())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuthActivationResult {
    pub provider_id: Option<String>,
    pub provider_label: Option<String>,
    pub activated_model: Option<String>,
    pub expected_runtime: Option<String>,
    pub expected_catalog_namespace: Option<String>,
}

impl AuthActivationResult {
    pub fn model_switch_request(&self, current_provider_name: &str, model: &str) -> String {
        model_switch_request_for_provider_id(
            self.provider_id.as_deref(),
            current_provider_name,
            model,
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthCatalogInvariantReport {
    pub applicable: bool,
    pub provider_id: Option<String>,
    pub provider_label: Option<String>,
    pub selectable_provider_routes: usize,
    pub selected_model: Option<String>,
    pub selected_model_matches_provider_route: bool,
    pub route_sample: Vec<String>,
}

impl AuthCatalogInvariantReport {
    pub fn ok(&self) -> bool {
        !self.applicable
            || (self.selectable_provider_routes > 0 && self.selected_model_matches_provider_route)
    }

    pub fn warning_message(&self) -> Option<String> {
        if self.ok() {
            return None;
        }

        let provider = self
            .provider_label
            .as_deref()
            .or(self.provider_id.as_deref())
            .unwrap_or("provider");
        let selected = self.selected_model.as_deref().unwrap_or("none");
        let sample = if self.route_sample.is_empty() {
            "none".to_string()
        } else {
            self.route_sample.join(", ")
        };
        Some(format!(
            "\n\n**Auth Model Catalog Warning**\n\nExpected selectable {provider} model routes after auth, but found {} matching route(s). Selected model: `{selected}`. Matching route sample: {sample}.",
            self.selectable_provider_routes
        ))
    }
}

pub fn validate_catalog_invariants(
    activation: &AuthActivationResult,
    selected_model: Option<&str>,
    routes: &[ModelRoute],
) -> AuthCatalogInvariantReport {
    let provider_id = activation.provider_id.clone();
    let provider_label = activation.provider_label.clone();
    let applicable = provider_id.is_some() || provider_label.is_some();
    let selected_model = selected_model
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(ToString::to_string);

    let matching_routes = routes
        .iter()
        .filter(|route| selectable_route(route) && route_matches_activation(route, activation))
        .collect::<Vec<_>>();
    let selected_model_matches_provider_route = selected_model
        .as_ref()
        .is_some_and(|selected| matching_routes.iter().any(|route| route.model == *selected));
    let route_sample = matching_routes
        .iter()
        .take(5)
        .map(|route| format!("`{}` via {}", route.model, route.api_method))
        .collect::<Vec<_>>();

    AuthCatalogInvariantReport {
        applicable,
        provider_id,
        provider_label,
        selectable_provider_routes: matching_routes.len(),
        selected_model,
        selected_model_matches_provider_route,
        route_sample,
    }
}

fn local_route_requires_selection(route: &ModelRoute) -> bool {
    let profile_id = crate::provider_catalog::openai_compatible_profile_id_from_route(
        &route.api_method,
        &route.provider,
    )
    .unwrap_or(&route.api_method);
    crate::provider_catalog::local_model_requires_selection(profile_id, &route.model)
}

pub fn provider_model_to_select_after_auth(
    activation: &AuthActivationResult,
    selected_model: Option<&str>,
    routes: &[ModelRoute],
) -> Option<String> {
    let mut matching_routes = routes
        .iter()
        .filter(|route| selectable_route(route) && route_matches_activation(route, activation))
        .collect::<Vec<_>>();
    let selected_model = selected_model
        .map(str::trim)
        .filter(|model| !model.is_empty());
    if let Some(selected) = selected_model
        && let Some(current) = matching_routes.iter().find(|route| route.model == selected)
    {
        if local_route_requires_selection(current) {
            return None;
        }
        let same_model_wrong_route_exists = routes.iter().any(|route| {
            selectable_route(route)
                && route.model == selected
                && !route_matches_activation(route, activation)
        });
        if same_model_wrong_route_exists {
            return Some(selected.to_string());
        }
        return None;
    }

    matching_routes.retain(|route| !local_route_requires_selection(route));
    if matching_routes.is_empty() {
        return None;
    }

    if activation.provider_id.as_deref() == Some("bedrock") {
        let region = BedrockProvider::configured_region();
        matching_routes.retain(|route| {
            BedrockProvider::is_default_model_eligible(&route.model, region.as_deref())
        });
    }

    if let Some(provider_id) = activation.provider_id.as_deref()
        && crate::provider_catalog::profile_uses_catalog_default(provider_id)
        && let Some(newest) = preferred_model_for_provider(
            provider_id,
            &matching_routes
                .iter()
                .map(|r| r.model.as_str())
                .collect::<Vec<_>>(),
        )
    {
        return Some(newest);
    }

    if let Some(activated_model) = activation
        .activated_model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        && matching_routes
            .iter()
            .any(|route| route.model == activated_model)
    {
        return Some(activated_model.to_string());
    }

    let provider_id = activation.provider_id.as_deref();
    let orders = provider_preferred_model_orders(provider_id);
    if !orders.is_empty() {
        let models: Vec<_> = matching_routes
            .iter()
            .map(|route| route.model.as_str())
            .collect();
        if let Some(newer) = newest_frontier_release(provider_id, &models) {
            return Some(newer);
        }

        return matching_routes
            .iter()
            .min_by_key(|route| preferred_model_rank(orders, &route.model))
            .map(|route| route.model.clone());
    }

    matching_routes.first().map(|route| route.model.clone())
}

/// Reconcile a provider after auth while preserving an explicit configured
/// default when that model is available for the activated provider.
pub fn provider_model_to_select_after_auth_with_configured_default(
    activation: &AuthActivationResult,
    configured_model: Option<&str>,
    selected_model: Option<&str>,
    routes: &[ModelRoute],
) -> Option<String> {
    let configured_model = configured_model
        .map(str::trim)
        .filter(|model| !model.is_empty());
    // `config.provider.default_model` is persisted by the model picker as a
    // full model spec that may carry an explicit provider/credential prefix
    // (e.g. `claude-oauth:claude-sonnet-5`, issue: default model reverts to
    // Opus after /login or /refresh-model-list). `route.model` is always the
    // bare id, so compare against the prefix-stripped form or this branch
    // never matches and silently falls through to the flagship-first
    // fallback below.
    let configured_bare = configured_model.map(|model| {
        if let Some(profile @ ("ollama" | "lmstudio")) = activation.provider_id.as_deref() {
            return model
                .split_once(':')
                .filter(|(prefix, _)| prefix.eq_ignore_ascii_case(profile))
                .map_or(model, |(_, id)| id);
        }
        jcode_provider_core::selection::explicit_model_provider_prefix(model)
            .map(|(_, _, bare)| bare)
            .unwrap_or(model)
    });
    if let Some(configured) = configured_bare
        && routes.iter().any(|route| {
            selectable_route(route)
                && route.model == configured
                && route_matches_activation(route, activation)
        })
        && selected_model.map(str::trim) != Some(configured)
    {
        return Some(configured.to_string());
    }

    provider_model_to_select_after_auth(activation, selected_model, routes)
}

/// Pick the strongest model among `models` for `provider_id`, using the same
/// flagship-first order and new-release auto-promotion as post-login
/// selection. Unlike [`provider_model_to_select_after_auth`] this does not
/// filter by route identity, so clients that already scoped the candidates to
/// one provider (Desktop's provider switcher, Copilot tier detection) can rank
/// them directly. Returns `None` when the provider has no curated order or no
/// candidate is recognized, so callers keep their own fallback.
pub fn preferred_model_for_provider(provider_id: &str, models: &[&str]) -> Option<String> {
    if let Some(ranked) = ranked_flagship_for_provider(provider_id, models) {
        return Some(ranked);
    }
    let provider_id = normalized_auth_provider_id(Some(provider_id))
        .map(str::to_string)
        .unwrap_or_else(|| provider_id.trim().to_ascii_lowercase());
    crate::provider_catalog::newest_eligible_profile_model(&provider_id, Some(models))
}

/// The model a fresh session starts on for one provider login, before any
/// live catalog is fetched. `None` for providers Jcode cannot run (or that
/// need a catalog to name a model, such as OpenRouter).
pub fn default_model_for_provider(provider_id: &str) -> Option<&'static str> {
    match provider_id.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-api" | "anthropic" | "anthropic-api" => {
            Some(jcode_provider_core::DEFAULT_CLAUDE_MODEL)
        }
        "openai" | "openai-api" | "codex" => Some(jcode_provider_core::DEFAULT_OPENAI_MODEL),
        "copilot" => Some(jcode_provider_copilot::DEFAULT_MODEL),
        "gemini" => Some(jcode_provider_gemini::DEFAULT_MODEL),
        "antigravity" => Some(jcode_provider_antigravity::DEFAULT_FALLBACK_MODEL),
        "cursor" => Some(crate::provider_catalog::cursor::DEFAULT_MODEL),
        _ => None,
    }
}

pub fn default_model_for_saved_account(
    provider_id: &str,
    label: &str,
    configured: Option<&str>,
    routes: &[ModelRoute],
) -> Option<String> {
    let method = match provider_id {
        "claude" => "claude-oauth",
        "openai" => "openai-oauth",
        _ => return None,
    };
    let target = format!("{method}@{label}");
    let scoped = routes.iter().any(|r| {
        r.api_method
            .split_once('@')
            .is_some_and(|(m, _)| m == method)
    });
    let catalog = if scoped { &target } else { method };
    let models: Vec<_> = routes
        .iter()
        .filter(|r| r.api_method == catalog && selectable_route(r))
        .map(|r| r.model.as_str())
        .collect();
    if models.is_empty() && routes.iter().any(|r| r.api_method == catalog) {
        return None;
    }
    let configured = configured.and_then(|spec| {
        if let Some((key, model)) = spec.trim().split_once(':')
            && jcode_provider_core::oauth_account_label(key).is_some()
        {
            return (key == target).then_some(model);
        }
        Some(spec)
    });
    let configured = super::account_pool::model_for_route(configured, method);
    let pinned = configured
        .as_deref()
        .and_then(|s| s.split_once(':'))
        .map(|(_, model)| model);
    pinned
        .filter(|m| !m.is_empty() && (models.is_empty() || models.contains(m)))
        .map(str::to_owned)
        .or_else(|| ranked_flagship_for_provider(provider_id, &models))
        .or_else(|| models.first().map(|m| (*m).to_owned()))
        .or_else(|| default_model_for_provider(provider_id).map(str::to_owned))
}

/// Predict the provider and model a first session will use once onboarding
/// finishes with these logins (already connected plus selected imports).
/// Mirrors the strongest-route choice the runtime applies after an import
/// ([`globally_preferred_default_route`]), so UIs can show the real identity
/// instead of asking the user to choose. Ties keep the caller's order.
/// Returns `(provider_id, model)`.
pub fn onboarding_default_selection(provider_ids: &[&str]) -> Option<(String, String)> {
    let routes: Vec<ModelRoute> = provider_ids
        .iter()
        .filter_map(|id| {
            default_model_for_provider(id).map(|model| ModelRoute {
                speed_options: Vec::new(),
                reasoning_efforts: None,
                model: model.to_string(),
                provider: id.trim().to_string(),
                api_method: jcode_provider_core::AuthRoute::parse(id)
                    .map_or("", |route| route.route_api_method())
                    .to_owned(),
                available: true,
                detail: String::new(),
                usage: None,
                cheapness: None,
                account: None,
                icon: None,
            })
        })
        .collect();
    globally_preferred_default_route(&routes).map(|route| (route.provider, route.model))
}

/// Pick the strongest available route across every authenticated provider.
///
/// This is intentionally separate from [`provider_model_to_select_after_auth`],
/// which keeps normal re-authentication scoped to the provider that changed.
/// First-run onboarding can use this global selector after importing multiple
/// accounts. Returning the complete route preserves OAuth/API-key/profile
/// identity when the caller applies the selection.
pub fn globally_preferred_default_route(routes: &[ModelRoute]) -> Option<ModelRoute> {
    use jcode_provider_core::ModelRouteApiMethod::{
        AnthropicApiKey, ClaudeOAuth, OpenAIApiKey, OpenAIOAuth,
    };

    let openai_login = routes.iter().any(|r| r.api_method_kind() == OpenAIOAuth);
    let claude_login = routes.iter().any(|r| r.api_method_kind() == ClaudeOAuth);
    let mut logins = std::collections::HashMap::<(&str, &str), Vec<(usize, &ModelRoute)>>::new();
    let region = std::cell::OnceCell::new();
    for (index, route) in routes.iter().enumerate() {
        if !selectable_route(route)
            || !crate::provider_catalog::is_listable_model_name(&route.model)
            || local_route_requires_selection(route)
        {
            continue;
        }
        match route.api_method_kind() {
            OpenAIApiKey if openai_login => continue,
            AnthropicApiKey if claude_login => continue,
            jcode_provider_core::ModelRouteApiMethod::Bedrock => {
                let region = region.get_or_init(BedrockProvider::configured_region);
                if !BedrockProvider::is_default_model_eligible(&route.model, region.as_deref()) {
                    continue;
                }
            }
            _ => {}
        }
        logins
            .entry((&route.api_method, &route.provider))
            .or_default()
            .push((index, route));
    }

    logins
        .into_values()
        .filter_map(|group| {
            let first = group[0].1;
            let provider = match first.api_method_kind() {
                ClaudeOAuth => Some("claude".to_owned()),
                OpenAIOAuth => Some("openai".to_owned()),
                _ => jcode_provider_core::route_pool_key_for_provider(
                    &first.api_method,
                    &first.provider,
                ),
            };
            if let Some(provider) = provider {
                let models: Vec<_> = group.iter().map(|(_, r)| r.model.as_str()).collect();
                if let Some(winner) = preferred_model_for_provider(&provider, &models) {
                    return group.into_iter().find(|(_, r)| r.model == winner);
                }
            }
            group
                .into_iter()
                .min_by_key(|(_, route)| globally_preferred_model_rank(&route.model))
        })
        .min_by_key(|(catalog_index, route)| {
            (globally_preferred_model_rank(&route.model), *catalog_index)
        })
        .map(|(_, route)| route.clone())
}

fn route_matches_activation(route: &ModelRoute, activation: &AuthActivationResult) -> bool {
    let api_method = route.api_method_kind();
    let Some(provider_id) = activation.provider_id.as_deref() else {
        if let Some(label) = activation.provider_label.as_deref()
            && route.provider.eq_ignore_ascii_case(label)
        {
            return true;
        }
        return false;
    };

    if api_method.matches_openai_compatible_profile(provider_id) {
        return true;
    }

    if route.api_method.eq_ignore_ascii_case(provider_id) {
        return true;
    }

    match provider_id {
        "claude" => {
            return matches!(
                api_method,
                jcode_provider_core::ModelRouteApiMethod::ClaudeOAuth
            );
        }
        "claude-api" => {
            return route.provider.eq_ignore_ascii_case("Anthropic")
                && matches!(
                    api_method,
                    jcode_provider_core::ModelRouteApiMethod::AnthropicApiKey
                );
        }
        "openai" => {
            return matches!(
                api_method,
                jcode_provider_core::ModelRouteApiMethod::OpenAIOAuth
            );
        }
        "openai-api" => {
            return matches!(
                api_method,
                jcode_provider_core::ModelRouteApiMethod::OpenAIApiKey
            );
        }
        "gemini" => {
            // Gemini's Code Assist OAuth routes carry the `code-assist-oauth`
            // api_method (not the bare provider id), so match on the parsed kind
            // like the other native credential routes above.
            return matches!(
                api_method,
                jcode_provider_core::ModelRouteApiMethod::CodeAssistOAuth
            );
        }
        "antigravity" => {
            // Antigravity routes carry the `https` api_method and display
            // provider `"Antigravity"`, while the login descriptor label is
            // `"Google (Antigravity)"`, so match explicitly like the other
            // native credential routes above.
            return matches!(
                api_method,
                jcode_provider_core::ModelRouteApiMethod::Antigravity
            ) || route.provider.eq_ignore_ascii_case("Antigravity");
        }
        "jcode" => {
            // Jcode subscription routes deliberately keep their managed public
            // identity even though the runtime reuses OpenRouter transport code.
            return matches!(
                api_method,
                jcode_provider_core::ModelRouteApiMethod::JcodeSubscription
            );
        }
        "grok-build" => {
            return matches!(
                api_method,
                jcode_provider_core::ModelRouteApiMethod::GrokBuild
            );
        }
        "azure-openai" => {
            // Azure OpenAI reuses the OpenRouter transport (configured via Azure
            // env), so its routes carry the `openrouter` api_method while keeping
            // the `azure-openai` runtime identity.
            return matches!(
                api_method,
                jcode_provider_core::ModelRouteApiMethod::OpenRouter
            );
        }
        _ => {}
    }

    // OpenAI-compatible auth has a concrete catalog namespace. Accepting a
    // matching display label or generic `openai-compatible` route as success can
    // hide stale/mixed catalogs, especially when providers share model IDs.
    // Legacy/local TUI auth notifications only carry the provider label, so
    // derive this constraint from the normalized profile id as well as explicit
    // protocol metadata.
    if crate::provider_catalog::openai_compatible_profile_by_id(provider_id).is_some()
        || activation.expected_runtime.as_deref() == Some("openai-compatible")
        || activation.expected_catalog_namespace.is_some()
    {
        return false;
    }

    if let Some(label) = activation.provider_label.as_deref()
        && route.provider.eq_ignore_ascii_case(label)
    {
        return true;
    }

    false
}

/// Pick the preferred first-run provider when the machine already has working
/// OpenAI and/or Anthropic credentials. Keep this aligned with
/// `jcode_provider_core::auto_default_provider`: Claude wins when both families
/// are available, and OAuth wins over an API key within the same family.
///
/// Returning the auth-specific provider id (`openai` vs `openai-api`, `claude`
/// vs `claude-api`) matters because post-login activation uses it to select the
/// matching route and its strongest available model.
pub fn preferred_frontier_auth_provider(status: &crate::auth::AuthStatus) -> Option<&'static str> {
    use crate::auth::AuthState;

    if status.anthropic.state == AuthState::Available {
        if status.anthropic.has_oauth && status.anthropic.oauth_state == AuthState::Available {
            return Some("claude");
        }
        if status.anthropic.has_api_key {
            return Some("claude-api");
        }
        return Some("claude");
    }

    if status.openai == AuthState::Available {
        if status.openai_has_oauth && status.openai_oauth_state == AuthState::Available {
            return Some("openai");
        }
        if status.openai_has_api_key {
            return Some("openai-api");
        }
        // Preserve compatibility with older/partial status snapshots that only
        // populated the aggregate state.
        return Some("openai");
    }

    None
}

pub fn provider_display_label(provider_id: Option<&str>) -> Option<String> {
    let provider = normalized_auth_provider_id(provider_id)?;
    if provider == "azure-openai" {
        return Some("Azure OpenAI".to_string());
    }
    crate::provider_catalog::openai_compatible_profile_by_id(provider)
        .map(|profile| profile.display_name.to_string())
        .or_else(|| {
            crate::provider_catalog::resolve_login_provider(provider)
                .map(|descriptor| descriptor.display_name.to_string())
        })
        .or_else(|| Some(provider.to_string()))
}

pub fn model_switch_request_for_provider_id(
    provider_id: Option<&str>,
    _provider_name: &str,
    model: &str,
) -> String {
    match normalized_auth_provider_id(provider_id) {
        Some("azure-openai") => format!("openrouter:{}", model),
        Some(profile_id)
            if profile_id != "azure-openai"
                && crate::provider_catalog::openai_compatible_profile_by_id(profile_id)
                    .is_some() =>
        {
            format!("{}:{}", profile_id, model)
        }
        Some("claude") => format!("claude-oauth:{}", model),
        Some("claude-api") => format!("claude-api:{}", model),
        Some("openai") => format!("openai-oauth:{}", model),
        Some("openai-api") => format!("openai-api:{}", model),
        Some("openrouter") => format!("openrouter:{}", model),
        Some("jcode") => model.to_string(),
        Some("grok-build") => jcode_provider_core::grok_build_model_spec(model),
        Some("bedrock") => format!("bedrock:{}", model),
        Some("cursor") => format!("cursor:{}", model),
        Some("copilot") => format!("copilot:{}", model),
        Some("gemini") => format!("gemini:{}", model),
        Some("antigravity") => format!("antigravity:{}", model),
        _ => model.to_string(),
    }
}

#[cfg(test)]
#[path = "lifecycle_tests/mod.rs"]
mod tests;

#[cfg(test)]
mod real_catalog_tests {
    /// Snapshot of the real OpenRouter `/models` catalog (466 ids, Oct 2026).
    /// Includes the hazards a synthetic list misses: `:batch` variants,
    /// `~anthropic/claude-opus-latest` aliases, and newer non-Claude releases
    /// (`mistralai/mistral-large-4-0`) that recency alone would pick.
    const OPENROUTER_IDS: &str = include_str!("openrouter_catalog_snapshot.json");

    #[test]
    fn real_openrouter_catalog_ranks_to_claude_opus_flagship() {
        let ids: Vec<String> = serde_json::from_str(OPENROUTER_IDS).expect("snapshot");
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        assert_eq!(
            super::ranked_flagship_for_provider("openrouter", &refs).as_deref(),
            Some("anthropic/claude-opus-5.5")
        );
    }
}
