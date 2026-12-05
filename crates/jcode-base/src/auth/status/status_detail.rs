use super::*;

impl AuthStatus {
    pub fn state_for_provider(&self, provider: LoginProviderDescriptor) -> AuthState {
        match provider.target {
            crate::provider_catalog::LoginProviderTarget::AutoImport => {
                if Self::has_any_untrusted_external_auth() {
                    AuthState::Available
                } else {
                    AuthState::NotConfigured
                }
            }
            crate::provider_catalog::LoginProviderTarget::Jcode => {
                if crate::subscription_catalog::has_credentials() {
                    AuthState::Available
                } else {
                    AuthState::NotConfigured
                }
            }
            crate::provider_catalog::LoginProviderTarget::OpenRouter => {
                if openrouter::standard_openrouter_api_key().is_some() {
                    AuthState::Available
                } else {
                    AuthState::NotConfigured
                }
            }
            crate::provider_catalog::LoginProviderTarget::OpenAiApiKey => {
                if api_key_available("OPENAI_API_KEY", "openai.env") {
                    AuthState::Available
                } else {
                    AuthState::NotConfigured
                }
            }
            // The `anthropic-api` login provider is the *API-key* path. It must
            // report on the presence of an Anthropic API key alone, never borrow
            // the OAuth/subscription credential's availability (that is the
            // separate `claude` provider). Sharing `auth_state_key::Anthropic`
            // previously made this provider claim "available / OAuth + API key"
            // even with zero API key configured, which then failed at request
            // time because API-key mode never falls back to OAuth.
            crate::provider_catalog::LoginProviderTarget::ClaudeApiKey => {
                if api_key_available("ANTHROPIC_API_KEY", "anthropic.env") {
                    AuthState::Available
                } else {
                    AuthState::NotConfigured
                }
            }
            // The `claude` login provider is the *OAuth/subscription* path: the
            // mirror image of the `anthropic-api` rule above. It must report on
            // the OAuth credential alone, never borrow the API key's
            // availability, so the two rows never blur into one ambiguous
            // "OAuth + API key" answer.
            crate::provider_catalog::LoginProviderTarget::Claude => self.anthropic.oauth_state,
            // Same split for OpenAI: `openai` is the ChatGPT/Codex OAuth login,
            // `openai-api` (handled above) is the API-key login.
            crate::provider_catalog::LoginProviderTarget::OpenAi => self.openai_oauth_state,
            crate::provider_catalog::LoginProviderTarget::Bedrock => {
                if jcode_provider_bedrock::BedrockProvider::has_credentials() {
                    AuthState::Available
                } else {
                    AuthState::NotConfigured
                }
            }
            crate::provider_catalog::LoginProviderTarget::GrokBuild => self.grok_build,
            crate::provider_catalog::LoginProviderTarget::OpenAiCompatible(profile) => {
                if crate::auth::openai_compatible_profile_is_configured(profile) {
                    AuthState::Available
                } else {
                    AuthState::NotConfigured
                }
            }
            _ => self.state_for_key(provider.auth_state_key),
        }
    }

    pub fn assessment_for_provider(
        &self,
        provider: LoginProviderDescriptor,
    ) -> ProviderAuthAssessment {
        let state = self.state_for_provider(provider);
        let method_detail = self.method_detail_for_provider(provider);
        let last_validation = crate::auth::validation::get(provider.id);
        let last_refresh = crate::auth::refresh_state::get(provider.id);

        let (
            credential_source,
            credential_source_detail,
            expiry_confidence,
            refresh_support,
            validation_method,
        ) = match provider.target {
            crate::provider_catalog::LoginProviderTarget::AutoImport => (
                if Self::has_any_untrusted_external_auth() {
                    AuthCredentialSource::TrustedExternalFile
                } else {
                    AuthCredentialSource::None
                },
                if Self::has_any_untrusted_external_auth() {
                    "untrusted external auth sources detected".to_string()
                } else {
                    "none detected".to_string()
                },
                AuthExpiryConfidence::Unknown,
                AuthRefreshSupport::ExternalManaged,
                AuthValidationMethod::TrustedImportScan,
            ),
            crate::provider_catalog::LoginProviderTarget::Jcode => {
                let (source, detail) = summarize_sources(vec![
                    env_source(crate::subscription_catalog::JCODE_API_KEY_ENV),
                    config_source(
                        crate::subscription_catalog::JCODE_API_KEY_ENV,
                        crate::subscription_catalog::JCODE_ENV_FILE,
                        "~/.config/jcode/jcode-subscription.env",
                    ),
                ]);
                (
                    source,
                    detail,
                    AuthExpiryConfidence::NotApplicable,
                    AuthRefreshSupport::NotApplicable,
                    AuthValidationMethod::PresenceCheck,
                )
            }
            crate::provider_catalog::LoginProviderTarget::OpenRouter => {
                let own_key = openrouter::standard_openrouter_api_key().is_some();
                let (source, detail) = summarize_sources(vec![
                    env_source("OPENROUTER_API_KEY").filter(|_| own_key),
                    config_source(
                        "OPENROUTER_API_KEY",
                        "openrouter.env",
                        "~/.config/jcode/openrouter.env",
                    )
                    .filter(|_| own_key),
                    external_api_key_source("OPENROUTER_API_KEY").filter(|_| own_key),
                ]);
                (
                    source,
                    detail,
                    AuthExpiryConfidence::NotApplicable,
                    AuthRefreshSupport::NotApplicable,
                    AuthValidationMethod::PresenceCheck,
                )
            }
            crate::provider_catalog::LoginProviderTarget::OpenAiApiKey => {
                let (source, detail) = summarize_sources(vec![
                    env_source("OPENAI_API_KEY"),
                    config_source("OPENAI_API_KEY", "openai.env", "~/.config/jcode/openai.env"),
                    external_api_key_source("OPENAI_API_KEY"),
                ]);
                (
                    source,
                    detail,
                    AuthExpiryConfidence::NotApplicable,
                    AuthRefreshSupport::NotApplicable,
                    AuthValidationMethod::PresenceCheck,
                )
            }
            crate::provider_catalog::LoginProviderTarget::ClaudeApiKey => {
                // The Anthropic API key is most commonly stored in the app
                // config file (`~/.config/jcode/anthropic.env`), *not* an env
                // var and *not* `~/.jcode/auth.json` (which holds the separate
                // OAuth accounts). List every place it can live so the real
                // source is always discoverable instead of looking "absent".
                let (source, detail) = summarize_sources(vec![
                    env_source("ANTHROPIC_API_KEY"),
                    config_source(
                        "ANTHROPIC_API_KEY",
                        "anthropic.env",
                        "~/.config/jcode/anthropic.env",
                    ),
                    external_api_key_source("ANTHROPIC_API_KEY"),
                ]);
                (
                    source,
                    detail,
                    AuthExpiryConfidence::NotApplicable,
                    AuthRefreshSupport::NotApplicable,
                    AuthValidationMethod::PresenceCheck,
                )
            }
            crate::provider_catalog::LoginProviderTarget::Azure => {
                let (source, detail) = summarize_sources(vec![
                    azure_entra_source(),
                    env_source(crate::auth::azure::API_KEY_ENV),
                    config_source(
                        crate::auth::azure::API_KEY_ENV,
                        crate::auth::azure::ENV_FILE,
                        "~/.config/jcode/azure-openai.env",
                    ),
                ]);
                (
                    source,
                    detail,
                    AuthExpiryConfidence::ConfigurationOnly,
                    if crate::auth::azure::uses_entra_id() {
                        AuthRefreshSupport::Automatic
                    } else {
                        AuthRefreshSupport::NotApplicable
                    },
                    AuthValidationMethod::ConfigurationCheck,
                )
            }
            crate::provider_catalog::LoginProviderTarget::Bedrock => {
                let (source, detail) = summarize_sources(vec![
                    env_source(jcode_provider_bedrock::API_KEY_ENV),
                    config_source(
                        jcode_provider_bedrock::API_KEY_ENV,
                        jcode_provider_bedrock::ENV_FILE,
                        "~/.config/jcode/bedrock.env",
                    ),
                    env_source("AWS_PROFILE"),
                    env_source("JCODE_BEDROCK_PROFILE"),
                    env_source("AWS_ACCESS_KEY_ID"),
                ]);
                (
                    source,
                    detail,
                    AuthExpiryConfidence::Unknown,
                    AuthRefreshSupport::ExternalManaged,
                    AuthValidationMethod::PresenceCheck,
                )
            }
            crate::provider_catalog::LoginProviderTarget::GrokBuild => (
                if state == AuthState::Available {
                    AuthCredentialSource::LocalCliSession
                } else {
                    AuthCredentialSource::None
                },
                if state == AuthState::Available {
                    "Grok CLI OIDC session in $GROK_HOME/auth.json".to_string()
                } else {
                    "Grok Build subscription login not configured".to_string()
                },
                AuthExpiryConfidence::Unknown,
                AuthRefreshSupport::Automatic,
                AuthValidationMethod::PresenceCheck,
            ),
            crate::provider_catalog::LoginProviderTarget::OpenAiCompatible(profile)
                if profile.id == "muse-subscription" =>
            {
                (
                    if state == AuthState::Available {
                        AuthCredentialSource::JcodeManagedFile
                    } else {
                        AuthCredentialSource::None
                    },
                    "Jcode-managed Muse device login, separate from Muse CLI and pay-as-you-go keys".to_string(),
                    AuthExpiryConfidence::Unknown,
                    AuthRefreshSupport::Conditional,
                    AuthValidationMethod::PresenceCheck,
                )
            }
            crate::provider_catalog::LoginProviderTarget::OpenAiCompatible(profile) => {
                // Prefer the active named config profile's credential location
                // (set via `--provider-profile`) over the built-in profile env
                // so the reported source matches what runtime actually uses (#402).
                let (source, detail) = if let Some((key_env, env_file)) =
                    crate::provider_catalog::active_named_provider_profile_credential_source()
                {
                    summarize_sources(vec![
                        env_source(&key_env),
                        config_source(&key_env, &env_file, format!("~/.config/jcode/{}", env_file)),
                        external_api_key_source(&key_env),
                    ])
                } else {
                    let resolved =
                        crate::provider_catalog::resolve_openai_compatible_profile(profile);
                    summarize_sources(vec![
                        env_source(&resolved.api_key_env),
                        config_source(
                            &resolved.api_key_env,
                            &resolved.env_file,
                            format!("~/.config/jcode/{}", resolved.env_file),
                        ),
                        external_api_key_source(&resolved.api_key_env),
                    ])
                };
                (
                    source,
                    detail,
                    AuthExpiryConfidence::NotApplicable,
                    AuthRefreshSupport::NotApplicable,
                    AuthValidationMethod::PresenceCheck,
                )
            }
            _ => assessment_for_key(self, provider.auth_state_key, state),
        };

        ProviderAuthAssessment {
            state,
            readiness: auth_readiness_for_provider(provider, state, last_validation.as_ref()),
            method_detail,
            credential_source,
            credential_source_detail,
            expiry_confidence,
            refresh_support,
            validation_method,
            last_validation,
            last_refresh,
        }
    }

    pub fn method_detail_for_provider(&self, provider: LoginProviderDescriptor) -> String {
        if provider.id == "muse-subscription" {
            return if self.state_for_provider(provider) == AuthState::Available {
                let usage = muse::usage_summary()
                    .map(|usage| format!("; last account snapshot: {usage}"))
                    .unwrap_or_else(|| "; quota unknown".to_string());
                format!("Device OAuth + minted key (experimental, billing unverified){usage}")
            } else {
                "Native device login not configured or experimental opt-in disabled".to_string()
            };
        }
        match provider.target {
            crate::provider_catalog::LoginProviderTarget::AutoImport => {
                if Self::has_any_untrusted_external_auth() {
                    "Existing external logins detected".to_string()
                } else {
                    "No importable external logins found".to_string()
                }
            }
            crate::provider_catalog::LoginProviderTarget::Jcode => {
                if self.state_for_provider(provider) == AuthState::Available {
                    if crate::subscription_catalog::has_router_base() {
                        format!(
                            "API key (`{}`) + router base",
                            crate::subscription_catalog::JCODE_API_KEY_ENV
                        )
                    } else {
                        format!(
                            "API key (`{}`), router base pending",
                            crate::subscription_catalog::JCODE_API_KEY_ENV
                        )
                    }
                } else {
                    "not configured".to_string()
                }
            }
            crate::provider_catalog::LoginProviderTarget::OpenRouter => {
                if self.state_for_provider(provider) == AuthState::Available {
                    "API key (`OPENROUTER_API_KEY`)".to_string()
                } else {
                    "not configured".to_string()
                }
            }
            crate::provider_catalog::LoginProviderTarget::OpenAiApiKey => {
                if self.state_for_provider(provider) == AuthState::Available {
                    "API key (`OPENAI_API_KEY`)".to_string()
                } else {
                    "not configured".to_string()
                }
            }
            crate::provider_catalog::LoginProviderTarget::ClaudeApiKey => {
                if self.state_for_provider(provider) == AuthState::Available {
                    "API key (`ANTHROPIC_API_KEY`)".to_string()
                } else {
                    "not configured".to_string()
                }
            }
            crate::provider_catalog::LoginProviderTarget::Bedrock => {
                if self.state_for_provider(provider) == AuthState::Available {
                    if jcode_provider_bedrock::BedrockProvider::configured_bearer_token().is_some()
                    {
                        "Bedrock API key (`AWS_BEARER_TOKEN_BEDROCK`)".to_string()
                    } else {
                        "AWS credential chain".to_string()
                    }
                } else {
                    "not configured".to_string()
                }
            }
            crate::provider_catalog::LoginProviderTarget::GrokBuild => {
                if self.grok_build == AuthState::Available {
                    "Grok CLI subscription login (xAI OIDC, auto-refreshed)".to_string()
                } else {
                    "not configured (run `jcode login --provider grok-build`)".to_string()
                }
            }
            crate::provider_catalog::LoginProviderTarget::OpenAiCompatible(profile) => {
                let resolved = crate::provider_catalog::resolve_openai_compatible_profile(profile);
                if self.state_for_provider(provider) == AuthState::Available {
                    if resolved.requires_api_key {
                        format!("API key (`{}`)", resolved.api_key_env)
                    } else if crate::provider_catalog::load_api_key_from_env_or_config(
                        &resolved.api_key_env,
                        &resolved.env_file,
                    )
                    .is_some()
                    {
                        format!(
                            "local endpoint (`{}`) + optional API key (`{}`)",
                            resolved.api_base, resolved.api_key_env
                        )
                    } else {
                        format!("local endpoint (`{}`)", resolved.api_base)
                    }
                } else {
                    "not configured".to_string()
                }
            }
            _ => match provider.auth_state_key {
                // The `claude` login provider is the OAuth/subscription path;
                // the API key reports through the separate `anthropic-api`
                // provider (handled above via `LoginProviderTarget::ClaudeApiKey`).
                // Describe the OAuth credential alone so the two rows never
                // blur together as "OAuth + API key".
                LoginProviderAuthStateKey::Anthropic => {
                    let detail = match self.anthropic.oauth_state {
                        AuthState::Available => "OAuth",
                        AuthState::Expired => "OAuth (expired)",
                        AuthState::NotConfigured => "not configured",
                    };

                    let accounts = crate::auth::claude::list_accounts().unwrap_or_default();
                    if accounts.len() > 1 {
                        let active = crate::auth::claude::active_account_label()
                            .unwrap_or_else(|| "?".to_string());
                        format!(
                            "{detail} ({} accounts, active: `{}`)",
                            accounts.len(),
                            active
                        )
                    } else if accounts.len() == 1 {
                        format!("{detail} (account: `{}`)", accounts[0].label)
                    } else {
                        detail.to_string()
                    }
                }
                // Same split for OpenAI: this is the ChatGPT/Codex OAuth login;
                // `openai-api` (handled above) owns the API-key answer.
                LoginProviderAuthStateKey::OpenAi => {
                    let detail = match self.openai_oauth_state {
                        AuthState::Available => "OAuth",
                        AuthState::Expired => "OAuth (expired)",
                        AuthState::NotConfigured => "not configured",
                    };

                    let accounts = crate::auth::codex::list_accounts().unwrap_or_default();
                    if accounts.len() > 1 {
                        let active = crate::auth::codex::active_account_label()
                            .unwrap_or_else(|| "?".to_string());
                        format!(
                            "{detail} ({} accounts, active: `{}`)",
                            accounts.len(),
                            active
                        )
                    } else if accounts.len() == 1 {
                        format!("{detail} (account: `{}`)", accounts[0].label)
                    } else {
                        detail.to_string()
                    }
                }
                _ => provider.auth_status_method.to_string(),
            },
        }
    }
}
