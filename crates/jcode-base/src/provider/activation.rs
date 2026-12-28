use crate::auth::integration::RuntimeProviderId;
use crate::auth::lifecycle::{AuthActivationRequest, AuthActivationResult, provider_display_label};
use crate::provider_catalog::{normalized_auth_provider_id, normalized_login_provider_id};
use anyhow::Result;
use jcode_provider_core::{ActiveProvider, provider_key};

/// How model routing should be represented in the current process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeSelection {
    /// Select the initial execution slot without restricting later model switches.
    Initial(ActiveProvider),
    /// Do not select a specific route. Optionally set an active provider hint for UI/session context.
    Unlocked { active_hint: Option<ActiveProvider> },
    /// Leave existing routing env untouched.
    Unchanged,
}

impl RuntimeSelection {
    fn log_value(self) -> &'static str {
        match self {
            Self::Initial(_) => "initial",
            Self::Unlocked { .. } => "unlocked",
            Self::Unchanged => "unchanged",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeModelHint {
    pub env_key: &'static str,
    pub model: String,
}

impl RuntimeModelHint {
    pub fn new(env_key: &'static str, model: impl Into<String>) -> Self {
        Self {
            env_key,
            model: model.into(),
        }
    }
}

/// Typed activation plan shared by CLI, TUI, and bootstrap code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderActivation {
    pub runtime_id: RuntimeProviderId,
    pub selection: RuntimeSelection,
    pub model_hint: Option<RuntimeModelHint>,
}

impl ProviderActivation {
    pub fn new(runtime_id: RuntimeProviderId, selection: RuntimeSelection) -> Self {
        Self {
            runtime_id,
            selection,
            model_hint: None,
        }
    }

    pub fn with_model_hint(mut self, env_key: &'static str, model: impl Into<String>) -> Self {
        self.model_hint = Some(RuntimeModelHint::new(env_key, model));
        self
    }

    pub fn initial(runtime_id: RuntimeProviderId, active_provider: ActiveProvider) -> Self {
        Self::new(runtime_id, RuntimeSelection::Initial(active_provider))
    }

    pub fn unlocked(runtime_id: RuntimeProviderId, active_hint: Option<ActiveProvider>) -> Self {
        Self::new(runtime_id, RuntimeSelection::Unlocked { active_hint })
    }

    pub fn azure_openai(model: Option<String>) -> Self {
        let activation = Self::initial(RuntimeProviderId::AzureOpenAi, ActiveProvider::OpenRouter);
        if let Some(model) = model.filter(|value| !value.trim().is_empty()) {
            activation.with_model_hint("JCODE_OPENROUTER_MODEL", model)
        } else {
            activation
        }
    }

    pub fn openai_compatible(model: Option<String>) -> Self {
        let activation = Self::initial(
            RuntimeProviderId::OpenAiCompatible,
            ActiveProvider::OpenRouter,
        );
        if let Some(model) = model.filter(|value| !value.trim().is_empty()) {
            activation.with_model_hint("JCODE_OPENROUTER_MODEL", model)
        } else {
            activation
        }
    }

    pub fn jcode_subscription(model: impl Into<String>) -> Self {
        Self::initial(RuntimeProviderId::Jcode, ActiveProvider::OpenRouter)
            .with_model_hint("JCODE_OPENROUTER_MODEL", model)
    }

    pub fn apply_env(&self) -> Result<()> {
        crate::env::set_var("JCODE_RUNTIME_PROVIDER", self.runtime_id.key());
        match self.runtime_id {
            RuntimeProviderId::Jcode => {
                crate::env::set_var("JCODE_OPENROUTER_TRANSPORT_STATE", "jcode-subscription")
            }
            RuntimeProviderId::OpenRouter => {
                crate::env::set_var("JCODE_OPENROUTER_TRANSPORT_STATE", "openrouter-api-key")
            }
            RuntimeProviderId::AzureOpenAi => {
                crate::env::set_var("JCODE_OPENROUTER_TRANSPORT_STATE", "direct-api-key")
            }
            RuntimeProviderId::OpenAiCompatible => {
                if jcode_env::var_os("JCODE_OPENROUTER_TRANSPORT_STATE").is_none() {
                    crate::env::set_var("JCODE_OPENROUTER_TRANSPORT_STATE", "direct-api-key");
                }
            }
            _ => {
                crate::env::remove_var("JCODE_OPENROUTER_TRANSPORT_STATE");
            }
        }

        let mut active_key_for_log = "";
        match self.selection {
            RuntimeSelection::Initial(active_provider) => {
                active_key_for_log = provider_key(active_provider);
                crate::env::set_var("JCODE_ACTIVE_PROVIDER", active_key_for_log);
                crate::env::set_var("JCODE_INITIAL_PROVIDER_EXPLICIT", "1");
            }
            RuntimeSelection::Unlocked { active_hint } => {
                crate::env::remove_var("JCODE_INITIAL_PROVIDER_EXPLICIT");
                if let Some(active_provider) = active_hint {
                    active_key_for_log = provider_key(active_provider);
                    crate::env::set_var("JCODE_ACTIVE_PROVIDER", active_key_for_log);
                } else {
                    crate::env::remove_var("JCODE_ACTIVE_PROVIDER");
                }
            }
            RuntimeSelection::Unchanged => {}
        }

        if let Some(model_hint) = &self.model_hint {
            crate::env::set_var(model_hint.env_key, &model_hint.model);
        }

        let model_env = self
            .model_hint
            .as_ref()
            .map(|hint| hint.env_key)
            .unwrap_or("");
        crate::logging::auth_event(
            "runtime_activation",
            self.runtime_id.key(),
            &[
                ("label", self.runtime_id.label()),
                ("selection", self.selection.log_value()),
                ("active_provider", active_key_for_log),
                ("model_env", model_env),
            ],
        );
        Ok(())
    }
}

/// Select the provider used when a new multi-provider runtime starts.
/// Later model switches remain free to select any configured provider.
pub fn select_initial_runtime_provider_key(provider_key_raw: &str) {
    // Native constructors read their model catalog before the CLI validates
    // the credential. Pin the runtime key now, but keep the execution slot
    // bare (e.g. "claude-api" runs in "claude", never in the OAuth catalog).
    let (runtime, slot) =
        jcode_provider_core::AuthRoute::parse_explicit_credential_prefix(provider_key_raw)
            .map(|route| {
                (
                    route.runtime_provider_key(),
                    provider_key(route.active_provider()),
                )
            })
            .unwrap_or((provider_key_raw, provider_key_raw));
    crate::env::set_var("JCODE_RUNTIME_PROVIDER", runtime);
    crate::env::set_var("JCODE_ACTIVE_PROVIDER", slot);
    crate::env::set_var("JCODE_INITIAL_PROVIDER_EXPLICIT", "1");
    crate::logging::auth_event(
        "runtime_activation_initial_provider",
        provider_key_raw,
        &[("selection", "initial")],
    );
}

pub fn clear_initial_runtime_provider() {
    crate::env::remove_var("JCODE_ACTIVE_PROVIDER");
    crate::env::remove_var("JCODE_INITIAL_PROVIDER_EXPLICIT");
    crate::logging::auth_event(
        "runtime_activation_clear_initial_provider",
        "runtime",
        &[("selection", "auto")],
    );
}

pub fn apply_azure_openai_runtime() -> Result<Option<String>> {
    crate::auth::azure::apply_runtime_env()?;
    let model = crate::auth::azure::load_model();
    ProviderActivation::azure_openai(model.clone()).apply_env()?;
    Ok(model)
}

pub fn apply_openai_compatible_runtime(default_model: Option<String>) -> Result<()> {
    ProviderActivation::openai_compatible(default_model).apply_env()
}

pub fn activate_auth_change(request: &AuthActivationRequest) -> AuthActivationResult {
    let provider_id = request.provider_id();
    sync_process_env_from_saved_credentials(request, provider_id.as_deref());
    // The notification handler may have probed auth while the newly saved
    // credential was not yet reflected in the process environment. Discard
    // that snapshot after activation so catalog rebuilding sees the new auth.
    crate::auth::AuthStatus::invalidate_cache();
    let provider_label = provider_display_label(provider_id.as_deref());
    let activated_model = apply_auth_provider_runtime(provider_id.as_deref());
    AuthActivationResult {
        provider_id,
        provider_label,
        activated_model,
        expected_runtime: request
            .expected_runtime()
            .map(|runtime| runtime.as_str().to_string()),
        expected_catalog_namespace: request
            .expected_catalog_namespace()
            .map(|namespace| namespace.as_str().to_string()),
    }
}

/// Env keys and env-file names that persist API-key credentials for a
/// normalized auth provider id. Empty for OAuth/CLI providers whose
/// credentials live in token stores, not env vars.
fn api_key_env_bindings_for_provider(provider_id: &str) -> Vec<(String, String)> {
    use crate::auth::{azure, gemini};
    use crate::subscription_catalog::{JCODE_API_BASE_ENV, JCODE_API_KEY_ENV, JCODE_ENV_FILE};
    use jcode_provider_bedrock as bedrock;

    let (keys, file): (&[&str], &str) = match provider_id {
        "claude-api" => (&["ANTHROPIC_API_KEY"], "anthropic.env"),
        "openai-api" => (&["OPENAI_API_KEY"], "openai.env"),
        "openrouter" => (&["OPENROUTER_API_KEY"], "openrouter.env"),
        "jcode" => (&[JCODE_API_KEY_ENV, JCODE_API_BASE_ENV], JCODE_ENV_FILE),
        "bedrock" => (
            &[bedrock::API_KEY_ENV, bedrock::REGION_ENV],
            bedrock::ENV_FILE,
        ),
        "cursor" => (&["CURSOR_API_KEY"], "cursor.env"),
        "gemini" => (
            gemini::GEMINI_API_KEY_ENV_VARS,
            gemini::GEMINI_API_KEY_ENV_FILE,
        ),
        "azure-openai" => (
            &[azure::API_KEY_ENV, azure::ENDPOINT_ENV, azure::MODEL_ENV],
            azure::ENV_FILE,
        ),
        other => {
            let Some(profile) = crate::provider_catalog::openai_compatible_profile_by_id(other)
            else {
                return Vec::new();
            };
            let resolved = crate::provider_catalog::resolve_openai_compatible_profile(profile);
            return vec![(resolved.api_key_env, resolved.env_file)];
        }
    };
    keys.iter()
        .map(|key| (key.to_string(), file.to_string()))
        .collect()
}

/// Make freshly saved credentials win over stale env vars inherited by this
/// process (issue #453).
///
/// `/login` persists API keys to the per-provider env file under the jcode
/// config dir, but credential resolution
/// ([`crate::provider_catalog::load_api_key_from_env_or_config`]) prefers the
/// process env var. A long-lived server that inherited a stale
/// `ANTHROPIC_API_KEY` (or similar) would therefore keep 401-ing forever even
/// though the login succeeded and the file holds a valid key. On an explicit
/// auth change, overwrite this process's env var with the env-file value when
/// the two diverge, so the just-saved credential is actually used.
fn sync_process_env_from_saved_credentials(
    request: &AuthActivationRequest,
    provider_id: Option<&str>,
) {
    let Some(provider_id) = provider_id else {
        return;
    };
    if !request.may_have_written_env_file() {
        return;
    }

    for (env_key, env_file) in api_key_env_bindings_for_provider(provider_id) {
        let Some(file_value) =
            crate::provider_catalog::load_env_value_from_config_file(&env_key, &env_file)
        else {
            continue;
        };
        let env_value = match jcode_env::var(&env_key) {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                crate::logging::warn(&format!(
                    "Invalid process credential variable {env_key}: non-Unicode value"
                ));
                None
            }
        };
        if env_value.as_deref() == Some(file_value.as_str()) {
            continue;
        }
        let had_stale_env = env_value.is_some();
        crate::env::set_var(&env_key, &file_value);
        crate::logging::auth_event(
            "auth_changed_env_synced_from_file",
            provider_id,
            &[
                ("env_key", env_key.as_str()),
                ("env_file", env_file.as_str()),
                (
                    "replaced",
                    if had_stale_env {
                        "stale_process_env"
                    } else {
                        "unset_process_env"
                    },
                ),
            ],
        );
    }
}

fn apply_auth_provider_runtime(provider_id: Option<&str>) -> Option<String> {
    match normalized_auth_provider_id(provider_id) {
        Some("azure-openai") => match apply_azure_openai_runtime() {
            Ok(model) => model,
            Err(error) => {
                let message = error.to_string();
                crate::logging::auth_event(
                    "auth_changed_runtime_activation_failed",
                    "azure-openai",
                    &[("reason", message.as_str())],
                );
                None
            }
        },
        Some(profile_id)
            if direct_provider_activation(profile_id).is_none()
                && crate::provider_catalog::openai_compatible_profile_by_id(profile_id)
                    .is_some() =>
        {
            let Some(profile) =
                crate::provider_catalog::openai_compatible_profile_by_id(profile_id)
            else {
                crate::logging::auth_event(
                    "auth_changed_runtime_activation_failed",
                    profile_id,
                    &[(
                        "reason",
                        "openai-compatible profile disappeared during activation",
                    )],
                );
                return None;
            };
            crate::provider_catalog::force_apply_openai_compatible_profile_env(Some(profile));
            let resolved = crate::provider_catalog::resolve_openai_compatible_profile(profile);
            let model_hint = crate::provider_catalog::profile_model_pin(&resolved);
            if let Err(error) = apply_openai_compatible_runtime(model_hint) {
                let message = error.to_string();
                crate::logging::auth_event(
                    "auth_changed_runtime_activation_failed",
                    profile_id,
                    &[("reason", message.as_str())],
                );
                None
            } else {
                resolved.default_model
            }
        }
        Some(provider_id) => {
            if let Some(activation) = direct_provider_activation(provider_id)
                && let Err(error) = activation.apply_env()
            {
                let message = error.to_string();
                crate::logging::auth_event(
                    "auth_changed_runtime_activation_failed",
                    provider_id,
                    &[("reason", message.as_str())],
                );
            }
            None
        }
        _ => None,
    }
}

fn direct_provider_activation(provider_id: &str) -> Option<ProviderActivation> {
    let (runtime_id, active) = direct_provider_runtime_ids(provider_id)?;
    // A login must not override an explicit configured default for every
    // future session. Selecting the initial provider writes process-global env
    // (JCODE_ACTIVE_PROVIDER + JCODE_INITIAL_PROVIDER_EXPLICIT), and in the
    // shared daemon that env outranks `[provider] default_model`, so logging
    // into OpenAI once made every new session start on GPT instead of the
    // configured Claude default. The session that performed the login still
    // switches models through the session-local auth-change path.
    if config_has_explicit_default_provider() {
        return Some(ProviderActivation::new(
            runtime_id,
            RuntimeSelection::Unchanged,
        ));
    }
    Some(ProviderActivation::initial(runtime_id, active))
}

fn config_has_explicit_default_provider() -> bool {
    let provider_config = &crate::config::config().provider;
    let non_empty = |value: &Option<String>| {
        value
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
    };
    non_empty(&provider_config.default_provider) || non_empty(&provider_config.default_model)
}

fn direct_provider_runtime_ids(provider_id: &str) -> Option<(RuntimeProviderId, ActiveProvider)> {
    Some(match normalized_login_provider_id(provider_id)? {
        "claude" => (RuntimeProviderId::Claude, ActiveProvider::Claude),
        "claude-api" => (RuntimeProviderId::ClaudeApiKey, ActiveProvider::Claude),
        "openai" => (RuntimeProviderId::OpenAi, ActiveProvider::OpenAI),
        "openai-api" => (RuntimeProviderId::OpenAiApiKey, ActiveProvider::OpenAI),
        "openrouter" => (RuntimeProviderId::OpenRouter, ActiveProvider::OpenRouter),
        "jcode" => (RuntimeProviderId::Jcode, ActiveProvider::OpenRouter),
        "bedrock" => (RuntimeProviderId::Bedrock, ActiveProvider::Bedrock),
        "cursor" => (RuntimeProviderId::Cursor, ActiveProvider::Cursor),
        "copilot" => (RuntimeProviderId::Copilot, ActiveProvider::Copilot),
        "gemini" => (RuntimeProviderId::Gemini, ActiveProvider::Gemini),
        "antigravity" => (RuntimeProviderId::Antigravity, ActiveProvider::Antigravity),
        "grok-build" => (RuntimeProviderId::GrokBuild, ActiveProvider::OpenRouter),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        fn new(keys: &[&'static str]) -> Self {
            let saved = keys
                .iter()
                .map(|key| (*key, jcode_env::var(key).ok()))
                .collect();
            for key in keys {
                crate::env::remove_var(key);
            }
            Self { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.saved.drain(..) {
                if let Some(value) = value {
                    crate::env::set_var(key, value);
                } else {
                    crate::env::remove_var(key);
                }
            }
        }
    }

    #[test]
    fn initial_provider_selection_preserves_raw_runtime_key() {
        let _guard = crate::storage::lock_test_env();
        let _env = EnvGuard::new(&[
            "JCODE_RUNTIME_PROVIDER",
            "JCODE_ACTIVE_PROVIDER",
            "JCODE_INITIAL_PROVIDER_EXPLICIT",
        ]);

        select_initial_runtime_provider_key("custom-provider-key");

        assert_eq!(
            jcode_env::var("JCODE_RUNTIME_PROVIDER").as_deref(),
            Ok("custom-provider-key")
        );
        assert_eq!(
            jcode_env::var("JCODE_ACTIVE_PROVIDER").as_deref(),
            Ok("custom-provider-key")
        );
    }

    #[test]
    fn initial_api_key_selection_binds_credential_and_slot_before_construction() {
        let _guard = crate::storage::lock_test_env();
        let _env = EnvGuard::new(&[
            "JCODE_RUNTIME_PROVIDER",
            "JCODE_ACTIVE_PROVIDER",
            "JCODE_INITIAL_PROVIDER_EXPLICIT",
        ]);
        for (key, runtime, slot) in [
            ("anthropic-api", "claude-api", "claude"),
            ("openai-api-key", "openai-api", "openai"),
        ] {
            select_initial_runtime_provider_key(key);
            assert_eq!(
                jcode_env::var("JCODE_RUNTIME_PROVIDER").as_deref(),
                Ok(runtime)
            );
            assert_eq!(jcode_env::var("JCODE_ACTIVE_PROVIDER").as_deref(), Ok(slot));
        }
    }

    #[test]
    fn azure_activation_preserves_identity_while_using_openrouter_slot() {
        // Serialize with every other test that mutates provider env vars
        // (e.g. anthropic_tests sets JCODE_RUNTIME_PROVIDER=claude); without
        // this lock the assertions below race parallel tests.
        let _lock = crate::storage::lock_test_env();
        let _guard = EnvGuard::new(&[
            "JCODE_RUNTIME_PROVIDER",
            "JCODE_ACTIVE_PROVIDER",
            "JCODE_INITIAL_PROVIDER_EXPLICIT",
            "JCODE_OPENROUTER_MODEL",
        ]);

        ProviderActivation::azure_openai(Some("gpt-4.1-mini".to_string()))
            .apply_env()
            .unwrap();

        assert_eq!(
            jcode_env::var("JCODE_RUNTIME_PROVIDER").as_deref(),
            Ok("azure-openai")
        );
        assert_eq!(
            jcode_env::var("JCODE_ACTIVE_PROVIDER").as_deref(),
            Ok("openrouter")
        );
        assert_eq!(
            jcode_env::var("JCODE_INITIAL_PROVIDER_EXPLICIT").as_deref(),
            Ok("1")
        );
        assert_eq!(
            jcode_env::var("JCODE_OPENROUTER_MODEL").as_deref(),
            Ok("gpt-4.1-mini")
        );
    }
}
