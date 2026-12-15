//! Subscription usage tracking.
//!
//! Fetches usage information from Anthropic's OAuth usage endpoint and OpenAI's ChatGPT wham/usage endpoint.

use crate::auth;
mod accessors;
mod account_fetch;
pub use account_fetch::fetch_oauth_account_usage;
mod anthropic_banked;
mod anthropic_fable_reset;
mod anthropic_reset;
mod anthropic_saved_reset;
mod imported_banked;
pub(crate) use anthropic_fable_reset::{auto_reset_fable_usage, auto_reset_fable_usage_with};
mod anthropic_response;
pub(crate) use anthropic_response::invalidate_auth_failure as invalidate_anthropic_usage_auth_failure;
pub use anthropic_response::record_anthropic_response_limits;
mod antigravity;
mod api_keys;
pub(crate) use api_keys::refresh_routing_account;
mod banked;
pub use banked::{
    AccountBankedResets, anthropic_resets_line, cached_account_banked_resets, provider_resets_line,
};
mod cache;
mod credits;
mod disk_cache;
mod display;
mod exhaustion_deadline;
mod flight;
mod local_activity;
mod model;
mod model_window;
mod openai_helpers;
mod openai_response;
mod openai_seat;
pub use openai_response::{openai_response_generation, record_openai_response_limits};
mod openai_reset;
pub(crate) use openai_reset::{auto_reset_weekly_usage, auto_reset_weekly_usage_with};

/// Why an earned reset is spent automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetMode {
    /// The account is at its limit: the provider's own exhaustion checks apply.
    AtWall,
    /// A grant lapses within this many seconds and its window has used quota.
    /// Redeeming now restores that quota instead of losing the grant.
    Expiring { within_secs: i64 },
}
#[cfg(test)]
mod anthropic_org_tests;
#[cfg(test)]
mod anthropic_probe_tests;
#[cfg(test)]
mod egress_tests;
#[cfg(test)]
mod loopback_tests;
mod provider_fetch;
mod redacted_dump;
pub use redacted_dump::dump_redacted_usage;
#[cfg(test)]
mod credit_pool_tests;
mod remote_accounts;
mod routing_readings;
#[cfg(test)]
mod routing_readings_tests;
#[cfg(test)]
pub(crate) use remote_accounts::run_remote_account_test_in_subprocess;
mod startup_snapshot;
pub use accessors::*;
pub use anthropic_banked::AnthropicBankedResets;
pub use anthropic_reset::{
    AnthropicLimitResetOffer, AnthropicLimitResetOutcome, AnthropicLimitResetUnavailable,
    PendingAnthropicLimitReset, consume_anthropic_limit_reset,
    invalidate_anthropic_usage_reset_state, prepare_anthropic_limit_reset,
};
pub use anthropic_saved_reset::{
    PendingSavedClaudeReset, SavedClaudeResetUnavailable, consume_saved_claude_reset,
    prepare_saved_claude_reset,
};
use api_keys::enqueue_api_key_usage_tasks;
use cache::*;
pub use cache::{
    account_known_exhausted, cached_account_usage_snapshot, cached_account_usage_status_snapshot,
    cached_account_usage_windows, cached_anthropic_usage_for_label,
};
pub use credits::credits_line;
pub(crate) use cache::{hydrate_persisted_account_usage, request_account_exhausted};
pub use disk_cache::{
    export_last_good as export_limits_snapshot, import_last_good as import_limits_snapshot,
};
pub use exhaustion_deadline::account_exhaustion_deadline;
pub use jcode_usage_types::{
    AccountIdentity, CredentialKind, CreditUnit, CreditsReport, CreditsState, OpenAiResetCredits,
    ProviderUsage, ProviderUsageProgress, SpendCap, UsageLimit,
};
pub use jcode_usage_types::{BankedGrant, BankedGrantStatus};
pub use model::*;
pub use model_window::{ModelWindowReading, model_window_reading};
pub use openai_reset::{
    OpenAiUsageResetOutcome, PendingOpenAiUsageReset, consume_openai_usage_reset,
    invalidate_openai_usage_cache, invalidate_openai_usage_reset_state, prepare_openai_usage_reset,
    prepare_openai_usage_reset_for_account,
};
use provider_fetch::*;
pub use remote_accounts::{
    clear_remote_account_usage, remote_account_banked_resets, remote_account_list,
    remote_account_usage_received, set_remote_account_usage,
};
#[cfg(test)]
pub(crate) use routing_readings::publish_opencode_limits;
pub(crate) use routing_readings::{
    account_grants, anthropic_account_readings, openai_account_balances, openai_account_readings,
    published_account_readings,
};
pub use startup_snapshot::{
    AccountUsageStartupPublisher, hydrate_remote_account_usage,
    hydrate_remote_account_usage_for_generation,
};

use anyhow::{Context, Result};
pub use display::{
    format_reset_compact, format_reset_time, format_usage_bar, resets_summary, usage_reading,
};
use display::{format_token_count, humanize_key, provider_usage_cache_is_fresh};
use openai_helpers::{parse_openai_usage_payload, usage_percent_to_ratio};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

/// Anthropic OAuth API root. Usage, saved resets and session resets live under it.
const OAUTH_API_BASE: &str = "https://api.anthropic.com/api/oauth";

// Include monthly spend even when the saved plan is missing or outdated.
const USAGE_QUERY: &str = "cedar_ember=1";

/// Second read, only when no saved reset is spendable: the session-reset
/// (`juniper_tide`) program.
const SESSION_RESET_QUERY: &str = "at_wall=1&skip_spend=1";

/// Cache duration (refresh every 5 minutes - usage data is slow-changing)
const CACHE_DURATION: Duration = Duration::from_secs(300);

/// Conservative Anthropic polling policy, not a provider-guaranteed allowance.
const ANTHROPIC_CACHE_DURATION: Duration = Duration::from_secs(900);

/// Error backoff duration (wait 5 minutes before retrying after auth/credential errors)
const ERROR_BACKOFF: Duration = Duration::from_secs(300);

/// Network/transport failures (no HTTP response) are usually momentary, so
/// retry them much sooner than auth or API errors.
const TRANSPORT_ERROR_BACKOFF: Duration = Duration::from_secs(30);

/// How long a last-good OpenAI snapshot may stand in for a failed transport probe.
const TRANSPORT_LAST_GOOD_MAX_AGE: Duration = Duration::from_secs(900);

/// Prefix of OpenAI usage errors where the request never got an HTTP response.
const TRANSPORT_ERROR_PREFIX: &str = "Failed to fetch: ";

/// In-request retry delays for transport failures before giving up.
const TRANSIENT_RETRY_DELAYS_MS: [u64; 2] = [500, 1500];

/// Rate limit backoff duration (wait 15 minutes before retrying after 429 errors)
const RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(900);

/// Minimum interval between /usage command fetches (per provider).
const PROVIDER_USAGE_CACHE_TTL: Duration = Duration::from_secs(120);

/// Cached provider usage reports (used by /usage command).
/// Keyed by provider display name.
type ProviderUsageCache = std::sync::Mutex<HashMap<String, (Instant, ProviderUsage)>>;
static PROVIDER_USAGE_CACHE: std::sync::OnceLock<ProviderUsageCache> = std::sync::OnceLock::new();

async fn fetch_anthropic_usage_data(
    access_token: String,
    cache_key: String,
    account_label: Option<&str>,
) -> Result<UsageData> {
    let account_label = account_label.map(str::to_owned);
    flight::fetch(cache_key.clone(), || {
        fetch_anthropic_usage_data_uncached(access_token, cache_key, OAUTH_API_BASE, account_label)
    })
    .await
}

/// One authorized `GET {base}/usage?{query}`.
fn usage_request(
    client: &reqwest::Client,
    base: &str,
    query: &str,
    access_token: &str,
) -> reqwest::RequestBuilder {
    crate::auth::anthropic::apply_claude_account_headers(
        client.get(format!("{base}/usage?{query}")),
        access_token,
    )
}

/// The session-reset block, read only when no saved reset can be spent.
/// Any failure is unknown (`None`), never a denial, and never fails the usage read.
async fn read_session_reset(
    client: &reqwest::Client,
    base: &str,
    access_token: &str,
) -> Option<serde_json::Value> {
    let response = usage_request(client, base, SESSION_RESET_QUERY, access_token)
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        crate::logging::info(&format!(
            "Claude session-reset lookup answered HTTP {}",
            response.status().as_u16()
        ));
        return None;
    }
    let body: serde_json::Value = response.json().await.ok()?;
    body.get("juniper_tide")
        .filter(|block| block.is_object())
        .cloned()
}

async fn fetch_anthropic_usage_data_uncached(
    access_token: String,
    cache_key: String,
    base: &str,
    account_label: Option<String>,
) -> Result<UsageData> {
    let mut request_log = flight::RequestLog::new(&cache_key);
    let probe_started = Instant::now();
    // Quota meters leave from the same egress as the account's inference.
    let client = crate::egress::client("claude", account_label.as_deref()).await?;
    let response = usage_request(&client, base, USAGE_QUERY, &access_token)
        .send()
        .await;

    let response = match response {
        Ok(response) => response,
        Err(e) => {
            return cache_anthropic_usage_failure(
                cache_key,
                format!("Failed to fetch usage data: {}", e),
            );
        }
    };

    request_log.received(
        response.status().as_u16(),
        response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()),
    );
    if !response.status().is_success() {
        let status = response.status();
        // Cache the status immediately: a stalled error body must not discard
        // a received 429 when an outer timeout cancels the request.
        let message = format!("Usage API error ({})", status);
        return cache_anthropic_usage_failure_with_hint(
            cache_key,
            message,
            response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
        );
    }

    let data: UsageResponse = match response.json().await {
        Ok(data) => data,
        Err(error) => {
            return cache_anthropic_usage_failure(
                cache_key,
                format!("Failed to parse usage response: {error}"),
            );
        }
    };

    let quota_known = data
        .five_hour
        .as_ref()
        .and_then(|window| window.utilization)
        .is_some()
        && data
            .seven_day
            .as_ref()
            .and_then(|window| window.utilization)
            .is_some();
    let spendable_saved_reset = anthropic_banked::banked_from_status(
        &serde_json::json!({"cedar_ember": data.cedar_ember}),
        None,
        chrono::Utc::now(),
    )
    .is_some_and(|banked| banked.usable_count > 0);
    let session_reset = if spendable_saved_reset {
        None
    } else {
        read_session_reset(&client, base, &access_token).await
    };
    let reset_status = serde_json::json!({
        "juniper_tide": session_reset.or(data.juniper_tide.clone()),
        "cedar_ember": data.cedar_ember,
    });
    let usage = usage_data_from_response(&data);
    if let Some(label) = cache_key.strip_prefix("label:")
        && quota_known
        && !usage.is_stale()
        && [usage.five_hour, usage.seven_day]
            .into_iter()
            .chain(usage.seven_day_opus)
            .chain(usage.model_scoped.iter().map(|window| window.utilization))
            .all(|ratio| ratio.is_finite() && (0.0..0.99).contains(&ratio))
    {
        crate::routing_availability::clear_quota_unavailability_after_probe(
            "claude",
            label,
            probe_started,
        );
    }
    let usage = disk_cache::store_success_with_reset_status(&cache_key, &usage, Some(reset_status));
    store_anthropic_usage(cache_key, usage.clone());
    Ok(usage)
}

/// The structured limit of one `kind` (`session` is the five-hour window,
/// `weekly_all` the seven-day one). Newer responses can carry a window only
/// here, with the flat field null.
fn structured_limit<'a>(
    data: &'a UsageResponse,
    kind: &str,
) -> Option<&'a model::StructuredUsageLimit> {
    data.limits
        .iter()
        .find(|limit| limit.kind.as_deref() == Some(kind) && limit.percent.is_some())
}

/// The cached usage sample a successful Anthropic usage response describes.
fn usage_data_from_response(data: &UsageResponse) -> UsageData {
    let flat =
        |window: &Option<model::UsageWindow>| window.as_ref().and_then(|window| window.utilization);
    let session = structured_limit(data, "session");
    let weekly = structured_limit(data, "weekly_all");
    let mut model_scoped: Vec<ModelScopedUsageWindow> = data
        .limits
        .iter()
        .filter(|limit| limit.kind.as_deref() == Some("weekly_scoped"))
        .filter_map(|limit| {
            let model_name = limit.scope.as_ref()?.model.as_ref()?.display_name.clone()?;
            Some(ModelScopedUsageWindow {
                model_name,
                utilization: usage_percent_to_ratio(limit.percent?),
                resets_at: limit.resets_at.clone(),
            })
        })
        .collect();
    if let Some(sonnet) = data.seven_day_sonnet.as_ref()
        && let Some(percent) = sonnet.utilization
        && !model_scoped
            .iter()
            .any(|window| window.model_name.eq_ignore_ascii_case("sonnet"))
    {
        model_scoped.push(ModelScopedUsageWindow {
            model_name: "Sonnet".to_string(),
            utilization: usage_percent_to_ratio(percent),
            resets_at: sonnet.resets_at.clone(),
        });
    }
    UsageData {
        // A window the response does not report is unknown, never 0% used.
        five_hour: flat(&data.five_hour)
            .or(session.and_then(|limit| limit.percent))
            .map(usage_percent_to_ratio)
            .unwrap_or(-1.0),
        five_hour_resets_at: data
            .five_hour
            .as_ref()
            .and_then(|w| w.resets_at.clone())
            .or_else(|| session.and_then(|limit| limit.resets_at.clone())),
        seven_day: flat(&data.seven_day)
            .or(weekly.and_then(|limit| limit.percent))
            .map(usage_percent_to_ratio)
            .unwrap_or(-1.0),
        seven_day_resets_at: data
            .seven_day
            .as_ref()
            .and_then(|w| w.resets_at.clone())
            .or_else(|| weekly.and_then(|limit| limit.resets_at.clone())),
        seven_day_opus: flat(&data.seven_day_opus).map(usage_percent_to_ratio),
        model_scoped,
        carried_model_windows: Vec::new(),
        extra_usage_enabled: data
            .extra_usage
            .as_ref()
            .and_then(|e| e.is_enabled)
            .unwrap_or(false),
        credits: credits::claude_credits(data),
        fetched_at: Some(Instant::now()),
        last_success_at: Some(Instant::now()),
        refresh_after: None,
        last_error: None,
    }
}

/// A failed request keeps any last-known limits, but marks them as stale and
/// shares the error timestamp for cross-process endpoint backoff.
fn cache_anthropic_usage_failure(cache_key: String, message: String) -> Result<UsageData> {
    cache_anthropic_usage_failure_with_hint(cache_key, message, None)
}

fn cache_anthropic_usage_failure_with_hint(
    cache_key: String,
    message: String,
    retry_after: Option<&str>,
) -> Result<UsageData> {
    let data = disk_cache::store_error_with_hint(&cache_key, &message, retry_after);
    let has_good = data.last_success_at.is_some();
    store_anthropic_usage(cache_key, data.clone());
    if has_good {
        Ok(data)
    } else {
        Err(anyhow::anyhow!(message))
    }
}

/// Fetch usage from all connected providers with OAuth credentials.
/// Returns a list of ProviderUsage, one per provider that has credentials.
/// Results are cached for 2 minutes to avoid hitting rate limits.
pub async fn fetch_all_provider_usage() -> Vec<ProviderUsage> {
    fetch_all_provider_usage_progressive(|_| {}).await
}

/// Fetch usage from all connected providers and report incremental progress as
/// each provider/account finishes. Cached data is emitted immediately when
/// available so the UI can show useful stale/fresh context while live refreshes
/// are still in flight.
pub async fn fetch_all_provider_usage_progressive<F>(on_update: F) -> Vec<ProviderUsage>
where
    F: FnMut(ProviderUsageProgress) + Send,
{
    let cache = PROVIDER_USAGE_CACHE.get_or_init(ProviderUsageCache::default);
    fetch_all_provider_usage_with_cache(cache, on_update).await
}

async fn fetch_all_provider_usage_with_cache<F>(
    cache: &ProviderUsageCache,
    mut on_update: F,
) -> Vec<ProviderUsage>
where
    F: FnMut(ProviderUsageProgress) + Send,
{
    let openai_generation = openai_usage_generation();

    let now = Instant::now();
    let mut cached_results = if let Ok(map) = cache.lock() {
        map.values().map(|(_, r)| r.clone()).collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    local_activity::refresh_cached_oauth_activity(&mut cached_results);
    sort_reports_most_recent_first(&mut cached_results);
    let all_fresh = if let Ok(map) = cache.lock() {
        !map.is_empty()
            && map
                .values()
                .all(|(fetched_at, report)| provider_usage_cache_is_fresh(now, *fetched_at, report))
    } else {
        false
    };

    if all_fresh {
        on_update(ProviderUsageProgress {
            completed: cached_results.len(),
            total: cached_results.len(),
            done: true,
            from_cache: true,
            results: cached_results.clone(),
        });
        return cached_results;
    }

    let mut results = cached_results.clone();
    if !cached_results.is_empty() {
        on_update(ProviderUsageProgress {
            results: cached_results,
            completed: 0,
            total: 0,
            done: false,
            from_cache: true,
        });
    }

    let mut tasks = tokio::task::JoinSet::<Option<ProviderUsage>>::new();
    let total = enqueue_provider_usage_tasks(&mut tasks);

    if total == 0 {
        sync_cached_usage_from_reports(&results, openai_generation).await;
        if let Ok(mut map) = cache.lock() {
            map.clear();
        }
        on_update(ProviderUsageProgress {
            results: results.clone(),
            completed: 0,
            total: 0,
            done: true,
            from_cache: false,
        });
        return results;
    }

    let mut completed = 0usize;
    while let Some(joined) = tasks.join_next().await {
        completed += 1;
        if let Ok(Some(report)) = joined {
            upsert_provider_usage(&mut results, report);
        }

        on_update(ProviderUsageProgress {
            results: results.clone(),
            completed,
            total,
            done: false,
            from_cache: false,
        });
    }

    sync_cached_usage_from_reports(&results, openai_generation).await;

    if let Ok(mut map) = cache.lock()
        && openai_generation == openai_usage_generation()
    {
        map.clear();
        let now = Instant::now();
        for r in &results {
            map.insert(report_key(r).to_owned(), (now, r.clone()));
        }
    }

    on_update(ProviderUsageProgress {
        results: results.clone(),
        completed: total,
        total,
        done: true,
        from_cache: false,
    });

    results
}

fn report_key(report: &ProviderUsage) -> &str {
    report
        .oauth_source_key
        .as_deref()
        .unwrap_or(&report.provider_name)
}

fn upsert_provider_usage(results: &mut Vec<ProviderUsage>, report: ProviderUsage) {
    if let Some(existing) = results
        .iter_mut()
        .find(|existing| report_key(existing) == report_key(&report))
    {
        *existing = report;
    } else {
        results.push(report);
    }
    sort_reports_most_recent_first(results);
}

/// Order reports so the most recently used login comes first. Sources jcode
/// has never used sort last, alphabetically for stability.
fn sort_reports_most_recent_first(results: &mut [ProviderUsage]) {
    results.sort_by(|a, b| {
        b.last_used_unix_secs
            .cmp(&a.last_used_unix_secs)
            .then_with(|| a.provider_name.cmp(&b.provider_name))
    });
}

/// Stamp a report with last-used recency from the activity ledger: sets the
/// sort key and appends human-readable activity details. OAuth totals
/// are attached after fetching (including cached/error reports), so local usage
/// never waits for the provider quota cache to expire.
fn attach_activity(report: &mut ProviderUsage, source_key: &str) {
    let oauth_details = source_key
        .strip_prefix("openai:oauth:")
        .map(|label| {
            (
                label,
                crate::provider_activity_oauth::openai_oauth_usage_summary(label),
            )
        })
        .or_else(|| {
            source_key.strip_prefix("claude:oauth:").map(|label| {
                (
                    label,
                    crate::provider_activity_oauth::anthropic_oauth_usage_summary(label),
                )
            })
        });
    if let Some((label, mut details)) = oauth_details {
        report.oauth_source_key = Some(source_key.to_owned());
        details.push(("Account label".to_string(), label.to_string()));
        let provider = if source_key.starts_with("openai:") {
            "openai"
        } else {
            "claude"
        };
        report.account = auth::account_identity::oauth_identity(provider, label);
        // An account paid in credits that reports neither limits nor a balance
        // is unreadable. Say so instead of leaving it to read as an empty meter.
        if report.error.is_none()
            && report.limits.is_empty()
            && report.credits.is_none()
            && report
                .account
                .as_ref()
                .is_some_and(|account| account.kind == jcode_usage_types::CredentialKind::Credits)
        {
            report.credits = Some(jcode_usage_types::CreditsReport::default());
        }
        // Replace rather than duplicate local values if a caller reattaches.
        report
            .extra_info
            .retain(|(key, _)| !details.iter().any(|(local_key, _)| local_key == key));
        report.extra_info.extend(details);
    }
    report.extra_info.retain(|(key, _)| key != "Last used");
    if let Some(used) = crate::provider_activity::last_used_unix_secs(source_key) {
        report.last_used_unix_secs = Some(used);
        report.extra_info.push((
            "Last used".to_string(),
            crate::provider_activity::format_relative_age(used),
        ));
    }
}

fn enqueue_provider_usage_tasks(tasks: &mut tokio::task::JoinSet<Option<ProviderUsage>>) -> usize {
    let mut total = 0usize;

    total += enqueue_anthropic_usage_tasks(tasks);
    total += enqueue_openai_usage_tasks(tasks);
    total += enqueue_api_key_usage_tasks(tasks);

    if openrouter_api_key().is_some() {
        tasks.spawn(async {
            fetch_openrouter_usage_report().await.map(|mut report| {
                attach_activity(&mut report, "openrouter");
                report
            })
        });
        total += 1;
    }

    if auth::copilot::has_copilot_credentials() {
        tasks.spawn(async {
            fetch_copilot_usage_report().await.map(|mut report| {
                attach_activity(&mut report, "copilot");
                report
            })
        });
        total += 1;
    }

    // Official Antigravity ACP does not expose a quota API. Only the existing
    // OAuth-backed transport can report quota.
    if !auth::antigravity::uses_official_cli() && auth::antigravity::has_cached_auth() {
        tasks.spawn(async {
            fetch_antigravity_usage_report().await.map(|mut report| {
                attach_activity(&mut report, "antigravity");
                report
            })
        });
        total += 1;
    } else if auth::antigravity::uses_official_cli() {
        total += antigravity::enqueue(tasks);
    }

    if auth::gemini::has_api_key() {
        tasks.spawn(async {
            fetch_gemini_usage_report().await.map(|mut report| {
                attach_activity(&mut report, "gemini");
                report
            })
        });
        total += 1;
    }

    if auth::cursor::has_cursor_native_auth() {
        tasks.spawn(async {
            fetch_cursor_usage_report().await.map(|mut report| {
                attach_activity(&mut report, "cursor");
                report
            })
        });
        total += 1;
    }

    if crate::subscription_catalog::configured_api_key().is_some() {
        tasks.spawn(async {
            fetch_jcode_usage_report().await.map(|mut report| {
                attach_activity(&mut report, "jcode");
                report
            })
        });
        total += 1;
    }

    total += enqueue_activity_sweeper_task(tasks);

    total
}

/// Source-key prefixes that already get a dedicated `/usage` report; the
/// sweeper skips these so used-but-unreported logins (Cursor, Bedrock,
/// Azure, jcode subscription, ...) still show recency + local spend without
/// double-listing covered providers.
fn activity_source_has_dedicated_report(source_key: &str) -> bool {
    // Dual-auth and OAuth surfaces always reported above.
    if source_key.starts_with("claude:") || source_key.starts_with("openai:") {
        return true;
    }
    match source_key {
        "openrouter" => openrouter_api_key().is_some(),
        "copilot" => auth::copilot::has_copilot_credentials(),
        "antigravity" => {
            !auth::antigravity::uses_official_cli() && auth::antigravity::has_cached_auth()
        }
        "gemini" => auth::gemini::has_api_key(),
        "cursor" => auth::cursor::has_cursor_native_auth(),
        "jcode" => crate::subscription_catalog::configured_api_key().is_some(),
        _ => {
            // The native Muse subscription stores its credential outside the env
            // files, so it needs its own check; without it the subscription is
            // reported twice and the generic entry wins with an empty snapshot.
            if source_key == format!("openai-compatible:{}", crate::auth::muse::PROFILE_ID) {
                return crate::auth::muse::has_cached_auth();
            }
            // A labelled API key is reported by the API-key module under its
            // own name while it exists.
            if let Some(account) = jcode_routing_policy::AccountId::parse(source_key)
                && account.label().is_some()
                && crate::auth::api_key_accounts(account.provider())
                    .iter()
                    .any(|candidate| candidate.id == account)
            {
                return true;
            }
            // Direct OpenAI-compatible profiles are reported by the API-key
            // module whenever their key is configured.
            source_key
                .strip_prefix("openai-compatible:")
                .and_then(crate::provider_catalog::openai_compatible_profile_by_id)
                .map(|profile| {
                    crate::provider_catalog::load_api_key_from_env_or_config(
                        profile.api_key_env,
                        profile.env_file,
                    )
                    .is_some()
                })
                .unwrap_or(false)
        }
    }
}

/// One catch-all task that reports every ledger entry without a dedicated
/// fetcher: last-used recency plus locally tracked spend.
fn enqueue_activity_sweeper_task(tasks: &mut tokio::task::JoinSet<Option<ProviderUsage>>) -> usize {
    let leftover: Vec<(String, crate::provider_activity::ProviderActivityEntry)> =
        crate::provider_activity::all_entries()
            .into_iter()
            .filter(|(key, _)| !activity_source_has_dedicated_report(key))
            .collect();
    if leftover.is_empty() {
        return 0;
    }

    let count = leftover.len();
    for (source_key, entry) in leftover {
        tasks.spawn(async move {
            let mut extra_info = Vec::new();
            if source_key == "jcode" {
                extra_info.push((
                    "Inference balance".to_string(),
                    "Unavailable: no Jcode account credential configured. Use /login jcode to load your remaining allowance.".to_string(),
                ));
            }
            if let Some(spend) = entry.spend {
                extra_info.push((
                    "Local spend (this machine)".to_string(),
                    format!(
                        "${:.2} today · ${:.2} this month · ${:.2} all-time",
                        spend.day_usd, spend.month_usd, spend.all_time_usd
                    ),
                ));
            }
            let mut report = ProviderUsage {
                provider_name: crate::provider_activity::display_name_for_source_key(&source_key),
                extra_info,
                ..Default::default()
            };
            attach_activity(&mut report, &source_key);
            Some(report)
        });
    }
    count
}

fn enqueue_anthropic_usage_tasks(tasks: &mut tokio::task::JoinSet<Option<ProviderUsage>>) -> usize {
    let accounts = match auth::claude::list_accounts() {
        Ok(a) if !a.is_empty() => a,
        _ => match auth::claude::load_credentials() {
            Ok(creds) if !creds.access_token.is_empty() => {
                tasks.spawn(async move {
                    let mut report = fetch_anthropic_usage_for_token(
                        "Anthropic (Claude)".to_string(),
                        creds.access_token,
                        creds.refresh_token,
                        "default".to_string(),
                        creds.expires_at,
                    )
                    .await;
                    attach_activity(&mut report, "claude:oauth:default");
                    Some(report)
                });
                return 1;
            }
            _ => return 0,
        },
    };

    let active_label = auth::claude::active_account_label();
    let account_count = accounts.len();
    let identities = auth::account_identity::oauth_identities();
    for account in accounts {
        let identity = identities
            .iter()
            .find(|identity| identity.provider == "claude" && identity.label == account.label);
        let label = if account_count > 1 {
            let active_marker = if active_label.as_deref() == Some(&account.label) {
                " ✦"
            } else {
                ""
            };
            // The user's name, or organization or email, plus the plan. The
            // internal id is the last resort, never the only thing shown.
            let who = identity.map_or(account.label.as_str(), |identity| {
                identity.display_name.as_str()
            });
            format!("Anthropic - {who}{active_marker}")
        } else {
            let email_suffix = account
                .email
                .as_deref()
                .map(mask_email)
                .map(|m| format!(" ({})", m))
                .unwrap_or_default();
            format!("Anthropic (Claude){}", email_suffix)
        };

        tasks.spawn(async move {
            let source_key = format!("claude:oauth:{}", account.label);
            let mut report = fetch_anthropic_usage_for_token(
                label,
                account.access,
                account.refresh,
                account.label,
                account.expires,
            )
            .await;
            attach_activity(&mut report, &source_key);
            Some(report)
        });
    }

    account_count
}

fn enqueue_openai_usage_tasks(tasks: &mut tokio::task::JoinSet<Option<ProviderUsage>>) -> usize {
    let accounts = auth::codex::list_accounts().unwrap_or_default();
    if !accounts.is_empty() {
        let active_label = auth::codex::active_account_label();
        let account_count = accounts.len();
        for account in accounts {
            let display_name = openai_provider_display_name(
                &account.label,
                account.email.as_deref(),
                account_count,
                active_label.as_deref() == Some(&account.label),
            );
            let account_label = account.label;
            let creds = auth::codex::CodexCredentials {
                access_token: account.access_token,
                refresh_token: account.refresh_token,
                id_token: account.id_token,
                account_id: account.account_id,
                expires_at: account.expires_at,
            };
            tasks.spawn(async move {
                let source_key = format!("openai:oauth:{}", account_label);
                let mut report =
                    fetch_openai_usage_for_account(display_name, creds, Some(&account_label)).await;
                attach_activity(&mut report, &source_key);
                Some(report)
            });
        }
        return account_count;
    }

    let creds = match auth::codex::load_credentials() {
        Ok(creds) => creds,
        Err(_) => return 0,
    };
    let is_chatgpt = !creds.refresh_token.is_empty() || creds.id_token.is_some();
    if !is_chatgpt || creds.access_token.is_empty() {
        return 0;
    }

    tasks.spawn(async move {
        let mut report = fetch_openai_usage_for_account(
            openai_provider_display_name("default", None, 1, true),
            creds,
            None,
        )
        .await;
        attach_activity(&mut report, "openai:oauth:default");
        Some(report)
    });
    1
}

async fn sync_cached_usage_from_reports(results: &[ProviderUsage], openai_generation: u64) {
    sync_active_anthropic_usage_from_reports(results).await;
    sync_openai_usage_from_reports(results, openai_generation).await;
}

async fn sync_active_anthropic_usage_from_reports(results: &[ProviderUsage]) {
    let report = active_anthropic_usage_report(results);
    let usage = get_usage().await;
    let mut cached = usage.write().await;

    match report {
        Some(report) => {
            let mut usage_data = usage_data_from_provider_report(report);
            if let Ok(creds) = auth::claude::load_credentials() {
                let cache_key = anthropic_usage_cache_key(
                    &creds.access_token,
                    auth::claude::active_account_label().as_deref(),
                );
                usage_data = cached_or_shared_anthropic_usage(&cache_key).unwrap_or(usage_data);
                store_anthropic_usage(cache_key, usage_data.clone());
            }
            *cached = usage_data;
            if report.error.is_none() && cached.last_error.is_none() {
                crate::routing_availability::clear_provider_unavailable_for_account("claude");
            }
        }
        None => {
            *cached = UsageData {
                fetched_at: Some(Instant::now()),
                last_error: Some("No Anthropic OAuth credentials found".to_string()),
                ..Default::default()
            };
        }
    }
}

async fn sync_openai_usage_from_reports(results: &[ProviderUsage], generation: u64) {
    let report = active_openai_usage_report(results);
    let usage = get_openai_usage_cell().await;
    let mut cached = usage.write().await;
    if generation != openai_usage_generation() {
        return;
    }

    match report {
        Some(report) => {
            *cached = openai_usage_data_from_provider_report(report);
            if report.error.is_none() {
                crate::routing_availability::clear_provider_unavailable_for_account("openai");
            }
        }
        None => {
            *cached = OpenAIUsageData {
                fetched_at: Some(Instant::now()),
                last_error: Some("No OpenAI/Codex OAuth credentials found".to_string()),
                ..Default::default()
            };
        }
    }
}

fn active_anthropic_usage_report(results: &[ProviderUsage]) -> Option<&ProviderUsage> {
    let mut anthropic_reports = results
        .iter()
        .filter(|report| report.provider_name.starts_with("Anthropic"));

    let first = anthropic_reports.next()?;
    if !first.provider_name.contains(" - ") {
        return Some(first);
    }

    results
        .iter()
        .find(|report| {
            report.provider_name.starts_with("Anthropic") && report.provider_name.contains(" ✦")
        })
        .or(Some(first))
}

fn active_openai_usage_report(results: &[ProviderUsage]) -> Option<&ProviderUsage> {
    let accounts = auth::codex::list_accounts().unwrap_or_default();
    if accounts.is_empty() {
        return results
            .iter()
            .find(|report| report.provider_name.starts_with("OpenAI (ChatGPT)"));
    }

    let active_label = auth::codex::active_account_label();
    let active_account = active_label.as_deref().and_then(|label| {
        accounts
            .iter()
            .find(|account| account.label == label)
            .or_else(|| accounts.first())
    });

    let expected_name = active_account.map(|account| {
        openai_provider_display_name(
            &account.label,
            account.email.as_deref(),
            accounts.len(),
            accounts.len() > 1,
        )
    });

    expected_name
        .as_deref()
        .and_then(|name| results.iter().find(|report| report.provider_name == name))
        .or_else(|| {
            results
                .iter()
                .find(|report| report.provider_name.starts_with("OpenAI"))
        })
}

#[cfg(test)]
mod tests;
