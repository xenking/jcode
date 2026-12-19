//! Profile-aware provider labels for history payloads.

use super::*;

pub(super) fn serving_account_label(
    provider: &dyn Provider,
    oauth_label: Option<&str>,
) -> Option<String> {
    match provider.serving_api_key_account() {
        Some(account) => account
            .split_once(':')
            .map(|(_, label)| label)
            .filter(|label| !label.is_empty())
            .map(str::to_owned),
        None => oauth_label.map(str::to_owned),
    }
}

pub(super) fn history_provider_name_from_session(
    session: &crate::session::Session,
) -> Option<String> {
    let key = session.provider_key()?.trim();
    // `claude-oauth@account` names the provider `claude`; the account is not part of it.
    let key = key.split_once('@').map_or(key, |(base, _)| base);
    let key = key.strip_suffix("-oauth").unwrap_or(key);
    if key.is_empty() {
        return None;
    }
    Some(provider_label_for_key(key))
}

fn provider_label_for_key(key: &str) -> String {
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
            // Import-source codes are stored in the same field but are not
            // profile routes; `opencode` in particular collides with the
            // `OpenCode Zen` profile id, so it must stay verbatim.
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

/// Who a session is, as a client is told: provider, credential kind and routed
/// account. Never a mix of two sources.
pub(super) struct SessionIdentity {
    pub provider_name: Option<String>,
    pub credential: Option<jcode_provider_core::ResolvedCredential>,
    pub oauth_account_label: Option<String>,
    pub account_label: Option<String>,
    pub oauth_email: Option<crate::protocol::ProviderOAuthEmail>,
    pub oauth_masked_email: Option<String>,
}

/// The one answer for "which provider and account is this session on", for
/// every payload that is built without the agent's own state (a busy agent's
/// attach, the persisted history, the model-catalog fallback). In order:
///
/// 1. `serving`, the provider registered for this very session, answers while
///    it is serving the model the record names (or the record names none).
/// 2. A record that routes through an account names it: provider from its key
///    or model, account from the route.
/// 3. A provider that *is* the one the record's provider key names (`serving`,
///    else `shared`) answers with its own account.
/// 4. Otherwise the record answers with no account: none, never another
///    provider's or session's label.
///
/// Reading the daemon's shared provider for a session of another provider named
/// one session's model with another's provider and account (a `claude-` model
/// under `OpenAI` / `openai-otter`).
pub(super) fn session_identity(
    record: Option<&crate::session::Session>,
    serving: Option<&dyn Provider>,
    shared: &dyn Provider,
) -> SessionIdentity {
    let from_provider = |provider: &dyn Provider| {
        let oauth_account_label = provider.serving_oauth_account_label();
        SessionIdentity {
            provider_name: Some(provider.display_name()),
            credential: provider.active_resolved_credential(),
            account_label: serving_account_label(provider, oauth_account_label.as_deref()),
            oauth_email: provider_oauth_email(provider),
            oauth_masked_email: crate::provider_identity::provider_oauth_masked_email(provider),
            oauth_account_label,
        }
    };
    let Some((session, model)) = record.and_then(|session| Some((session, session.model()?)))
    else {
        let mut identity = from_provider(serving.unwrap_or(shared));
        if let Some(session) = record {
            identity.provider_name = history_provider_name(session, serving.unwrap_or(shared));
        }
        return identity;
    };
    if let Some(provider) = serving.filter(|provider| provider.model() == model) {
        return from_provider(provider);
    }
    let method = session.route_api_method();
    let key = session
        .provider_key()
        .map(str::trim)
        .filter(|key| !key.is_empty());
    // An OAuth session's key is `<provider>-oauth@<account>`: it names the account too.
    let account = method
        .and_then(jcode_provider_core::oauth_account_label)
        .or_else(|| key.and_then(jcode_provider_core::oauth_account_label))
        .map(str::to_owned);
    if account.is_none()
        && let Some(provider) = [serving, Some(shared)]
            .into_iter()
            .flatten()
            .find(|provider| {
                key.is_some_and(|key| {
                    provider.name().eq_ignore_ascii_case(key)
                        || provider.display_name().eq_ignore_ascii_case(key)
                })
            })
    {
        return from_provider(provider);
    }
    // A custom model id names no provider: the daemon's provider, which resumes
    // it, gives the label, but never an account.
    let provider_name = history_provider_name_from_session(session)
        .or_else(|| crate::provider::provider_for_model(model).map(provider_label_for_key))
        .or_else(|| Some(shared.display_name()));
    SessionIdentity {
        provider_name,
        credential: method
            .or(key)
            .is_some_and(|method| method.contains("oauth"))
            .then_some(jcode_provider_core::ResolvedCredential::Oauth),
        oauth_account_label: account.clone(),
        account_label: account,
        oauth_email: None,
        oauth_masked_email: None,
    }
}

/// The provider name a `History` payload reports.
///
/// A confirmed hosted route must keep the serverless wrapper identity even
/// when a resumed session was originally saved under its upstream provider.
/// Otherwise the persisted session key wins when there is one. Ask for the
/// profile-aware label: `Provider::name()` is the stable machine id for the
/// provider *class* (`OpenRouter` for the multiplexing slot, `openrouter` for
/// a concrete runtime instance), and that slot also serves every direct
/// OpenAI-compatible profile, so it must not be shown as this session's
/// provider (issue #1286).
pub(super) fn history_provider_name(
    session: &crate::session::Session,
    provider: &dyn Provider,
) -> Option<String> {
    if provider.name() == "serverless" && provider.serving_account_key().is_some() {
        return Some(provider.display_name());
    }
    if provider.name() != "serverless"
        && let Some(key) = session.provider_key()
    {
        use jcode_provider_core::ModelRouteApiMethod::*;
        // The first History can race the deferred save of a local resume.
        // After that save, the key can include an OAuth account, which is
        // reported separately and is not part of the display name.
        if key == "serverless" {
            return Some(provider.display_name());
        }
        match jcode_provider_core::ModelRouteApiMethod::parse(key) {
            OpenAIOAuth | OpenAIApiKey => return Some("OpenAI".into()),
            ClaudeOAuth | AnthropicApiKey => return Some("Anthropic".into()),
            _ => {}
        }
    }
    history_provider_name_from_session(session).or_else(|| Some(provider.display_name()))
}
