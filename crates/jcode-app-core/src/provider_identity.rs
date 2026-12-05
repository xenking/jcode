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

pub(crate) fn model_label(provider: &dyn crate::provider::Provider) -> String {
    let model = provider.model();
    provider
        .explicit_provider_pin_for_current_model()
        .map(|pin| format!("{model}@{pin}"))
        .unwrap_or(model)
}
