//! OpenRouter / OpenAI-compatible provider shared helpers (compatibility shim).
//!
//! The OpenRouter provider *runtime* (`OpenRouterProvider`) now lives in the
//! downstream `jcode-provider-openrouter-runtime` crate so provider edits do
//! not rebuild the base -> app-core -> tui spine. The binary's composition
//! root registers a parameterized factory via
//! [`crate::provider::external::register_openrouter_factory`].
//!
//! Base keeps what its own routing/auth/TUI surfaces share with the runtime:
//! - [`OpenRouterTransportState`] (used by the TUI header and auth lifecycle),
//! - re-exports of the pure catalog/cache types from
//!   `jcode-provider-openrouter`.

use crate::auth::openrouter::{
    configured_allow_no_auth, configured_api_base, provider_features_enabled,
};
pub use jcode_provider_openrouter::{
    EndpointInfo, ModelInfo, ModelPricing, ModelTimestampIndex, ProviderRouting,
    all_model_timestamps, load_endpoints_disk_cache_public, load_model_pricing_disk_cache_public,
    load_model_timestamp_index, model_created_timestamp, model_created_timestamp_from_index,
    parse_model_spec, save_endpoints_disk_cache,
};

/// Whether the standard OpenRouter public catalog (disk cache) lists a model.
///
/// Returns `None` when no fresh catalog cache exists (unknown), so callers can
/// stay optimistic. Returns `Some(false)` for models OpenRouter definitively
/// does not serve (e.g. `openai/gpt-5.3-codex-spark`, a ChatGPT-subscription
/// exclusive), letting the model picker skip fabricated OpenRouter fallback
/// routes that would 400 with "not a valid model ID" at request time.
pub fn standard_catalog_lists_model(model_id: &str) -> Option<bool> {
    let cache = jcode_provider_openrouter::load_disk_cache_entry_for_namespace("openrouter")?;
    if cache.models.is_empty() {
        return None;
    }
    Some(cache.models.iter().any(|model| model.id == model_id))
}

/// Schedule a background catalog refresh for a direct OpenAI-compatible
/// profile through the composition-root hook (implemented by the runtime
/// crate). Kept at its historical path for callers.
pub(crate) fn maybe_schedule_openai_compatible_profile_catalog_refresh(
    profile: crate::provider_catalog::OpenAiCompatibleProfile,
    context: &'static str,
) -> bool {
    super::external::maybe_schedule_profile_catalog_refresh(profile, context)
}

/// Schedule a background refresh of the standard public OpenRouter catalog
/// through the composition-root hook. Kept at its historical path.
pub(crate) fn maybe_schedule_standard_openrouter_catalog_refresh(context: &'static str) -> bool {
    super::external::maybe_schedule_standard_openrouter_catalog_refresh(context)
}

const OPENROUTER_TRANSPORT_STATE_ENV: &str = "JCODE_OPENROUTER_TRANSPORT_STATE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenRouterTransportState {
    /// Real OpenRouter BYOK. The provider implementation is both the runtime identity
    /// and the HTTP transport.
    OpenRouterApiKey,
    /// Jcode subscription access currently reuses the OpenRouter HTTP slot, but is
    /// not user BYOK/OpenRouter billing.
    JcodeSubscription,
    /// A direct OpenAI-compatible endpoint that needs a user key, Azure credential,
    /// or provider-profile secret while reusing the OpenRouter-compatible transport.
    DirectApiKey,
    /// A direct local/no-auth OpenAI-compatible endpoint, for example Ollama or LM Studio.
    DirectNoAuth,
}

impl OpenRouterTransportState {
    pub fn from_current_env(runtime_provider: Option<&str>) -> Self {
        if let Some(state) = Self::from_env_marker() {
            return state;
        }

        let runtime_provider = runtime_provider
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty());

        if matches!(runtime_provider.as_deref(), Some("jcode")) {
            return Self::JcodeSubscription;
        }

        if matches!(runtime_provider.as_deref(), Some("openrouter")) {
            return Self::OpenRouterApiKey;
        }

        if configured_allow_no_auth() {
            return Self::DirectNoAuth;
        }

        if Self::runtime_provider_is_direct_compatible(runtime_provider.as_deref())
            || jcode_env::var_os("JCODE_NAMED_PROVIDER_PROFILE").is_some()
        {
            return Self::DirectApiKey;
        }

        let api_base = configured_api_base();
        if provider_features_enabled(&api_base) {
            Self::OpenRouterApiKey
        } else {
            Self::DirectApiKey
        }
    }

    fn from_env_marker() -> Option<Self> {
        let raw = jcode_env::var(OPENROUTER_TRANSPORT_STATE_ENV).ok()?;
        let value = raw.trim().to_ascii_lowercase();
        if value.is_empty() {
            return None;
        }

        match value.as_str() {
            "openrouter" | "openrouter-api-key" | "openrouter_byok" | "openrouter-byok" => {
                Some(Self::OpenRouterApiKey)
            }
            "jcode" | "jcode-subscription" | "subscription" => Some(Self::JcodeSubscription),
            "direct" | "direct-api-key" | "openai-compatible" | "compatible-api-key" => {
                Some(Self::DirectApiKey)
            }
            "direct-no-auth" | "no-auth" | "local" => Some(Self::DirectNoAuth),
            other => {
                crate::logging::warn(&format!(
                    "Ignoring invalid {} '{}'; expected openrouter-api-key, jcode-subscription, direct-api-key, or direct-no-auth",
                    OPENROUTER_TRANSPORT_STATE_ENV, other
                ));
                None
            }
        }
    }

    fn runtime_provider_is_direct_compatible(runtime_provider: Option<&str>) -> bool {
        matches!(runtime_provider, Some("openai-compatible" | "azure-openai"))
            || runtime_provider
                .and_then(crate::provider_catalog::openai_compatible_profile_by_id)
                .is_some()
    }

    pub fn accrues_user_api_key_cost(self) -> bool {
        matches!(self, Self::OpenRouterApiKey | Self::DirectApiKey)
    }

    pub fn is_real_openrouter(self) -> bool {
        matches!(self, Self::OpenRouterApiKey)
    }
}
