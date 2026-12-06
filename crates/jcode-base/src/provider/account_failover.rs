use super::ActiveProvider;

impl super::MultiProvider {
    /// A stored OAuth login does not imply this request uses it. Explicit API
    /// routes, and Auto requests that resolved to an API key, must never rotate
    /// OAuth accounts or poison their cooldowns.
    pub(super) fn provider_uses_oauth_accounts(&self, provider: ActiveProvider) -> bool {
        let runtime = match provider {
            ActiveProvider::Claude => self.anthropic_provider(),
            ActiveProvider::OpenAI => self.openai_provider(),
            _ => None,
        };
        let Some(runtime) = runtime else {
            return false;
        };
        if let Some(credential) = runtime.active_resolved_credential() {
            return credential.is_subscription();
        }
        match runtime.credential_mode() {
            super::CredentialMode::OAuth => true,
            super::CredentialMode::ApiKey => false,
            super::CredentialMode::Auto => match provider {
                ActiveProvider::Claude => crate::auth::claude::load_credentials().is_ok(),
                ActiveProvider::OpenAI => crate::auth::codex::load_oauth_credentials().is_ok(),
                _ => false,
            },
        }
    }

    /// The account serving the OpenRouter slot (a labelled key, else the direct
    /// profile), so a cooldown lands on it and not on every runtime in the slot.
    pub(super) fn provider_runtime_cooldown_scope(
        &self,
        provider: ActiveProvider,
    ) -> Option<String> {
        if provider != ActiveProvider::OpenRouter {
            return None;
        }
        let runtime = self.active_openrouter_execution_provider()?;
        runtime.serving_api_key_account().or_else(|| {
            runtime
                .direct_openai_compatible_route_parts()
                .map(|(_, api_method, _)| api_method)
        })
    }

    pub(super) fn provider_runtime_cooldown_key(&self, provider: ActiveProvider) -> &'static str {
        match provider {
            ActiveProvider::OpenAI if !self.provider_uses_oauth_accounts(provider) => "openai-api",
            ActiveProvider::Claude if !self.provider_uses_oauth_accounts(provider) => {
                "anthropic-api"
            }
            _ => Self::provider_key(provider),
        }
    }
}

pub(super) fn multi_account_provider_kind(
    provider: ActiveProvider,
) -> Option<crate::usage::MultiAccountProviderKind> {
    match provider {
        ActiveProvider::Claude => Some(crate::usage::MultiAccountProviderKind::Anthropic),
        ActiveProvider::OpenAI => Some(crate::usage::MultiAccountProviderKind::OpenAI),
        _ => None,
    }
}

pub(super) fn account_usage_probe(
    provider: ActiveProvider,
) -> Option<crate::usage::AccountUsageProbe> {
    let kind = multi_account_provider_kind(provider)?;
    crate::usage::account_usage_probe_sync(kind)
}

static ROUTING_DECIDER: std::sync::OnceLock<fn(&str, &str) -> bool> = std::sync::OnceLock::new();

/// Installs the daemon's routing service as the decider `routing_decides`
/// asks; the service sits above providers, so it registers itself here.
/// Without one (no daemon in this process) the account pool decides.
pub fn set_routing_decider(applies: fn(&str, &str) -> bool) {
    let _ = ROUTING_DECIDER.set(applies);
}

/// Whether the routing service, not the account pool, chooses `provider`'s
/// account for `model`. With routing in `auto` it is the only decider: the pool
/// rotation, same-provider failover prompts and banked-reset spending in this
/// module stand down, so one account is chosen and one redeemer claims a grant.
pub(super) fn routing_decides(provider: ActiveProvider, model: &str) -> bool {
    let provider = match provider {
        ActiveProvider::Claude => "claude",
        ActiveProvider::OpenAI => "openai",
        _ => return false,
    };
    ROUTING_DECIDER
        .get()
        .is_some_and(|applies| applies(provider, model))
}

pub(super) fn same_provider_account_failover_enabled() -> bool {
    crate::config::Config::load()
        .provider
        .same_provider_account_failover
        && crate::auth::account_pool::AccountPool::load().auto_switch()
}

pub(super) fn active_account_label_for_provider(provider: ActiveProvider) -> Option<String> {
    match provider {
        ActiveProvider::Claude => crate::auth::claude::active_account_label(),
        ActiveProvider::OpenAI => crate::auth::codex::active_account_label(),
        _ => None,
    }
}

fn same_provider_account_rotation(provider: ActiveProvider) -> Vec<String> {
    let prefix = match provider {
        ActiveProvider::Claude => "claude",
        ActiveProvider::OpenAI => "openai",
        _ => return Vec::new(),
    };
    let current_label = active_account_label_for_provider(provider);
    // Routing must not synchronously query every login's usage endpoint. The
    // live request is the authoritative probe and failures establish a scoped
    // cooldown, which we can inspect without network IO or switching accounts.
    let labels: Vec<String> = match provider {
        ActiveProvider::Claude => crate::auth::claude::list_accounts()
            .unwrap_or_default()
            .into_iter()
            .map(|account| account.label)
            .collect(),
        ActiveProvider::OpenAI => crate::auth::codex::list_accounts()
            .unwrap_or_default()
            .into_iter()
            .map(|account| account.label)
            .collect(),
        _ => Vec::new(),
    };
    // Only auto-switch pool members rotate, cycling in the user's order from
    // the account after the current one.
    crate::auth::account_pool::AccountPool::load().rotation(
        prefix,
        current_label.as_deref(),
        &labels,
    )
}

pub(super) fn same_provider_account_candidates(provider: ActiveProvider) -> Vec<String> {
    // Never clear a known cooldown just to try the same spent login again.
    same_provider_account_rotation(provider)
        .into_iter()
        .filter(|label| {
            crate::routing_availability::provider_unavailability_detail_for_account_label(
                super::MultiProvider::provider_key(provider),
                Some(label),
            )
            .is_none()
                && multi_account_provider_kind(provider)
                    .is_none_or(|kind| !crate::usage::account_known_exhausted(kind, label))
        })
        .collect()
}

/// Whether another pool login is ready, based on local account cooldowns only.
pub fn has_eligible_alternate_account(provider: &str) -> bool {
    let provider = match provider {
        "claude" | "anthropic" => ActiveProvider::Claude,
        "openai" => ActiveProvider::OpenAI,
        _ => return false,
    };
    same_provider_account_failover_enabled()
        && active_account_label_for_provider(provider).is_some()
        && !same_provider_account_candidates(provider).is_empty()
}

/// Whether the multi-account router owns an OAuth account failure. Includes
/// cooling-down pool members so the final login in a rotation also returns its
/// failure immediately rather than sleeping before reporting pool exhaustion.
pub fn has_alternate_account_in_pool(provider: &str, model: &str) -> bool {
    let provider = match provider {
        "claude" | "anthropic" => ActiveProvider::Claude,
        "openai" => ActiveProvider::OpenAI,
        _ => return false,
    };
    !routing_decides(provider, model)
        && same_provider_account_failover_enabled()
        && active_account_label_for_provider(provider).is_some()
        && !same_provider_account_rotation(provider).is_empty()
}

pub(super) fn account_switch_guidance(provider: ActiveProvider) -> Option<String> {
    let kind = multi_account_provider_kind(provider)?;
    let label = active_account_label_for_provider(provider)?;
    if !crate::auth::account_pool::AccountPool::load().auto_switch() {
        return Some(format!(
            "Auto-switch is off, so Jcode stayed on {} account `{label}`. Switch account yourself or turn Auto-switch on in Accounts.",
            kind.display_name()
        ));
    }
    let alternatives = same_provider_account_candidates(provider);
    Some(if alternatives.is_empty() {
        format!(
            "No alternate {} accounts are ready in the auto-switch pool. Use `/usage` to inspect limits and reset times.",
            kind.display_name()
        )
    } else {
        format!(
            "Alternate {} accounts in the auto-switch pool: {}. Use `/usage` to inspect limits.",
            kind.display_name(),
            alternatives.join(", ")
        )
    })
}

fn error_looks_like_usage_limit(summary: &str) -> bool {
    let lower = summary.to_ascii_lowercase();
    [
        "quota",
        "insufficient_quota",
        "rate limit",
        "rate_limit",
        "rate_limit_exceeded",
        "too many requests",
        "billing",
        "credit",
        "payment required",
        "usage exhausted",
        "limit reached",
        "429",
        "402",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

pub(super) fn maybe_annotate_limit_summary(provider: ActiveProvider, summary: String) -> String {
    if !error_looks_like_usage_limit(&summary) {
        return summary;
    }
    let Some(guidance) = account_switch_guidance(provider) else {
        return summary;
    };
    if summary.contains(&guidance) {
        return summary;
    }
    format!("{}. {}", summary, guidance)
}
