use super::{ALL_OPENAI_MODELS, openrouter};
use crate::auth::pricing_inputs::{anthropic_oauth_subscription_type, openai_effective_auth_mode};
use crate::provider::models::provider_for_model;
use jcode_provider_core::pricing as core_pricing;
use jcode_provider_core::{RouteCheapnessEstimate, RouteCostConfidence, RouteCostSource};

#[cfg(test)]
pub(crate) fn anthropic_api_pricing(model: &str) -> Option<RouteCheapnessEstimate> {
    core_pricing::anthropic_api_pricing(model)
}

pub(crate) fn anthropic_oauth_pricing(model: &str) -> RouteCheapnessEstimate {
    let subscription = anthropic_oauth_subscription_type();
    core_pricing::anthropic_oauth_pricing(model, subscription.as_deref())
}

pub(crate) fn openai_oauth_pricing(model: &str) -> RouteCheapnessEstimate {
    core_pricing::openai_oauth_pricing(model)
}

pub(crate) fn copilot_pricing(model: &str) -> RouteCheapnessEstimate {
    let zero_premium_mode = matches!(
        jcode_env::var("JCODE_COPILOT_PREMIUM").ok().as_deref(),
        Some("0")
    );
    core_pricing::copilot_pricing(model, zero_premium_mode)
}

struct OpenRouterPrices {
    rates: RouteCheapnessEstimate,
    cache_write_usd_per_mtok: Option<f64>,
}

fn openrouter_prices_from_model(
    pricing: &openrouter::ModelPricing,
    source: RouteCostSource,
    confidence: RouteCostConfidence,
    note: Option<String>,
) -> Option<OpenRouterPrices> {
    Some(OpenRouterPrices {
        rates: core_pricing::openrouter_pricing_from_token_prices(
            pricing.prompt.as_deref(),
            pricing.completion.as_deref(),
            pricing.input_cache_read.as_deref(),
            source,
            confidence,
            note,
        )?,
        cache_write_usd_per_mtok: pricing.input_cache_write.as_deref().and_then(
            |price| match price.parse::<f64>() {
                Ok(rate) if rate.is_finite() && rate >= 0.0 => Some(rate * 1_000_000.0),
                _ => None,
            },
        ),
    })
}

pub(crate) fn openrouter_pricing_from_model_pricing(
    pricing: &openrouter::ModelPricing,
    source: RouteCostSource,
    confidence: RouteCostConfidence,
    note: Option<String>,
) -> Option<RouteCheapnessEstimate> {
    openrouter_prices_from_model(pricing, source, confidence, note).map(|pricing| pricing.rates)
}

pub(crate) fn openrouter_route_pricing(
    model: &str,
    provider: &str,
) -> Option<RouteCheapnessEstimate> {
    openrouter_prices(model, provider).map(|pricing| pricing.rates)
}

fn openrouter_prices(model: &str, provider: &str) -> Option<OpenRouterPrices> {
    let (model, pinned_provider) = openrouter::parse_model_spec(model);
    let provider = pinned_provider
        .as_ref()
        .map(|pin| pin.name.as_str())
        .unwrap_or(provider);
    let cache = openrouter::load_endpoints_disk_cache_public(&model);
    if let Some((endpoints, _)) = cache.as_ref() {
        if provider == "auto"
            && let Some(best) = endpoints.first()
        {
            return openrouter_prices_from_model(
                &best.pricing,
                RouteCostSource::OpenRouterEndpoint,
                RouteCostConfidence::High,
                Some(format!(
                    "OpenRouter auto route currently prefers {}",
                    best.provider_name
                )),
            );
        }
        if let Some(endpoint) = endpoints.iter().find(|ep| ep.provider_name == provider) {
            return openrouter_prices_from_model(
                &endpoint.pricing,
                RouteCostSource::OpenRouterEndpoint,
                RouteCostConfidence::High,
                Some(format!("OpenRouter endpoint pricing for {}", provider)),
            );
        }
    }

    openrouter::load_model_pricing_disk_cache_public(&model).and_then(|pricing| {
        openrouter_prices_from_model(
            &pricing,
            RouteCostSource::OpenRouterCatalog,
            RouteCostConfidence::Medium,
            Some("OpenRouter model catalog pricing".to_string()),
        )
    })
}

fn usd_to_micros(usd: f64) -> u64 {
    (usd * 1_000_000.0).round() as u64
}

/// Unified metered per-token pricing resolver for any provider/model pair.
///
/// `source_key` is the cross-provider activity key (see
/// [`crate::provider_activity::source_key_for_provider_label`]), e.g.
/// `claude:api-key`, `openai:api-key`, `openrouter`,
/// `openai-compatible:deepseek`, `bedrock`.
///
/// Resolution order:
///   1. Curated static tables (exact, hand-reviewed) for Anthropic/OpenAI.
///   2. OpenRouter endpoint/catalog disk caches for OpenRouter routes.
///   3. The live models.dev pricing catalog cache (140+ providers).
///
/// Returns `None` when nothing can price the route, so callers can
/// distinguish "unknown" from "free" instead of silently guessing.
pub fn metered_pricing_for_source(source_key: &str, model: &str) -> Option<RouteCheapnessEstimate> {
    metered_pricing_for_source_with_tier(source_key, model, None)
}

/// Like [`metered_pricing_for_source`] but honoring the active service tier
/// (`/fast on` priority tier, OpenAI flex) which changes per-token rates on
/// the dual-auth providers' premium models.
pub fn metered_pricing_for_source_with_tier(
    source_key: &str,
    model: &str,
    service_tier: Option<&str>,
) -> Option<RouteCheapnessEstimate> {
    let base = catalog_pricing_for_source(source_key, model, service_tier);
    match configured_cost_override(source_key, model) {
        Some(cost) => apply_cost_override(base, cost),
        None => base,
    }
}

/// Price override from `config.toml` for `model` on an API-key source, in USD
/// per 1M tokens. Looks at `[api_key_profiles.<id>.costs]` for a built-in
/// profile (`openai-compatible:<id>`) and `[providers.<name>.costs]` for a
/// named provider. A key is a model id or a `*` glob, and the most specific
/// match wins.
pub fn configured_cost_override(
    source_key: &str,
    model: &str,
) -> Option<crate::config::ApiKeyModelCost> {
    configured_cost_override_with(crate::config::config(), source_key, model)
}

pub(crate) fn configured_cost_override_with(
    config: &crate::config::Config,
    source_key: &str,
    model: &str,
) -> Option<crate::config::ApiKeyModelCost> {
    if matches!(
        source_key,
        "claude:api-key" | "openai:api-key" | "openrouter"
    ) {
        return None;
    }
    // A labelled account id (`opencode-go:second`) prices like its provider.
    let provider = source_key
        .strip_prefix("openai-compatible:")
        .unwrap_or(source_key);
    let provider = provider.split(':').next().unwrap_or(provider);
    let costs = if source_key.starts_with("openai-compatible:") || {
        crate::provider_catalog::openai_compatible_profile_by_id(provider).is_some()
    } {
        config.api_key_profile_costs(provider)?
    } else {
        // The ledger slugs a named provider's name, so match either form.
        let slug = |name: &str| {
            name.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect::<String>()
        };
        &config
            .providers
            .iter()
            .find(|(name, _)| name.as_str() == provider || slug(name) == provider)?
            .1
            .costs
    };
    let model = model.trim();
    costs
        .iter()
        .filter_map(|(pattern, cost)| {
            let glob = jcode_routing_policy::ModelGlob::parse(pattern)?;
            glob.matches(model).then_some((
                pattern.trim().len(),
                pattern.eq_ignore_ascii_case(model),
                *cost,
            ))
        })
        .max_by_key(|(len, exact, _)| (*exact, *len))
        .map(|(_, _, cost)| cost)
}

fn apply_cost_override(
    base: Option<RouteCheapnessEstimate>,
    cost: crate::config::ApiKeyModelCost,
) -> Option<RouteCheapnessEstimate> {
    let valid = |price: Option<f64>| price.filter(|price| price.is_finite() && *price >= 0.0);
    let input = valid(cost.input).map(usd_to_micros).or_else(|| {
        base.as_ref()
            .and_then(|base| base.input_price_per_mtok_micros)
    })?;
    let output = valid(cost.output).map(usd_to_micros).or_else(|| {
        base.as_ref()
            .and_then(|base| base.output_price_per_mtok_micros)
    })?;
    let cache_read = valid(cost.cache_read).map(usd_to_micros).or_else(|| {
        base.as_ref()
            .and_then(|base| base.cache_read_price_per_mtok_micros)
    });
    let fully_configured = valid(cost.input).is_some() && valid(cost.output).is_some();
    let (source, confidence) = match &base {
        Some(base) if !fully_configured => (base.source, base.confidence),
        _ => (
            RouteCostSource::PublicApiPricing,
            RouteCostConfidence::Exact,
        ),
    };
    Some(RouteCheapnessEstimate::metered(
        source,
        confidence,
        input,
        output,
        cache_read,
        Some("price override from config.toml".to_string()),
    ))
}

fn catalog_pricing_for_source(
    source_key: &str,
    model: &str,
    service_tier: Option<&str>,
) -> Option<RouteCheapnessEstimate> {
    // 1. Curated static tables.
    let static_estimate = match source_key {
        "claude:api-key" => core_pricing::anthropic_api_pricing_with_tier(model, service_tier),
        "openai:api-key" => core_pricing::openai_api_pricing_with_tier(model, service_tier),
        _ => None,
    };
    if static_estimate.is_some() {
        return static_estimate;
    }

    // 2. OpenRouter's own caches carry per-endpoint pricing, which is more
    // precise than any catalog average for the route actually used.
    if source_key == "openrouter"
        && let Some(estimate) = openrouter_route_pricing(model, "auto")
    {
        return Some(estimate);
    }

    // 3. Live models.dev catalog (disk cache; refreshes in the background).
    let (cost, matched) = crate::model_pricing::lookup_with_provenance(source_key, model)?;
    // A price borrowed from other providers' listings (reseller fallback) is
    // a reasonable estimate, not the route's own published rate.
    let (confidence, note) = match matched {
        crate::model_pricing::PricingMatch::ProviderTable => {
            (RouteCostConfidence::High, "models.dev pricing catalog")
        }
        crate::model_pricing::PricingMatch::CrossProvider => (
            RouteCostConfidence::Medium,
            "models.dev pricing catalog (inferred from other providers)",
        ),
    };
    Some(RouteCheapnessEstimate::metered(
        RouteCostSource::ModelsDevCatalog,
        confidence,
        usd_to_micros(cost.input_usd_per_mtok),
        usd_to_micros(cost.output_usd_per_mtok),
        cost.cache_read_usd_per_mtok.map(usd_to_micros),
        Some(note.to_string()),
    ))
}

fn opencode_go_worker_pricing(
    model: &str,
    at: chrono::DateTime<chrono::Utc>,
) -> Option<RouteCheapnessEstimate> {
    use chrono::{Datelike, Timelike};
    // https://opencode.ai/inference/go/v1/models publishes the Go token rates
    // and the UTC peak schedule. These rates measure usage, not cash charged.
    let (input, output, cached) = match model {
        "deepseek-v4.1-flash" | "deepseek-v4.1-flash-1017" => (0.15, 0.60, 0.003),
        "deepseek-v4-pro" | "deepseek-v4-pro-0813" => (0.66, 1.98, 0.022),
        _ => return None,
    };
    let peak = at.weekday().number_from_monday() <= 5 && matches!(at.hour(), 1..=3 | 6..=9);
    let rate = |price: f64| usd_to_micros(if peak { price * 2.0 } else { price });
    Some(RouteCheapnessEstimate::metered(
        RouteCostSource::PublicApiPricing,
        RouteCostConfidence::High,
        rate(input),
        rate(output),
        Some(rate(cached)),
        Some("OpenCode Go usage rates".into()),
    ))
}

/// Estimated USD for one request's reported token usage on a per-token route.
///
/// `source_key` uses the activity-ledger convention (`claude:api-key`,
/// `openai:api-key`, `openrouter`, `openai-compatible:<id>`). Returns `None`
/// when the route cannot be priced, so callers can show "unknown" instead of
/// a misleading `$0`.
///
/// Providers report usage in two conventions. Anthropic splits cache reads and
/// writes out of `input`. OpenAI and OpenRouter count both inside `input`.
/// For unclassified providers, cache writes or reads larger than input imply split accounting.
pub fn metered_usage_cost_usd(
    source_key: &str,
    model: &str,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_creation: u64,
) -> Option<f64> {
    usage_cost_micros(
        source_key,
        model,
        AttemptTokenUsage {
            input,
            output,
            cache_read,
            cache_write: cache_creation,
            ..Default::default()
        },
        None,
    )
    .map(|micros| micros / 1_000_000.0)
}

#[derive(Default)]
pub struct AttemptTokenUsage {
    pub input: u64,
    /// Billable output, including reasoning already counted by the provider.
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cache_write_long_ttl: Option<u64>,
}

pub fn attempt_usage_cost_micros(
    source_key: &str,
    model: &str,
    usage: AttemptTokenUsage,
    service_tier: Option<&str>,
) -> Option<u64> {
    // Round up so repeated sub-microdollar requests still consume budget.
    usage_cost_micros(source_key, model, usage, service_tier).map(|micros| micros.ceil() as u64)
}

fn usage_cost_micros(
    source_key: &str,
    model: &str,
    usage: AttemptTokenUsage,
    service_tier: Option<&str>,
) -> Option<f64> {
    let AttemptTokenUsage {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_long_ttl,
    } = usage;
    let anthropic = source_key == "claude:api-key";
    let openai = source_key == "openai:api-key";
    let router = if source_key == "openrouter" {
        openrouter_prices(model, "auto")
    } else {
        None
    };
    let openrouter_write_price = router
        .as_ref()
        .and_then(|price| price.cache_write_usd_per_mtok);
    let estimate = if let Some(router) = router {
        router.rates
    } else if anthropic && service_tier == Some("fast") {
        core_pricing::anthropic_api_fast_pricing(model)?
    } else if source_key == "openai-compatible:opencode-go" {
        let base = opencode_go_worker_pricing(model, chrono::Utc::now());
        if let Some(base) = base {
            match configured_cost_override(source_key, model) {
                Some(cost) => apply_cost_override(Some(base), cost)?,
                None => base,
            }
        } else {
            metered_pricing_for_source_with_tier(source_key, model, service_tier)?
        }
    } else {
        metered_pricing_for_source_with_tier(source_key, model, service_tier)?
    };
    let per_tok = |micros: u64| micros as f64;
    let input_price = per_tok(estimate.input_price_per_mtok_micros?);
    let output_price = per_tok(estimate.output_price_per_mtok_micros?);
    let read_price = estimate
        .cache_read_price_per_mtok_micros
        .map(per_tok)
        .unwrap_or(input_price);
    let split = split_cache_accounting(source_key, input, cache_read, cache_write);
    let fresh = if split {
        input
    } else {
        input.saturating_sub(cache_read).saturating_sub(cache_write)
    };
    let long_writes = cache_write_long_ttl
        .filter(|long| *long <= cache_write)
        .unwrap_or_else(|| {
            if anthropic && super::anthropic::is_cache_ttl_1h() {
                cache_write
            } else {
                0
            }
        });
    let write_cost = openrouter_write_price
        .or_else(|| configured_cost_override(source_key, model).and_then(|cost| cost.cache_write))
        .filter(|price| price.is_finite() && *price >= 0.0)
        .map_or_else(
            || {
                let (short, long) = match (anthropic, openai) {
                    (true, _) => (1.25, 2.0),
                    (_, true) => (1.25, 2.5),
                    _ => (1.0, 1.0),
                };
                ((cache_write - long_writes) as f64 * short + long_writes as f64 * long)
                    * input_price
            },
            |price| cache_write as f64 * price * 1_000_000.0,
        );

    // Apply the published context rate to the whole request, including cache.
    let prompt = metered_prompt_tokens(source_key, input, cache_read, cache_write);
    let (input_multiplier, output_multiplier) = if openai {
        core_pricing::openai_usage_context_multipliers(model, prompt, service_tier)
    } else if anthropic
        && jcode_provider_core::model_id::strip_date_suffix(
            model.strip_suffix("[1m]").unwrap_or(model),
        ) == "claude-haiku-5-5"
        && prompt > 100_000
    {
        (5.0, 5.0)
    } else {
        (1.0, 1.0)
    };
    let cost = ((fresh as f64 * input_price + cache_read as f64 * read_price + write_cost)
        * input_multiplier
        + output as f64 * output_price * output_multiplier)
        / 1_000_000.0;
    cost.is_finite().then_some(cost)
}

fn split_cache_accounting(source: &str, input: u64, reads: u64, writes: u64) -> bool {
    source.starts_with("claude")
        || (!source.starts_with("openai:")
            && !source.starts_with("openai-compatible:")
            && source != "openrouter"
            && (writes > 0 || reads > input))
}

pub fn metered_prompt_tokens(source: &str, input: u64, reads: u64, writes: u64) -> u64 {
    if split_cache_accounting(source, input, reads, writes) {
        input.saturating_add(reads).saturating_add(writes)
    } else {
        input
    }
}

pub(crate) fn cheapness_for_route(
    model: &str,
    provider: &str,
    api_method: &str,
) -> Option<RouteCheapnessEstimate> {
    use jcode_provider_core::{AuthMode, AuthRoute, DualAuthProvider};

    // Dual-auth (Anthropic/OpenAI OAuth-vs-API) methods are recognized through
    // the single shared parser so pricing never disagrees with the routing
    // layer about whether a route is subscription (OAuth) or metered (API key).
    if let Some(route) = AuthRoute::parse(api_method) {
        return match (route.provider, route.mode) {
            (DualAuthProvider::Anthropic, AuthMode::Oauth) => Some(anthropic_oauth_pricing(model)),
            (DualAuthProvider::Anthropic, AuthMode::ApiKey) => {
                // Bare `api-key` only means Anthropic when the route's provider
                // label says so; otherwise fall through to the non-dual arms.
                if provider == "Anthropic" {
                    metered_pricing_for_source("claude:api-key", model)
                } else {
                    None
                }
            }
            (DualAuthProvider::OpenAI, AuthMode::ApiKey) => Some(
                metered_pricing_for_source("openai:api-key", model)
                    .unwrap_or_else(|| openai_oauth_pricing(model)),
            ),
            (DualAuthProvider::OpenAI, AuthMode::Oauth) => {
                // An "OAuth" route still bills per token when only an API key is
                // actually configured, so honor the live effective auth mode.
                if openai_effective_auth_mode() == "api-key" {
                    Some(
                        metered_pricing_for_source("openai:api-key", model)
                            .unwrap_or_else(|| openai_oauth_pricing(model)),
                    )
                } else {
                    Some(openai_oauth_pricing(model))
                }
            }
        };
    }

    if let Some(profile_id) = api_method.strip_prefix("openai-compatible:") {
        return metered_pricing_for_source(&format!("openai-compatible:{}", profile_id), model);
    }

    match api_method {
        "copilot" => Some(copilot_pricing(model)),
        "openrouter" => {
            let model_id = if model.contains('/') {
                model.to_string()
            } else if provider_for_model(model) == Some("claude") {
                format!("anthropic/{}", model)
            } else if ALL_OPENAI_MODELS.contains(&model) {
                format!("openai/{}", model)
            } else {
                model.to_string()
            };
            openrouter_route_pricing(&model_id, provider)
                .or_else(|| metered_pricing_for_source("openrouter", &model_id))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env;
    use jcode_provider_core::{RouteBillingKind, RouteCostConfidence, RouteCostSource};

    #[test]
    fn responses_cost_prices_each_cache_write_ttl_and_total_output_once() {
        let usage = AttemptTokenUsage {
            input: 12_000,
            output: 260,
            cache_read: 4_000,
            cache_write: 7_000,
            cache_write_long_ttl: Some(4_000),
        };
        assert_eq!(
            attempt_usage_cost_micros("openai:api-key", "gpt-6.2-sol", usage, Some("fast")),
            Some(65_000)
        );
    }

    #[test]
    fn prompt_totals_include_cached_reads_and_writes_once() {
        for source in ["openrouter", "openai:api-key", "openai-compatible:fixture"] {
            assert_eq!(metered_prompt_tokens(source, 1_000, 800, 100), 1_000);
        }
        assert_eq!(
            metered_prompt_tokens("claude:api-key", 100, 800, 100),
            1_000
        );
    }

    #[test]
    fn long_context_is_measured_in_total_prompt_tokens() {
        for (source, model, input, cached, expected) in [
            ("openai:api-key", "gpt-6.2-sol", 272_001, 272_000, 54_419),
            ("claude:api-key", "claude-haiku-5-5", 1, 100_000, 5_003),
        ] {
            let usage = AttemptTokenUsage {
                input,
                output: 1,
                cache_read: cached,
                ..Default::default()
            };
            assert_eq!(
                attempt_usage_cost_micros(source, model, usage, None),
                Some(expected)
            );
        }
    }

    #[test]
    fn opencode_go_peak_applies_only_during_published_utc_windows() {
        for (utc, expected) in [
            ("2026-12-04T03:59:59Z", 300_000),
            ("2026-12-04T04:00:00Z", 150_000),
            ("2026-12-04T06:00:00Z", 300_000),
            ("2026-12-05T06:00:00Z", 150_000),
        ] {
            let estimate =
                opencode_go_worker_pricing("deepseek-v4.1-flash", utc.parse().unwrap()).unwrap();
            assert_eq!(estimate.input_price_per_mtok_micros, Some(expected));
        }
    }

    #[test]
    fn metered_usage_cost_prices_split_and_subset_accounting() {
        // Sonnet 4.5 API: $3 input, $15 output, $0.30 cache read per MTok.
        let anthropic = metered_usage_cost_usd(
            "claude:api-key",
            "claude-sonnet-4-5",
            1_000_000,
            100_000,
            1_000_000,
            0,
        )
        .unwrap();
        assert!((anthropic - (3.0 + 1.5 + 0.3)).abs() < 1e-9, "{anthropic}");
        // Unpriced routes are unknown, never $0.
        assert!(metered_usage_cost_usd("cursor", "whatever", 1, 1, 0, 0).is_none());
    }

    fn with_clean_provider_test_env<T>(f: impl FnOnce() -> T) -> T {
        let _guard = crate::storage::lock_test_env();
        let temp = tempfile::tempdir().expect("tempdir");
        let prev_home = jcode_env::var_os("JCODE_HOME");
        let prev_openai_api_key = jcode_env::var_os("OPENAI_API_KEY");
        let prev_copilot_premium = jcode_env::var_os("JCODE_COPILOT_PREMIUM");
        crate::auth::claude::set_active_account_override(None);
        crate::auth::codex::set_active_account_override(None);
        env::set_var("JCODE_HOME", temp.path());
        env::remove_var("OPENAI_API_KEY");
        env::remove_var("JCODE_COPILOT_PREMIUM");

        let result = f();

        crate::auth::claude::set_active_account_override(None);
        crate::auth::codex::set_active_account_override(None);
        if let Some(prev_home) = prev_home {
            env::set_var("JCODE_HOME", prev_home);
        } else {
            env::remove_var("JCODE_HOME");
        }
        if let Some(prev_openai_api_key) = prev_openai_api_key {
            env::set_var("OPENAI_API_KEY", prev_openai_api_key);
        } else {
            env::remove_var("OPENAI_API_KEY");
        }
        if let Some(prev_copilot_premium) = prev_copilot_premium {
            env::set_var("JCODE_COPILOT_PREMIUM", prev_copilot_premium);
        } else {
            env::remove_var("JCODE_COPILOT_PREMIUM");
        }
        result
    }

    #[test]
    fn anthropic_api_pricing_long_context_uses_standard_rates() {
        // Anthropic bills the 1M context window at standard per-token rates.
        let estimate = anthropic_api_pricing("claude-opus-4-6[1m]").expect("priced model");
        assert_eq!(estimate.billing_kind, RouteBillingKind::Metered);
        assert_eq!(estimate.source, RouteCostSource::PublicApiPricing);
        assert_eq!(estimate.confidence, RouteCostConfidence::Exact);
        assert_eq!(estimate.input_price_per_mtok_micros, Some(5_000_000));
        assert_eq!(estimate.output_price_per_mtok_micros, Some(25_000_000));
        assert_eq!(estimate.cache_read_price_per_mtok_micros, Some(500_000));
    }

    #[test]
    fn openrouter_pricing_from_model_pricing_parses_token_prices() {
        let pricing = openrouter::ModelPricing {
            prompt: Some("0.0000025".to_string()),
            completion: Some("0.000015".to_string()),
            input_cache_read: Some("0.00000025".to_string()),
            input_cache_write: Some("0.000003".to_string()),
        };
        let prices = openrouter_prices_from_model(
            &pricing,
            RouteCostSource::OpenRouterCatalog,
            RouteCostConfidence::Medium,
            Some("test".to_string()),
        )
        .expect("parsed pricing");

        assert_eq!(prices.rates.input_price_per_mtok_micros, Some(2_500_000));
        assert_eq!(prices.rates.output_price_per_mtok_micros, Some(15_000_000));
        assert_eq!(prices.rates.cache_read_price_per_mtok_micros, Some(250_000));
        assert_eq!(prices.cache_write_usd_per_mtok, Some(3.0));
    }

    #[test]
    fn openrouter_pinned_endpoint_pricing_strips_pin_and_uses_endpoint_price() {
        // Regression for #1095: `model@Provider` pins used to miss both the
        // endpoint cache and the catalog and fall back to generic defaults.
        let _guard = crate::storage::lock_test_env();
        let prev_ns = jcode_env::var_os("JCODE_OPENROUTER_CACHE_NAMESPACE");
        let namespace = format!("pricing-test-{}", std::process::id());
        env::set_var("JCODE_OPENROUTER_CACHE_NAMESPACE", &namespace);

        let model = "deepseek/deepseek-v4-pro-0813";
        let endpoints: Vec<openrouter::EndpointInfo> = serde_json::from_value(serde_json::json!([
            {
                "provider_name": "DeepInfra",
                "pricing": { "prompt": "0.0000003", "completion": "0.0000012" }
            },
            {
                "provider_name": "Sail Research",
                "pricing": {
                    "prompt": "0.0000005",
                    "completion": "0.0000015",
                    "input_cache_read": "0.0000001",
                    "input_cache_write": "0.0000008"
                }
            }
        ]))
        .expect("endpoints");
        openrouter::save_endpoints_disk_cache(model, &endpoints);

        let pinned = openrouter_route_pricing(&format!("{model}@Sail Research"), "auto")
            .expect("pinned endpoint priced");
        assert_eq!(pinned.source, RouteCostSource::OpenRouterEndpoint);
        assert_eq!(pinned.input_price_per_mtok_micros, Some(500_000));
        let usage = AttemptTokenUsage {
            input: 1_000,
            cache_read: 800,
            cache_write: 100,
            output: 100,
            ..Default::default()
        };
        assert_eq!(
            attempt_usage_cost_micros("openrouter", &format!("{model}@Sail Research"), usage, None),
            Some(360) // 100 × .5 + 800 × .1 + 100 × .8 + 100 × 1.5 µUSD.
        );
        assert_eq!(pinned.output_price_per_mtok_micros, Some(1_500_000));

        let bare = openrouter_route_pricing(model, "auto").expect("auto route priced");
        assert_eq!(bare.input_price_per_mtok_micros, Some(300_000));

        let _ = std::fs::remove_file(
            jcode_env::home_dir()
                .unwrap_or_else(|| std::path::PathBuf::from("."))
                .join(".jcode")
                .join("cache")
                .join(format!(
                    "{namespace}_endpoints_deepseek__deepseek-v4-pro-0813.json"
                )),
        );
        match prev_ns {
            Some(prev) => env::set_var("JCODE_OPENROUTER_CACHE_NAMESPACE", prev),
            None => env::remove_var("JCODE_OPENROUTER_CACHE_NAMESPACE"),
        }
    }

    #[test]
    fn cheapness_for_openai_route_falls_back_to_subscription_for_unpriced_api_key_models() {
        with_clean_provider_test_env(|| {
            env::set_var("OPENAI_API_KEY", "test-key");
            let estimate = cheapness_for_route("gpt-4.1-mini", "OpenAI", "openai-oauth")
                .expect("cheapness estimate");
            assert_eq!(estimate.billing_kind, RouteBillingKind::Subscription);
            assert_eq!(estimate.source, RouteCostSource::PublicPlanPricing);
        });
    }

    #[test]
    fn cheapness_for_openai_route_prefers_metered_api_prices_when_available() {
        with_clean_provider_test_env(|| {
            env::set_var("OPENAI_API_KEY", "test-key");
            let estimate = cheapness_for_route("gpt-5.4", "OpenAI", "openai-oauth")
                .expect("cheapness estimate");
            assert_eq!(estimate.billing_kind, RouteBillingKind::Metered);
            assert_eq!(estimate.source, RouteCostSource::PublicApiPricing);
        });
    }

    #[test]
    fn copilot_zero_mode_marks_estimate_high_confidence_and_zero_reference_cost() {
        with_clean_provider_test_env(|| {
            env::set_var("JCODE_COPILOT_PREMIUM", "0");
            let estimate = copilot_pricing("claude-opus-4-6");
            assert_eq!(estimate.billing_kind, RouteBillingKind::IncludedQuota);
            assert_eq!(estimate.confidence, RouteCostConfidence::High);
            assert_eq!(estimate.estimated_reference_cost_micros, Some(0));
        });
    }

    #[test]
    fn unified_resolver_prefers_static_tables_then_models_dev_catalog() {
        with_clean_provider_test_env(|| {
            crate::model_pricing::clear_memory_cache_for_tests();
            crate::model_pricing::save_test_cache(&[
                (
                    "anthropic",
                    "claude-sonnet-4-6",
                    crate::model_pricing::ModelCost {
                        // Deliberately wrong so the test proves the curated
                        // static table wins over the catalog.
                        input_usd_per_mtok: 99.0,
                        output_usd_per_mtok: 99.0,
                        cache_read_usd_per_mtok: None,
                        cache_write_usd_per_mtok: None,
                    },
                ),
                (
                    "deepseek",
                    "deepseek-v4-flash",
                    crate::model_pricing::ModelCost {
                        input_usd_per_mtok: 0.14,
                        output_usd_per_mtok: 0.28,
                        cache_read_usd_per_mtok: Some(0.0028),
                        cache_write_usd_per_mtok: None,
                    },
                ),
            ]);

            // Static table wins for curated Anthropic models.
            let sonnet = metered_pricing_for_source("claude:api-key", "claude-sonnet-4-6")
                .expect("priced model");
            assert_eq!(sonnet.source, RouteCostSource::PublicApiPricing);
            assert_eq!(sonnet.input_price_per_mtok_micros, Some(3_000_000));

            // Compatible profiles resolve through the models.dev catalog.
            let flash =
                metered_pricing_for_source("openai-compatible:deepseek", "deepseek-v4-flash")
                    .expect("priced model");
            assert_eq!(flash.source, RouteCostSource::ModelsDevCatalog);
            assert_eq!(flash.input_price_per_mtok_micros, Some(140_000));
            assert_eq!(flash.output_price_per_mtok_micros, Some(280_000));
            assert_eq!(flash.cache_read_price_per_mtok_micros, Some(2_800));

            // Unknown models return None instead of a fabricated price.
            assert!(
                metered_pricing_for_source("openai-compatible:deepseek", "unknown-model").is_none()
            );

            crate::model_pricing::clear_memory_cache_for_tests();
        });
    }
}

#[cfg(test)]
#[path = "pricing_override_tests.rs"]
mod pricing_override_tests;
