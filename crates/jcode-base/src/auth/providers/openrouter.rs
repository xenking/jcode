use crate::provider_catalog::{
    OPENAI_COMPAT_PROFILE, is_safe_env_file_name, is_safe_env_key_name,
    load_api_key_from_env_or_config, normalize_api_base, openai_compatible_profiles,
    resolve_openai_compatible_profile,
};

/// Whether OpenRouter/OpenAI-compatible credentials are available.
pub fn has_credentials() -> bool {
    if matches!(
        configured_dynamic_bearer_provider().as_deref(),
        Some("azure")
    ) {
        return crate::auth::azure::has_configuration();
    }
    if configured_allow_no_auth() {
        return true;
    }
    get_api_key().is_some()
}

/// The user's own OpenRouter key, if one is really configured.
///
/// Empty or whitespace values (env var or `openrouter.env`) are not a key.
/// Neither is a value identical to another provider's configured key: a
/// launcher that copied, say, the OpenCode Go key into `OPENROUTER_API_KEY`
/// would otherwise make OpenRouter look connected and route sessions to an
/// account the user never added.
pub fn standard_openrouter_api_key() -> Option<String> {
    let key = load_api_key_from_env_or_config(DEFAULT_API_KEY_NAME, DEFAULT_ENV_FILE)?;
    (!openrouter_key_is_borrowed(&key)).then_some(key)
}

/// Whether `key` is another OpenAI-compatible profile's configured key.
pub fn openrouter_key_is_borrowed(key: &str) -> bool {
    openai_compatible_profiles()
        .iter()
        .filter(|profile| profile.api_key_env != DEFAULT_API_KEY_NAME)
        .any(|profile| {
            load_api_key_from_env_or_config(profile.api_key_env, profile.env_file)
                .is_some_and(|other| other == key)
        })
}

/// Whether the shared transport is configured as native OpenRouter BYOK.
/// Direct OpenAI-compatible endpoints reuse this transport but must not be
/// reported as OpenRouter.
pub fn has_openrouter_credentials() -> bool {
    provider_features_enabled(&configured_api_base()) && has_credentials()
}

/// Resolve the configured API key for the OpenRouter/OpenAI-compatible slot.
pub fn get_api_key() -> Option<String> {
    let key_name = configured_api_key_name();
    let env_file = configured_env_file_name();
    if key_name == DEFAULT_API_KEY_NAME && env_file == DEFAULT_ENV_FILE {
        return standard_openrouter_api_key();
    }
    crate::auth::load_runtime_api_key(&key_name, &env_file)
}

/// OpenRouter API base URL
const DEFAULT_API_BASE: &str = "https://openrouter.ai/api/v1";
const DEFAULT_API_KEY_NAME: &str = "OPENROUTER_API_KEY";
const DEFAULT_ENV_FILE: &str = "openrouter.env";

fn explicit_openrouter_runtime_configured() -> bool {
    [
        "JCODE_OPENROUTER_API_BASE",
        "JCODE_OPENROUTER_API_KEY_NAME",
        "JCODE_OPENROUTER_ENV_FILE",
        "JCODE_OPENROUTER_DYNAMIC_BEARER_PROVIDER",
    ]
    .iter()
    .any(|var| jcode_env::var_os(var).is_some())
}

fn autodetected_openai_compatible_profile()
-> Option<crate::provider_catalog::ResolvedOpenAiCompatibleProfile> {
    if explicit_openrouter_runtime_configured() {
        return None;
    }

    if standard_openrouter_api_key().is_some() {
        return None;
    }

    let compat = resolve_openai_compatible_profile(OPENAI_COMPAT_PROFILE);
    if load_api_key_from_env_or_config(&compat.api_key_env, &compat.env_file).is_some() {
        return Some(compat);
    }

    // Check credentials first and only fully resolve (default-model ranking
    // reads each profile's cached catalog from disk) the profiles that match.
    // Resolving every profile up front was wasted work on every provider
    // construction.
    let mut matches = openai_compatible_profiles()
        .iter()
        .filter(|profile| profile.id != OPENAI_COMPAT_PROFILE.id)
        .filter(|profile| crate::auth::openai_compatible_profile_is_configured(**profile))
        .map(|profile| resolve_openai_compatible_profile(*profile))
        .collect::<Vec<_>>();

    if matches.len() == 1 {
        matches.pop()
    } else {
        None
    }
}

pub(crate) fn configured_api_base() -> String {
    let raw = jcode_env::var("JCODE_OPENROUTER_API_BASE")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .or_else(|| autodetected_openai_compatible_profile().map(|profile| profile.api_base))
        .unwrap_or_else(|| DEFAULT_API_BASE.to_string());
    normalize_api_base(&raw).unwrap_or_else(|| {
        crate::logging::warn(&format!(
            "Ignoring invalid JCODE_OPENROUTER_API_BASE '{}'; using {}",
            raw, DEFAULT_API_BASE
        ));
        DEFAULT_API_BASE.to_string()
    })
}

fn configured_api_key_name() -> String {
    let raw = jcode_env::var("JCODE_OPENROUTER_API_KEY_NAME")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .or_else(|| autodetected_openai_compatible_profile().map(|profile| profile.api_key_env))
        .unwrap_or_else(|| DEFAULT_API_KEY_NAME.to_string());
    if is_safe_env_key_name(&raw) {
        raw
    } else {
        crate::logging::warn(&format!(
            "Ignoring invalid JCODE_OPENROUTER_API_KEY_NAME '{}'; using {}",
            raw, DEFAULT_API_KEY_NAME
        ));
        DEFAULT_API_KEY_NAME.to_string()
    }
}

fn configured_env_file_name() -> String {
    let raw = jcode_env::var("JCODE_OPENROUTER_ENV_FILE")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .or_else(|| autodetected_openai_compatible_profile().map(|profile| profile.env_file))
        .unwrap_or_else(|| DEFAULT_ENV_FILE.to_string());
    if is_safe_env_file_name(&raw) {
        raw
    } else {
        crate::logging::warn(&format!(
            "Ignoring invalid JCODE_OPENROUTER_ENV_FILE '{}'; using {}",
            raw, DEFAULT_ENV_FILE
        ));
        DEFAULT_ENV_FILE.to_string()
    }
}

fn parse_env_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub(crate) fn provider_features_enabled(api_base: &str) -> bool {
    if let Ok(raw) = jcode_env::var("JCODE_OPENROUTER_PROVIDER_FEATURES") {
        if let Some(value) = parse_env_bool(&raw) {
            return value;
        }
        crate::logging::warn(&format!(
            "Ignoring invalid JCODE_OPENROUTER_PROVIDER_FEATURES '{}'; expected true/false",
            raw
        ));
    }
    api_base.contains("openrouter.ai")
}

fn configured_dynamic_bearer_provider() -> Option<String> {
    jcode_env::var("JCODE_OPENROUTER_DYNAMIC_BEARER_PROVIDER")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
}

pub(crate) fn configured_allow_no_auth() -> bool {
    jcode_env::var("JCODE_OPENROUTER_ALLOW_NO_AUTH")
        .ok()
        .and_then(|raw| parse_env_bool(&raw))
        .or_else(|| {
            autodetected_openai_compatible_profile().and_then(|profile| {
                if profile.requires_api_key {
                    None
                } else {
                    Some(true)
                }
            })
        })
        .unwrap_or(false)
}
