//! Which OAuth account a provider is serving, for telemetry and client display.

use crate::provider::Provider;

/// Do not probe raw telemetry identity until telemetry is enabled. Only the provider
/// may identify its effective OAuth credential. An API-key route must not expose the email
/// of an unrelated saved subscription account.
pub(crate) fn provider_oauth_email(
    provider: &dyn Provider,
) -> Option<crate::protocol::ProviderOAuthEmail> {
    selected_provider_oauth_email(provider, crate::telemetry::is_enabled(), || {
        provider.active_oauth_account_email()
    })
}

pub(crate) fn selected_provider_oauth_email(
    provider: &dyn Provider,
    telemetry_enabled: bool,
    resolve: impl FnOnce() -> Option<String>,
) -> Option<crate::protocol::ProviderOAuthEmail> {
    if !telemetry_enabled
        || provider.active_resolved_credential()
            == Some(jcode_provider_core::ResolvedCredential::ApiKey)
    {
        return None;
    }
    // The provider owns the effective credential snapshot, including unbound
    // active OAuth and account failover. Never substitute a global login here.
    resolve().map(crate::protocol::ProviderOAuthEmail::new)
}

pub(crate) fn provider_oauth_masked_email(provider: &dyn Provider) -> Option<String> {
    if provider.active_resolved_credential()
        == Some(jcode_provider_core::ResolvedCredential::ApiKey)
    {
        return None;
    }
    mask_provider_email(&provider.active_oauth_account_email()?)
}

pub(crate) fn mask_provider_email(email: &str) -> Option<String> {
    let email = email.trim();
    let (local, domain) = email.split_once('@')?;
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return None;
    }
    Some(jcode_base::usage::mask_email(email))
}

pub(crate) fn provider_label_for_key(key: &str) -> String {
    match key.to_ascii_lowercase().as_str() {
        "openai" => "OpenAI".to_string(),
        "claude" | "anthropic" => "Anthropic".to_string(),
        "openrouter" => "OpenRouter".to_string(),
        "copilot" => "GitHub Copilot".to_string(),
        "cursor" => "Cursor".to_string(),
        "gemini" => "Gemini".to_string(),
        "bedrock" => "Bedrock".to_string(),
        "antigravity" => "Antigravity".to_string(),
        "jcode" => "Jcode".to_string(),
        // A direct OpenAI-compatible profile is persisted either bare
        // (`deepseek`, the session vocabulary) or as its source key
        // (`openai-compatible:deepseek`). Both name the same profile, so report
        // its display name like every other arm here; a raw key would otherwise
        // reach the header, and `source_key_for_provider_label` maps the
        // prefixed shape away from `openai:api-key` only by accident (#1286).
        other => {
            const IMPORT_SOURCE_CODES: &[&str] = &["opencode", "claude-code", "openai-codex"];
            if IMPORT_SOURCE_CODES.contains(&other) {
                other.to_string()
            } else {
                let profile_id = other.strip_prefix("openai-compatible:").unwrap_or(other);
                crate::provider_catalog::openai_compatible_profile_by_id(profile_id)
                    .map(|profile| profile.display_name.to_string())
                    .unwrap_or_else(|| other.to_string())
            }
        }
    }
}

pub(crate) fn model_label(provider: &dyn crate::provider::Provider) -> String {
    let model = provider.model();
    provider
        .explicit_provider_pin_for_current_model()
        .map(|pin| format!("{model}@{pin}"))
        .unwrap_or(model)
}
