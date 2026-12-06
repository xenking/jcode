use crate::provider_catalog;

pub const JCODE_API_KEY_ENV: &str = "JCODE_API_KEY";
pub const JCODE_API_BASE_ENV: &str = "JCODE_API_BASE";
pub const JCODE_ACCOUNT_ID_ENV: &str = "JCODE_ACCOUNT_ID";
pub const JCODE_ACCOUNT_EMAIL_ENV: &str = "JCODE_ACCOUNT_EMAIL";
pub const JCODE_TIER_ENV: &str = "JCODE_TIER";
pub const JCODE_ENV_FILE: &str = "jcode-subscription.env";
pub const JCODE_CACHE_NAMESPACE: &str = "jcode-subscription";
pub const JCODE_SUBSCRIPTION_ACTIVE_ENV: &str = "JCODE_SUBSCRIPTION_ACTIVE";

/// Opening sentences of the Jcode Cloud account failures. The cloud CLI prints
/// them and the TUI recognizes them to show onboarding steps instead of a
/// generic failure, so keep each one a stable prefix of its full message.
pub const CLOUD_ACCOUNT_REQUIRED: &str = "Jcode Cloud needs a Jcode account.";
pub const CLOUD_SIGN_IN_EXPIRED: &str = "Your Jcode sign-in expired.";
pub const CLOUD_NOT_ENTITLED: &str = "Jcode Cloud requires an active paid Jcode subscription.";

/// Shown when no `JCODE_API_BASE` is configured. This fork has no hosted
/// default, so there is no account endpoint to fall back to.
pub const CLOUD_NOT_CONFIGURED: &str =
    "No Jcode API base is configured. Set JCODE_API_BASE to your Jcode server.";

/// Shown when the configured base reports `capabilities.models: false`.
pub const CLOUD_SERVES_NO_MODELS: &str =
    "The configured Jcode base does not serve model routes (capabilities.models=false).";

/// Signed out: how to get an account from a shell.
pub fn cloud_account_required_message() -> String {
    format!(
        "{CLOUD_ACCOUNT_REQUIRED} Run `jcode account login` to sign in or create one against your configured JCODE_API_BASE."
    )
}

/// The saved account key was rejected.
pub fn cloud_sign_in_expired_message() -> String {
    format!("{CLOUD_SIGN_IN_EXPIRED} Run `jcode account login` again.")
}

/// Signed in, but the plan does not include the managed machine.
pub fn cloud_not_entitled_message() -> String {
    format!("{CLOUD_NOT_ENTITLED} Change your plan with `jcode account manage`.")
}
/// User-facing runtime identity. Keep "Subscription" in the name so picker,
/// header, status, and diagnostics never resemble a generic model host.
pub const JCODE_PROVIDER_DISPLAY_NAME: &str = "Jcode Subscription";
pub const JCODE_ROUTE_API_METHOD: &str = "jcode-subscription";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum JcodeTier {
    Plus,
    Pro,
    Max,
    Ultra,
    Flagship,
}

impl JcodeTier {
    pub const ALL: &'static [JcodeTier] = &[
        JcodeTier::Plus,
        JcodeTier::Pro,
        JcodeTier::Max,
        JcodeTier::Ultra,
        JcodeTier::Flagship,
    ];

    pub fn retail_price_usd(self) -> u32 {
        match self {
            Self::Plus => 10,
            Self::Pro => 20,
            Self::Max => 100,
            Self::Ultra => 200,
            Self::Flagship => 1000,
        }
    }

    pub fn usable_budget_usd(self) -> f64 {
        f64::from(self.retail_price_usd()) * 4.0
    }

    /// Provider-price inference included with the monthly plan. Every
    /// subscription dollar buys four dollars of inference. Usage after this
    /// allowance is billed at provider API price.
    pub fn included_inference_usd(self) -> f64 {
        self.usable_budget_usd()
    }

    pub fn overage_api_price_multiplier(self) -> f64 {
        1.0
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Plus => "Plus",
            Self::Pro => "Pro",
            Self::Max => "Max",
            Self::Ultra => "Ultra",
            Self::Flagship => "Solo",
        }
    }

    /// Stable machine identifier used for wire values and local persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plus => "plus",
            Self::Pro => "pro",
            Self::Max => "max",
            Self::Ultra => "ultra",
            Self::Flagship => "flagship",
        }
    }

    /// Parse a tier from a wire/persisted value (case-insensitive).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "plus" => Some(Self::Plus),
            "pro" => Some(Self::Pro),
            "max" => Some(Self::Max),
            "ultra" => Some(Self::Ultra),
            "flagship" | "solo" => Some(Self::Flagship),
            _ => None,
        }
    }

    /// Whether an account on this tier may use a model gated at `required`.
    pub fn allows(self, required: JcodeTier) -> bool {
        self >= required
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamRoutingPolicy {
    /// Routing is decided server-side by the jcode router (model -> provider +
    /// org key). The client does not pick upstreams; this is the only policy for
    /// the managed subscription.
    ServerManaged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CuratedModel {
    pub id: &'static str,
    pub display_name: &'static str,
    pub aliases: &'static [&'static str],
    pub default_enabled: bool,
    pub routing_policy: UpstreamRoutingPolicy,
    /// Minimum subscription tier that may use this model.
    pub min_tier: JcodeTier,
    pub note: &'static str,
}

/// Models this fork serves through a configured Jcode base.
///
/// Empty on purpose. The hosted model catalog is not part of this fork: the
/// only model source is live discovery against the configured `JCODE_API_BASE`,
/// so a base that does not serve models offers none. Account, voice
/// transcription and memory decisions do not depend on this catalog.
pub const CURATED_MODELS: &[CuratedModel] = &[];

pub fn curated_models() -> &'static [CuratedModel] {
    CURATED_MODELS
}

/// Default subscription model, if the base serves any.
pub fn default_model() -> Option<&'static CuratedModel> {
    let ids: Vec<&str> = CURATED_MODELS.iter().map(|model| model.id).collect();
    crate::provider_catalog::ranked_flagship_for_provider("claude", &ids)
        .and_then(|best| CURATED_MODELS.iter().find(|model| model.id == best))
        .or_else(|| CURATED_MODELS.iter().find(|model| model.default_enabled))
        .or_else(|| CURATED_MODELS.first())
}
/// Normalize a model id for curated-catalog matching: strips any `@provider`
/// routing suffix, the `[1m]` long-context suffix, and lowercases.
fn normalize_model_key(model: &str) -> String {
    let base = model.trim().split('@').next().unwrap_or("").trim();
    jcode_provider_core::model_id::canonical(base)
}

pub fn find_curated_model(model: &str) -> Option<&'static CuratedModel> {
    let normalized = normalize_model_key(model);
    CURATED_MODELS.iter().find(|candidate| {
        candidate.id.eq_ignore_ascii_case(&normalized)
            || candidate
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(&normalized))
    })
}

pub fn canonical_model_id(model: &str) -> Option<&'static str> {
    find_curated_model(model).map(|model| model.id)
}

pub fn is_curated_model(model: &str) -> bool {
    canonical_model_id(model).is_some()
}

/// Legacy tier metadata retained for compatibility with account servers that
/// still return tier-shaped responses. Metered hosted billing does not use it
/// for client-side model gates.
pub fn effective_tier() -> JcodeTier {
    cached_tier().unwrap_or(JcodeTier::Plus)
}

/// The last tier reported by the backend, if any was persisted.
pub fn cached_tier() -> Option<JcodeTier> {
    provider_catalog::load_env_value_from_env_or_config(JCODE_TIER_ENV, JCODE_ENV_FILE)
        .as_deref()
        .and_then(JcodeTier::parse)
}

/// Persist the last-known tier reported by the backend (`None` clears it).
pub fn store_cached_tier(tier: Option<JcodeTier>) -> anyhow::Result<()> {
    provider_catalog::save_env_value_to_env_file(
        JCODE_TIER_ENV,
        JCODE_ENV_FILE,
        tier.map(JcodeTier::as_str),
    )
}

/// Whether `model` is in the hosted catalog. Spending limits and model policy
/// are enforced by the router, never by stale client-side subscription tiers.
/// Non-curated models return `false`.
pub fn is_model_allowed_for_current_tier(model: &str) -> bool {
    is_curated_model(model)
}

pub fn routing_policy_detail(model: &CuratedModel) -> String {
    match model.routing_policy {
        UpstreamRoutingPolicy::ServerManaged => {
            "Jcode hosted routing · managed server-side".to_string()
        }
    }
}

pub fn configured_api_key() -> Option<String> {
    provider_catalog::load_env_value_from_env_or_config(JCODE_API_KEY_ENV, JCODE_ENV_FILE)
}

/// The configured account endpoint, or `None` when the user configured none.
///
/// This fork has no hosted default. Every account, voice and memory call site
/// must handle `None` by reporting "not configured" and making no request.
pub fn configured_api_base() -> Option<String> {
    provider_catalog::load_env_value_from_env_or_config(JCODE_API_BASE_ENV, JCODE_ENV_FILE)
        .map(|base| base.trim().trim_end_matches('/').to_string())
        .filter(|base| !base.is_empty())
}

pub fn has_credentials() -> bool {
    configured_api_key().is_some()
}

/// Persist an account API key and its non-secret account metadata in jcode's
/// owner-only hosted-account file.
pub fn persist_account_credentials(
    api_key: &str,
    account_id: Option<&str>,
    email: Option<&str>,
    tier: Option<&str>,
) -> anyhow::Result<()> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        anyhow::bail!("refusing to persist an empty jcode account API key");
    }

    provider_catalog::save_named_api_key(JCODE_ENV_FILE, JCODE_API_KEY_ENV, api_key)?;
    for (key, value) in [
        (JCODE_ACCOUNT_ID_ENV, nonempty(account_id)),
        (JCODE_ACCOUNT_EMAIL_ENV, nonempty(email)),
        (JCODE_TIER_ENV, nonempty(tier)),
    ] {
        provider_catalog::save_env_value_to_env_file(key, JCODE_ENV_FILE, value)?;
    }
    ensure_account_credential_permissions()
}

/// Remove the local account credential and cached account identity/tier. The
/// configured API base is intentionally retained because it is endpoint
/// configuration, not an authorization credential.
pub fn clear_account_credentials() -> anyhow::Result<()> {
    for key in [
        JCODE_API_KEY_ENV,
        JCODE_ACCOUNT_ID_ENV,
        JCODE_ACCOUNT_EMAIL_ENV,
        JCODE_TIER_ENV,
    ] {
        provider_catalog::save_env_value_to_env_file(key, JCODE_ENV_FILE, None)?;
    }
    clear_runtime_env();
    ensure_account_credential_permissions()
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

pub fn account_credential_path() -> anyhow::Result<std::path::PathBuf> {
    Ok(crate::storage::app_config_dir()?.join(JCODE_ENV_FILE))
}

/// Re-harden and verify the hosted account file after every credential mutation.
/// This is deliberately an explicit postcondition even though the shared secret
/// writer also applies owner-only permissions.
pub fn ensure_account_credential_permissions() -> anyhow::Result<()> {
    let path = account_credential_path()?;
    if !path.exists() {
        return Ok(());
    }
    crate::storage::harden_secret_file_permissions(&path);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            anyhow::bail!(
                "jcode account credential file has unsafe permissions {:03o}; expected owner-only access",
                mode
            );
        }
    }
    Ok(())
}

pub fn has_router_base() -> bool {
    configured_api_base().is_some()
}

/// Whether the last `/me` reply said the base serves model routes, and the
/// base it described. `None` until a `/me` reply for the current base has been
/// seen. Model discovery requires `Some(true)`.
static MODELS_SERVED: std::sync::Mutex<(Option<String>, Option<bool>)> =
    std::sync::Mutex::new((None, None));

pub(crate) fn store_models_served(api_base: &str, served: bool) {
    let base = api_base.trim().trim_end_matches('/');
    let mut guard = MODELS_SERVED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.0.as_deref() != Some(base) || guard.1 != Some(served) {
        *guard = (Some(base.to_owned()), Some(served));
        crate::catalog_generation::bump();
    }
}

pub fn models_served() -> Option<bool> {
    let base = configured_api_base();
    let guard = MODELS_SERVED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.0 == base { guard.1 } else { None }
}

fn reset_models_served() {
    *MODELS_SERVED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = (None, None);
}

pub fn is_runtime_mode_enabled() -> bool {
    jcode_env::var(JCODE_SUBSCRIPTION_ACTIVE_ENV)
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
        .unwrap_or(false)
}

/// Bind the OpenAI-compatible transport slot to the configured account base.
///
/// Returns `false`, and clears any previous binding, when no base is
/// configured: a missing base is never replaced by a hosted default.
pub fn apply_runtime_env() -> bool {
    let Some(base) = configured_api_base() else {
        clear_runtime_env();
        return false;
    };
    crate::env::set_var(JCODE_SUBSCRIPTION_ACTIVE_ENV, "1");
    crate::env::set_var("JCODE_OPENROUTER_API_BASE", base);
    crate::env::set_var("JCODE_OPENROUTER_API_KEY_NAME", JCODE_API_KEY_ENV);
    crate::env::set_var("JCODE_OPENROUTER_ENV_FILE", JCODE_ENV_FILE);
    crate::env::set_var("JCODE_OPENROUTER_CACHE_NAMESPACE", JCODE_CACHE_NAMESPACE);
    crate::env::set_var("JCODE_OPENROUTER_PROVIDER_FEATURES", "0");
    crate::env::set_var("JCODE_OPENROUTER_TRANSPORT_STATE", "jcode-subscription");
    crate::env::remove_var("JCODE_OPENROUTER_ALLOW_NO_AUTH");
    crate::env::remove_var("JCODE_OPENROUTER_PROVIDER");
    crate::env::remove_var("JCODE_OPENROUTER_NO_FALLBACK");
    true
}

pub fn clear_runtime_env() {
    reset_models_served();
    crate::env::remove_var(JCODE_SUBSCRIPTION_ACTIVE_ENV);
    crate::env::remove_var("JCODE_OPENROUTER_API_BASE");
    crate::env::remove_var("JCODE_OPENROUTER_API_KEY_NAME");
    crate::env::remove_var("JCODE_OPENROUTER_ENV_FILE");
    crate::env::remove_var("JCODE_OPENROUTER_CACHE_NAMESPACE");
    crate::env::remove_var("JCODE_OPENROUTER_PROVIDER_FEATURES");
    crate::env::remove_var("JCODE_OPENROUTER_TRANSPORT_STATE");
    crate::env::remove_var("JCODE_OPENROUTER_ALLOW_NO_AUTH");
    crate::env::remove_var("JCODE_OPENROUTER_PROVIDER");
    crate::env::remove_var("JCODE_OPENROUTER_NO_FALLBACK");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_pricing_matches_launched_plans() {
        let expected = [
            (JcodeTier::Plus, "plus", "Plus", 10, 40.00),
            (JcodeTier::Pro, "pro", "Pro", 20, 80.00),
            (JcodeTier::Max, "max", "Max", 100, 400.00),
            (JcodeTier::Ultra, "ultra", "Ultra", 200, 800.00),
            (JcodeTier::Flagship, "flagship", "Solo", 1000, 4000.00),
        ];

        assert_eq!(JcodeTier::ALL, expected.map(|(tier, ..)| tier));
        for (tier, id, display_name, retail_price, usable_budget) in expected {
            assert_eq!(tier.as_str(), id);
            assert_eq!(tier.display_name(), display_name);
            assert_eq!(tier.retail_price_usd(), retail_price);
            assert_eq!(tier.usable_budget_usd(), usable_budget);
            assert_eq!(tier.included_inference_usd(), usable_budget);
            assert_eq!(tier.overage_api_price_multiplier(), 1.0);
        }
    }

    #[test]
    fn tier_parse_round_trips() {
        for tier in JcodeTier::ALL {
            assert_eq!(JcodeTier::parse(tier.as_str()), Some(*tier));
        }
        assert_eq!(JcodeTier::parse("PLUS"), Some(JcodeTier::Plus));
        assert_eq!(JcodeTier::parse(" Pro "), Some(JcodeTier::Pro));
        assert_eq!(JcodeTier::parse("MAX"), Some(JcodeTier::Max));
        assert_eq!(JcodeTier::parse(" ultra "), Some(JcodeTier::Ultra));
        assert_eq!(JcodeTier::parse(" Flagship "), Some(JcodeTier::Flagship));
        assert_eq!(JcodeTier::parse(" Solo "), Some(JcodeTier::Flagship));
        assert_eq!(JcodeTier::parse("starter"), None);
    }

    #[test]
    fn this_fork_curates_no_hosted_models() {
        assert!(curated_models().is_empty());
        assert!(default_model().is_none());
        for model in [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "gpt-6.1-sol",
            "claude-sonnet-4-6",
        ] {
            assert!(!is_model_allowed_for_current_tier(model), "{model}");
        }
    }

    #[test]
    fn no_base_means_no_runtime_and_no_hosted_fallback() {
        let _guard = crate::storage::lock_test_env();
        let temp = tempfile::tempdir().expect("temp home");
        let saved_home = jcode_env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", temp.path());
        crate::env::remove_var(JCODE_API_BASE_ENV);
        clear_runtime_env();

        assert_eq!(configured_api_base(), None);
        assert!(!has_router_base());
        assert!(!apply_runtime_env());
        assert!(!is_runtime_mode_enabled());
        assert_eq!(jcode_env::var("JCODE_OPENROUTER_API_BASE").ok(), None);

        crate::env::set_var(JCODE_API_BASE_ENV, " https://gateway.example/v1/ ");
        assert_eq!(
            configured_api_base().as_deref(),
            Some("https://gateway.example/v1")
        );
        assert!(apply_runtime_env());
        assert!(is_runtime_mode_enabled());
        assert_eq!(
            jcode_env::var("JCODE_OPENROUTER_API_BASE").as_deref(),
            Ok("https://gateway.example/v1")
        );

        clear_runtime_env();
        crate::env::remove_var(JCODE_API_BASE_ENV);
        match saved_home {
            Some(home) => crate::env::set_var("JCODE_HOME", home),
            None => crate::env::remove_var("JCODE_HOME"),
        }
    }
}
