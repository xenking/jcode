//! Cross-process Anthropic OAuth usage cache.
//!
//! `jcode usage --json` runs as a fresh process on every poll (Jcode Desktop
//! polls once a minute), so the in-memory cache alone never absorbs repeat
//! requests and Anthropic's usage endpoint answers 429. Persisting the last
//! response and any error backoff lets every process share one fetch cadence,
//! and keeps the last good limits visible while the endpoint is throttled.

use super::{
    ANTHROPIC_CACHE_DURATION, ERROR_BACKOFF, ModelScopedUsageWindow, RATE_LIMIT_BACKOFF, UsageData,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Last good limits stay useful while the endpoint is throttled. Rolled-over
/// windows are zeroed by `display_snapshot`, so older data is never shown as
/// current usage past its reset time.
const LAST_GOOD_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct Snapshot {
    fetched_unix_ms: i64,
    five_hour: f32,
    five_hour_resets_at: Option<String>,
    #[serde(default)]
    five_observed_ms: Option<i64>,
    seven_day: f32,
    seven_day_resets_at: Option<String>,
    #[serde(default)]
    seven_observed_ms: Option<i64>,
    seven_day_opus: Option<f32>,
    #[serde(default)]
    model_scoped: Vec<(String, f32, Option<String>)>,
    /// Windows in `model_scoped` that this snapshot's response did not report
    /// and that were kept from an earlier one: model name and the unix time
    /// the provider last stated the figure. Every other window was stated by
    /// the response itself, at `fetched_unix_ms`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    model_scoped_carried: Vec<(String, i64)>,
    extra_usage_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credits: Option<jcode_usage_types::CreditsReport>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct Entry {
    /// Reset metadata from the same coordinated usage response. Contains no credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reset_status: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reset_observed_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    imported_reset: Option<ImportedReset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    import_probe: Option<ImportProbe>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    import_suppress_until_ms: Option<i64>,
    last_good: Option<Snapshot>,
    /// Latest failure and when it happened, for cross-process backoff.
    error: Option<String>,
    error_unix_ms: Option<i64>,
    /// Learned per-account polling interval survives successful retries.
    #[serde(default)]
    adaptive_interval_secs: u64,
    #[serde(default)]
    retry_not_before_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct ImportedReset {
    status: serde_json::Value,
    token_hash: String,
    report_fetched_ms: i64,
    verified_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct ImportProbe {
    token_hash: String,
    attempted_ms: i64,
}

/// Rate-limit identity probes across CLI and desktop processes.
pub(super) fn begin_import_probe(key: &str, token: &str) -> bool {
    let token_hash = token_hash(token);
    let mut allowed = false;
    update(key, |entry| {
        if entry
            .import_suppress_until_ms
            .is_some_and(|until| until > now_ms())
        {
            return;
        }
        if entry.import_probe.as_ref().is_some_and(|p| {
            p.token_hash == token_hash
                && p.attempted_ms <= now_ms()
                && age(p.attempted_ms) < Duration::from_secs(5 * 60)
        }) {
            return;
        }
        entry.import_probe = Some(ImportProbe {
            token_hash,
            attempted_ms: now_ms(),
        });
        allowed = true;
    });
    allowed
}

fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

pub(super) fn store_imported_reset_status(
    key: &str,
    token: &str,
    status: serde_json::Value,
    report_fetched_ms: i64,
) {
    update(key, |entry| {
        if entry
            .import_suppress_until_ms
            .is_some_and(|until| until > now_ms())
        {
            return;
        }
        entry.imported_reset = Some(ImportedReset {
            status,
            token_hash: token_hash(token),
            report_fetched_ms,
            verified_ms: now_ms(),
        })
    });
}

pub(super) fn imported_reset_status(key: &str, token: &str) -> Option<serde_json::Value> {
    let entry = load().remove(key)?;
    let imported = entry.imported_reset?;
    let now = now_ms();
    if imported.token_hash != token_hash(token)
        || imported.verified_ms > now
        || imported.report_fetched_ms > now
        || age(imported.verified_ms) >= Duration::from_secs(5 * 60)
        || age(imported.report_fetched_ms) >= LAST_GOOD_MAX_AGE
    {
        return None;
    }
    Some(imported.status)
}

fn path() -> Option<PathBuf> {
    Some(cache_path(&crate::storage::jcode_dir().ok()?))
}

fn cache_path(home: &Path) -> PathBuf {
    home.join("anthropic_usage_cache.json")
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn age(unix_ms: i64) -> Duration {
    Duration::from_millis(now_ms().saturating_sub(unix_ms).max(0) as u64)
}

fn instant_for(unix_ms: i64) -> Instant {
    let now = Instant::now();
    now.checked_sub(age(unix_ms)).unwrap_or(now)
}

fn load() -> HashMap<String, Entry> {
    path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn open_lock(path: &Path) -> std::io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// The lock inode is separate from the JSON file, which atomic writes replace.
/// Never delete lock files: a second inode would permit concurrent owners.
fn map_lock(path: &Path) -> std::io::Result<File> {
    let lock = open_lock(&path.with_extension("lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// Hold across the cache recheck and HTTP request. Closing the file releases the
/// lock on cancellation or process exit. Contention never blocks a Tokio worker.
pub(super) async fn lock_probe(key: &str) -> anyhow::Result<File> {
    let root = crate::storage::jcode_dir()?;
    let name = hex::encode(Sha256::digest(key.as_bytes()));
    let lock = open_lock(
        &root
            .join("anthropic_usage_locks")
            .join(format!("{name}.lock")),
    )?;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

fn update(key: &str, change: impl FnOnce(&mut Entry)) -> Entry {
    let Some(path) = path() else {
        let mut entry = Entry::default();
        change(&mut entry);
        return entry;
    };
    let Ok(_lock) = map_lock(&path) else {
        let mut entry = Entry::default();
        change(&mut entry);
        return entry;
    };
    let mut map = load();
    let size_before = map.len();
    let had_entry = map.contains_key(key);
    let entry = map.entry(key.to_string()).or_default();
    let previous = entry.clone();
    change(entry);
    let result = entry.clone();
    if result == previous {
        return result;
    }
    // Drop logins whose only data is long expired.
    map.retain(|_, entry| {
        entry.adaptive_interval_secs > 0
            || entry
                .import_suppress_until_ms
                .is_some_and(|at| at > now_ms())
            || entry.retry_not_before_ms.is_some_and(|at| at > now_ms())
            || entry
                .last_good
                .as_ref()
                .is_some_and(|good| age(good.fetched_unix_ms) < LAST_GOOD_MAX_AGE)
            || entry
                .error_unix_ms
                .is_some_and(|at| age(at) < RATE_LIMIT_BACKOFF)
    });
    // An update to a previously absent account can be immediately pruned.
    // Do not publish an unchanged map just because its temporary entry changed.
    if had_entry || map.len() != size_before || map.contains_key(key) {
        let _ = crate::storage::write_json_secret_cache(&path, &map);
    }
    result
}

fn is_rate_limit(error: &str) -> bool {
    error.contains("429") || error.contains("rate limit") || error.contains("Rate limited")
}

/// Keeps the model-scoped weekly windows an earlier response stated and this
/// one left out. The usage endpoint and the response headers each report a
/// different subset, so an omission is not a statement that the window is
/// gone. A kept window speaks only until its own reset, and never past
/// [`LAST_GOOD_MAX_AGE`] after the provider last stated it. After either, the
/// figure is unconfirmed and drops out.
fn carry_omitted_model_windows(snapshot: &mut Snapshot, previous: Option<&Snapshot>, now: i64) {
    let Some(previous) = previous else {
        return;
    };
    for (name, utilization, resets_at) in &previous.model_scoped {
        if snapshot
            .model_scoped
            .iter()
            .any(|(stated, ..)| stated.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let observed = previous
            .model_scoped_carried
            .iter()
            .find(|(carried, _)| carried == name)
            .map_or(previous.fetched_unix_ms, |(_, observed)| *observed);
        let still_ahead = resets_at
            .as_deref()
            .and_then(jcode_routing_meters::parse_rfc3339_unix)
            .is_some_and(|reset| reset.saturating_mul(1000) > now);
        let recent =
            Duration::from_millis(now.saturating_sub(observed).max(0) as u64) < LAST_GOOD_MAX_AGE;
        if still_ahead && recent {
            snapshot
                .model_scoped
                .push((name.clone(), *utilization, resets_at.clone()));
            snapshot.model_scoped_carried.push((name.clone(), observed));
        }
    }
}

fn to_usage(snapshot: &Snapshot, last_error: Option<String>) -> UsageData {
    UsageData {
        five_hour: snapshot.five_hour,
        five_hour_resets_at: snapshot.five_hour_resets_at.clone(),
        seven_day: snapshot.seven_day,
        seven_day_resets_at: snapshot.seven_day_resets_at.clone(),
        seven_day_opus: snapshot.seven_day_opus,
        model_scoped: snapshot
            .model_scoped
            .iter()
            .map(
                |(model_name, utilization, resets_at)| ModelScopedUsageWindow {
                    model_name: model_name.clone(),
                    utilization: *utilization,
                    resets_at: resets_at.clone(),
                },
            )
            .collect(),
        carried_model_windows: snapshot.model_scoped_carried.clone(),
        extra_usage_enabled: snapshot.extra_usage_enabled,
        credits: snapshot.credits.clone(),
        fetched_at: Some(instant_for(snapshot.fetched_unix_ms)),
        last_success_at: Some(instant_for(snapshot.fetched_unix_ms)),
        refresh_after: None,
        last_error,
    }
}

/// Data another process fetched recently enough to reuse without a request.
/// A recent failure returns the last good limits when there are any, else
/// the error itself, so throttled logins keep backing off across processes.
fn interval(entry: &Entry) -> Duration {
    Duration::from_secs(
        entry
            .adaptive_interval_secs
            .clamp(ANTHROPIC_CACHE_DURATION.as_secs(), 3600),
    )
}

fn deadline(entry: &Entry) -> Option<i64> {
    // A usage-API snapshot is fresh for one interval. A snapshot built only
    // from model response headers is fresh for one interval from the first
    // observation, then rides the frozen `retry_not_before_ms`, so a steady
    // stream of headers can never postpone the next real probe forever.
    let success = entry.last_good.as_ref().and_then(|good| {
        let header_only = good.five_observed_ms.is_some() || good.seven_observed_ms.is_some();
        let own = good
            .fetched_unix_ms
            .saturating_add(interval(entry).as_millis() as i64);
        match (header_only, entry.retry_not_before_ms) {
            (true, Some(_)) => None,
            _ => Some(own),
        }
    });
    let failure = entry
        .error
        .as_ref()
        .zip(entry.error_unix_ms)
        .map(|(error, at)| {
            let delay = if is_rate_limit(error) {
                interval(entry).max(RATE_LIMIT_BACKOFF)
            } else {
                ERROR_BACKOFF
            };
            at.saturating_add(delay.as_millis() as i64)
        });
    success
        .into_iter()
        .chain(failure)
        .chain(entry.retry_not_before_ms)
        .max()
}

fn entry_usage(entry: &Entry) -> UsageData {
    let mut usage =
        entry
            .last_good
            .as_ref()
            .filter(|good| age(good.fetched_unix_ms) < LAST_GOOD_MAX_AGE)
            .map(|good| to_usage(good, entry.error.clone()))
            .unwrap_or_else(|| UsageData {
                last_error: Some(entry.error.clone().unwrap_or_else(|| {
                    "Usage limits unavailable until next scheduled probe".into()
                })),
                ..Default::default()
            });
    if let Some(at) = entry.error_unix_ms {
        usage.fetched_at = Some(instant_for(at));
    }
    if let Some(at) = deadline(entry) {
        usage.refresh_after = Instant::now().checked_add(Duration::from_millis(
            at.saturating_sub(now_ms()).max(0) as u64,
        ));
    }
    usage
}

pub(super) fn reset_status(key: &str) -> Option<serde_json::Value> {
    let entry = load().remove(key)?;
    let observed = entry.reset_observed_ms.or_else(|| {
        entry.last_good.as_ref().and_then(|good| {
            (good.five_observed_ms.is_none() && good.seven_observed_ms.is_none())
                .then_some(good.fetched_unix_ms)
        })
    })?;
    if entry.error.is_some() || age(observed) >= interval(&entry) {
        return None;
    }
    entry.last_good.as_ref()?;
    entry.reset_status
}

pub(super) fn fresh(key: &str) -> Option<UsageData> {
    let entry = load().remove(key)?;
    (deadline(&entry)? > now_ms()).then(|| entry_usage(&entry))
}

/// Cold-start routing can reuse a dated last-good quota even after the polling
/// deadline expired. Never import token scopes or error-only zero placeholders.
/// The caller runs outside rendering and only fills missing in-memory entries.
pub(super) fn saved_account_last_good() -> HashMap<String, UsageData> {
    load()
        .into_iter()
        .filter_map(|(key, entry)| {
            let label = key.strip_prefix("label:")?;
            if label.trim().is_empty() || label == "default" {
                return None;
            }
            let good = entry.last_good.as_ref()?;
            (age(good.fetched_unix_ms) < LAST_GOOD_MAX_AGE).then(|| (key, entry_usage(&entry)))
        })
        .collect()
}

/// Last good limits for a failed request, if any are recent enough to show.
#[cfg(test)]
pub(super) fn last_good(key: &str) -> Option<UsageData> {
    let good = load().remove(key)?.last_good?;
    (age(good.fetched_unix_ms) < LAST_GOOD_MAX_AGE).then(|| to_usage(&good, None))
}

#[cfg(test)]
pub(super) fn store_success(key: &str, data: &UsageData) -> UsageData {
    store_success_with_reset_status(key, data, None)
}

/// Model responses carry quota telemetry independently of the usage endpoint.
/// Refresh the two observed windows without treating old model-scoped quotas
/// as newly observed or forgetting learned backoff.
pub(super) fn store_response_limits(
    key: &str,
    five: Option<(f32, String)>,
    seven: Option<(f32, String)>,
) -> UsageData {
    let entry = update(key, |entry| {
        // Freeze any outstanding probe deadline before replacing last_good.
        entry.retry_not_before_ms = deadline(entry);
        if entry.reset_status.is_some() && entry.reset_observed_ms.is_none() {
            entry.reset_observed_ms = entry.last_good.as_ref().and_then(|good| {
                (good.five_observed_ms.is_none() && good.seven_observed_ms.is_none())
                    .then_some(good.fetched_unix_ms)
            });
        }
        let extra_usage_enabled = entry
            .last_good
            .as_ref()
            .is_some_and(|good| good.extra_usage_enabled);
        // Retain a separately observed window only briefly. The negative
        // sentinel represents an unknown ratio and is never displayed.
        let previous = entry.last_good.as_ref();
        let observed_at = now_ms();
        let five_time = five.as_ref().map(|_| observed_at).or_else(|| {
            let previous = previous?;
            let observed = previous
                .five_observed_ms
                .unwrap_or(previous.fetched_unix_ms);
            (previous.five_hour_resets_at.is_some() && age(observed) < ANTHROPIC_CACHE_DURATION)
                .then_some(observed)
        });
        let seven_time = seven.as_ref().map(|_| observed_at).or_else(|| {
            let previous = previous?;
            let observed = previous
                .seven_observed_ms
                .unwrap_or(previous.fetched_unix_ms);
            (previous.seven_day_resets_at.is_some() && age(observed) < ANTHROPIC_CACHE_DURATION)
                .then_some(observed)
        });
        let five = five.or_else(|| {
            previous.filter(|_| five_time.is_some()).and_then(|good| {
                good.five_hour_resets_at
                    .clone()
                    .map(|reset| (good.five_hour, reset))
            })
        });
        let seven = seven.or_else(|| {
            previous.filter(|_| seven_time.is_some()).and_then(|good| {
                good.seven_day_resets_at
                    .clone()
                    .map(|reset| (good.seven_day, reset))
            })
        });
        // Headers state no model-scoped window. The ones already known stay.
        let mut carried = Snapshot::default();
        carry_omitted_model_windows(&mut carried, previous, observed_at);
        let snapshot = Snapshot {
            model_scoped: carried.model_scoped,
            model_scoped_carried: carried.model_scoped_carried,
            fetched_unix_ms: observed_at,
            five_hour: five.as_ref().map_or(-1.0, |value| value.0),
            five_hour_resets_at: five.map(|value| value.1),
            five_observed_ms: five_time,
            seven_day: seven.as_ref().map_or(-1.0, |value| value.0),
            seven_day_resets_at: seven.map(|value| value.1),
            seven_observed_ms: seven_time,
            extra_usage_enabled,
            // Response headers carry no credit figures. Keep what the last
            // full response said.
            credits: previous.and_then(|good| good.credits.clone()),
            ..Default::default()
        };
        // Genuine changes remain immediately visible to other processes; an
        // equivalent response only needs to refresh the expiry clock occasionally.
        let timestamp_only = previous.is_some_and(|previous| {
            (0..10_000).contains(&observed_at.saturating_sub(previous.fetched_unix_ms))
                && snapshot.five_hour == previous.five_hour
                && snapshot.five_hour_resets_at == previous.five_hour_resets_at
                && snapshot.seven_day == previous.seven_day
                && snapshot.seven_day_resets_at == previous.seven_day_resets_at
                && snapshot.five_observed_ms.is_some() == previous.five_observed_ms.is_some()
                && snapshot.seven_observed_ms.is_some() == previous.seven_observed_ms.is_some()
                && previous.seven_day_opus.is_none()
                && previous.model_scoped.is_empty()
        });
        if !timestamp_only {
            entry.last_good = Some(snapshot);
            // The first header establishes the deadline in the same write.
            // The next identical header then doesn't need a second write.
            if entry.retry_not_before_ms.is_none() {
                entry.retry_not_before_ms = deadline(entry);
            }
        }
        entry.error = None;
        entry.error_unix_ms = None;
        // Headers neither observe nor refresh reset eligibility.
    });
    entry_usage(&entry)
}

pub(super) fn clear_auth_failure(key: &str) {
    // Avoid creating a cache entry or writing on every normal token refresh.
    if !load()
        .get(key)
        .and_then(|entry| entry.error.as_deref())
        .is_some_and(super::anthropic_response::is_auth_failure)
    {
        return;
    }
    update(key, |entry| {
        if entry
            .error
            .as_deref()
            .is_some_and(super::anthropic_response::is_auth_failure)
        {
            // Preserve a longer provider deadline inherited from an earlier
            // 429, but discard the ordinary authentication retry floor.
            let auth_deadline = entry
                .error_unix_ms
                .unwrap_or_else(now_ms)
                .saturating_add(ERROR_BACKOFF.as_millis() as i64);
            entry.retry_not_before_ms = entry.retry_not_before_ms.filter(|at| *at > auth_deadline);
            entry.error = None;
            entry.error_unix_ms = None;
            // A new login must not inherit the rejected login's quotas.
            entry.last_good = None;
            entry.reset_status = None;
            entry.reset_observed_ms = None;
        }
    });
}

pub(super) fn store_success_with_reset_status(
    key: &str,
    data: &UsageData,
    reset_status: Option<serde_json::Value>,
) -> UsageData {
    let mut snapshot = Snapshot {
        fetched_unix_ms: now_ms(),
        five_hour: data.five_hour,
        five_hour_resets_at: data.five_hour_resets_at.clone(),
        five_observed_ms: None,
        seven_day: data.seven_day,
        seven_day_resets_at: data.seven_day_resets_at.clone(),
        seven_observed_ms: None,
        seven_day_opus: data.seven_day_opus,
        model_scoped: data
            .model_scoped
            .iter()
            .map(|w| (w.model_name.clone(), w.utilization, w.resets_at.clone()))
            .collect(),
        model_scoped_carried: Vec::new(),
        extra_usage_enabled: data.extra_usage_enabled,
        credits: data.credits.clone(),
    };
    let entry = update(key, |entry| {
        // Migrate an old rate-limit record before clearing its error.
        if entry.adaptive_interval_secs == 0 && entry.error.as_deref().is_some_and(is_rate_limit) {
            entry.adaptive_interval_secs = RATE_LIMIT_BACKOFF.as_secs() * 2;
        }
        carry_omitted_model_windows(&mut snapshot, entry.last_good.as_ref(), now_ms());
        entry.last_good = Some(snapshot);
        // A surface-gated placeholder carries no grant or session facts. It
        // must not erase a still-fresh evaluation or extend that evaluation's
        // lifetime. Never resurrect an expired result.
        let surface_only = reset_status.as_ref().is_some_and(|status| {
            ["cedar_ember", "juniper_tide"].iter().all(|name| {
                let block = &status[*name];
                block.is_null() || super::anthropic_banked::not_evaluated(block)
            })
        });
        let prior_fresh = entry.reset_status.is_some()
            && entry
                .reset_observed_ms
                .is_some_and(|at| age(at) < interval(entry));
        if !surface_only || !prior_fresh {
            entry.reset_observed_ms = reset_status.as_ref().map(|_| now_ms());
            entry.reset_status = reset_status;
        }
        entry.error = None;
        entry.error_unix_ms = None;
        // Do not clear learned slowdown or a provider's outstanding deadline.
    });
    entry_usage(&entry)
}

/// Parse bounded delta-seconds or HTTP-date hints. Invalid values never shorten policy.
fn retry_after_ms(value: &str, now: i64) -> Option<i64> {
    let value = value.trim();
    if value.is_empty() || value.len() > 128 {
        return None;
    }
    if value.bytes().all(|b| b.is_ascii_digit()) {
        let seconds = value.parse::<i64>().ok()?;
        return now.checked_add(seconds.checked_mul(1000)?);
    }
    let date = chrono::DateTime::parse_from_rfc2822(value)
        .ok()?
        .timestamp_millis();
    (date >= now).then_some(date)
}

#[cfg(test)]
pub(super) fn store_error(key: &str, error: &str) {
    store_error_with_hint(key, error, None);
}

pub(super) fn store_error_with_hint(key: &str, error: &str, hint: Option<&str>) -> UsageData {
    let now = now_ms();
    let entry = update(key, |entry| {
        if is_rate_limit(error) {
            entry.adaptive_interval_secs = interval(entry).as_secs().saturating_mul(2).min(3600);
        }
        let delay = if is_rate_limit(error) {
            interval(entry)
        } else {
            ERROR_BACKOFF
        };
        let policy = now.saturating_add(delay.as_millis() as i64);
        let hinted = hint
            .and_then(|hint| retry_after_ms(hint, now))
            .map(|at| at.max(now.saturating_add(RATE_LIMIT_BACKOFF.as_millis() as i64)));
        entry.retry_not_before_ms = Some(
            entry
                .retry_not_before_ms
                .unwrap_or(0)
                .max(policy)
                .max(hinted.unwrap_or(0)),
        );
        entry.error = Some(error.to_string());
        entry.error_unix_ms = Some(now);
    });
    entry_usage(&entry)
}

/// Last good limits only, for shipping to another machine. Backoff and error
/// state stay local because they describe this machine's request history.
pub fn export_last_good() -> Vec<u8> {
    let map: HashMap<String, Entry> = load()
        .into_iter()
        .filter_map(|(key, entry)| {
            let good = entry
                .last_good
                .filter(|good| age(good.fetched_unix_ms) < LAST_GOOD_MAX_AGE)?;
            Some((
                key,
                Entry {
                    last_good: Some(good),
                    ..Default::default()
                },
            ))
        })
        .collect();
    serde_json::to_vec(&map).unwrap_or_default()
}

/// Adopt imported limits only where they are newer than what this machine has.
pub fn import_last_good(bytes: &[u8]) {
    let Ok(incoming) = serde_json::from_slice::<HashMap<String, Entry>>(bytes) else {
        return;
    };
    let Some(path) = path() else { return };
    let Ok(_lock) = map_lock(&path) else { return };
    let mut map = load();
    for (key, entry) in incoming {
        let Some(good) = entry.last_good else {
            continue;
        };
        let local = map.entry(key).or_default();
        if local
            .last_good
            .as_ref()
            .is_none_or(|have| have.fetched_unix_ms < good.fetched_unix_ms)
        {
            local.last_good = Some(good);
        }
    }
    let _ = crate::storage::write_json_secret(&path, &map);
}

/// Forget persisted data for a login after a limit reset.
pub(super) fn invalidate(matches: impl Fn(&str) -> bool) {
    let Some(path) = path() else { return };
    let Ok(_lock) = map_lock(&path) else { return };
    let mut map = load();
    for (key, entry) in &mut map {
        if matches(key) {
            // A quota reset invalidates ratios, not provider polling policy.
            entry.retry_not_before_ms = deadline(entry);
            entry.last_good = None;
            entry.reset_status = None;
            entry.reset_observed_ms = None;
            entry.imported_reset = None;
            // The importing tool may preserve a pre-redemption grant list while refreshing its
            // usage timestamp. Do not resurrect it after a local redemption.
            entry.import_suppress_until_ms =
                Some(now_ms().saturating_add(LAST_GOOD_MAX_AGE.as_millis() as i64));
            if entry.adaptive_interval_secs == 0
                && entry.error.as_deref().is_some_and(is_rate_limit)
            {
                entry.adaptive_interval_secs = RATE_LIMIT_BACKOFF.as_secs();
            }
        }
    }
    let _ = crate::storage::write_json_secret(&path, &map);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imported_resets_are_account_bound_throttled_and_invalidated_after_spend() {
        with_home(|| {
            let key = "label:import-fixture";
            store_success(key, &sample());
            assert!(begin_import_probe(key, "token-a"));
            assert!(!begin_import_probe(key, "token-a"));
            let status = serde_json::json!({"cedar_ember": {"eligible": true, "grants": []}});
            store_imported_reset_status(key, "token-a", status.clone(), now_ms());
            assert_eq!(imported_reset_status(key, "token-a"), Some(status.clone()));
            assert_eq!(imported_reset_status(key, "token-b"), None);
            invalidate(|candidate| candidate == key);
            assert_eq!(imported_reset_status(key, "token-a"), None);
            assert!(!begin_import_probe(key, "token-a"));
            // A profile request already in flight must not restore old grants.
            store_imported_reset_status(key, "token-a", status, now_ms());
            assert_eq!(imported_reset_status(key, "token-a"), None);
        });
    }

    #[test]
    fn claude_grants_share_one_snapshot_across_reports_and_account_rows() {
        with_home(|| {
            let label = "fixture-grants";
            let key = format!("label:{label}");
            let mut status: serde_json::Value =
                serde_json::from_str(include_str!("fixtures/claude_usage_cedar_ember.json"))
                    .unwrap();
            status["cedar_ember"]["grants"][0]["ends_at"] = "2099-01-01T00:00:00Z".into();
            status["cedar_ember"]["grants"][1]["ends_at"] = "2099-02-01T00:00:00Z".into();
            store_success_with_reset_status(&key, &sample(), Some(status));
            store_response_limits(&key, Some((0.2, "2099-01-01T00:00:00Z".into())), None);
            let report =
                super::super::anthropic_banked::cached_banked_resets("fixture-token", Some(label))
                    .unwrap();
            let row = super::super::cached_account_banked_resets(
                super::super::MultiAccountProviderKind::Anthropic,
                label,
            )
            .unwrap();
            assert_eq!((report.usable_count, report.available_count), (1, 2));
            assert_eq!((row.usable, row.available), (Some(1), 2));
            assert_eq!(report.expires_at, row.expires_at);
            assert!(
                super::super::cached_account_banked_resets(
                    super::super::MultiAccountProviderKind::Anthropic,
                    "other-account"
                )
                .is_none()
            );
        });
    }

    #[test]
    fn surface_placeholder_does_not_erase_or_extend_fresh_grants() {
        with_home(|| {
            let key = "label:surface-fixture";
            let status = serde_json::json!({"cedar_ember": {"eligible": true, "grants": []}});
            let surface = serde_json::json!({"cedar_ember": {"eligible": false, "ineligible_reason": "surface", "grants": []}, "juniper_tide": {"eligible": false, "ineligible_reason": "surface"}});
            store_success_with_reset_status(key, &sample(), Some(status.clone()));
            let observed = load()[key].reset_observed_ms;
            store_success_with_reset_status(key, &sample(), Some(surface.clone()));
            assert_eq!(reset_status(key), Some(status));
            assert_eq!(load()[key].reset_observed_ms, observed);
            update(key, |entry| {
                entry.reset_observed_ms = Some(now_ms() - 3_600_000)
            });
            store_success_with_reset_status(key, &sample(), Some(surface.clone()));
            assert_eq!(reset_status(key), Some(surface));
        });
    }

    #[test]
    fn response_headers_preserve_recent_reset_status_without_extending_its_age() {
        with_home(|| {
            let key = "label:reset-header";
            let status = serde_json::json!({"cedar_ember": {"eligible": true, "grants": []}});
            store_success_with_reset_status(key, &sample(), Some(status.clone()));
            update(key, |entry| entry.reset_observed_ms = None); // Legacy cache.
            store_response_limits(key, Some((0.2, "2099-01-01T00:00:00Z".into())), None);
            assert_eq!(reset_status(key), Some(status));
            update(key, |entry| {
                entry.reset_observed_ms = Some(now_ms() - 3_600_000);
                entry.retry_not_before_ms = Some(now_ms() - 1);
            });
            store_response_limits(key, Some((0.3, "2099-01-01T00:00:00Z".into())), None);
            assert_eq!(reset_status(key), None);
            assert!(
                fresh(key).is_none(),
                "headers must not postpone a probe forever"
            );
        });
    }

    const WORKER_ENV: &str = "JCODE_USAGE_CACHE_TEST_WORKER";

    // Run this test in isolated copies of the real test executable. It never
    // reads a user's credentials or contacts a provider.
    #[test]
    fn subprocess_worker() {
        let Ok(mode) = jcode_env::var(WORKER_ENV) else {
            return;
        };
        let root = crate::storage::jcode_dir().unwrap();
        let started = Instant::now();
        while !root.join("start-workers").exists() {
            assert!(started.elapsed() < Duration::from_secs(15));
            std::thread::sleep(Duration::from_millis(5));
        }
        if mode == "writes" {
            let index = jcode_env::var("JCODE_USAGE_CACHE_TEST_INDEX").unwrap();
            for entry in 0..20 {
                store_success(&format!("label:worker-{index}-{entry}"), &sample());
            }
        } else {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let key = "label:subprocess-flight".to_string();
                assert_eq!(last_good(&key).unwrap().five_hour, 0.4);
                let data = super::super::flight::fetch(key.clone(), || async {
                    use std::io::Write;
                    let mut counter = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(root.join("probes"))
                        .unwrap();
                    counter.write_all(b"probe\n").unwrap();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    super::super::cache_anthropic_usage_failure(
                        key,
                        "Usage API error (429 Too Many Requests)".into(),
                    )
                })
                .await
                .unwrap();
                assert_eq!(data.five_hour, 0.4, "fixture cache: {data:?}");
                assert!(data.last_error.unwrap().contains("429"));
            });
        }
    }

    fn run_workers(root: &Path, mode: &str, count: usize) {
        let mut workers = Vec::new();
        for index in 0..count {
            workers.push(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "usage::disk_cache::tests::subprocess_worker",
                        "--nocapture",
                    ])
                    .env_clear()
                    .env(WORKER_ENV, mode)
                    .env("JCODE_USAGE_CACHE_TEST_INDEX", index.to_string())
                    .env("JCODE_HOME", root)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
        }
        std::fs::write(root.join("start-workers"), b"ready").unwrap();
        for worker in workers {
            let output = worker.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "fixture worker failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn subprocess_updates_preserve_every_account() {
        let home = tempfile::tempdir().unwrap();
        run_workers(home.path(), "writes", 6);
        let map: HashMap<String, Entry> =
            crate::storage::read_json(&cache_path(home.path())).unwrap();
        assert_eq!(map.len(), 120);
        for index in 0..6 {
            for entry in 0..20 {
                assert!(map.contains_key(&format!("label:worker-{index}-{entry}")));
            }
        }
    }

    #[test]
    fn subprocess_probes_coalesce_and_share_rate_limit_backoff() {
        let home = tempfile::tempdir().unwrap();
        let path = cache_path(home.path());
        let key = "label:subprocess-flight";
        let map = HashMap::from([(
            key,
            Entry {
                last_good: Some(Snapshot {
                    fetched_unix_ms: now_ms() - 1_000_000,
                    five_hour: 0.4,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )]);
        crate::storage::write_json_secret(&path, &map).unwrap();
        run_workers(home.path(), "probe", 6);
        assert_eq!(
            std::fs::read_to_string(home.path().join("probes")).unwrap(),
            "probe\n"
        );
        let map: HashMap<String, Entry> = crate::storage::read_json(&path).unwrap();
        let entry = &map[key];
        assert!(deadline(entry).is_some_and(|next| next > now_ms()));
        let data = entry_usage(entry);
        assert_eq!(data.five_hour, 0.4);
        assert!(data.last_error.unwrap().contains("429"));
    }

    #[test]
    fn equal_timestamp_failure_takes_precedence_over_success() {
        with_home(|| {
            let at = now_ms();
            let map = HashMap::from([(
                "label:equal".to_string(),
                Entry {
                    last_good: Some(Snapshot {
                        fetched_unix_ms: at,
                        ..Default::default()
                    }),
                    error: Some("Usage API error (429 Too Many Requests)".into()),
                    error_unix_ms: Some(at),
                    ..Default::default()
                },
            )]);
            crate::storage::write_json_secret(&path().unwrap(), &map).unwrap();
            assert!(
                fresh("label:equal")
                    .unwrap()
                    .last_error
                    .unwrap()
                    .contains("429")
            );
        });
    }

    fn with_home<T>(f: impl FnOnce() -> T) -> T {
        let _guard = crate::storage::lock_test_env();
        let dir = tempfile::tempdir().unwrap();
        let _home = jcode_env::EnvVarGuard::set("JCODE_HOME", dir.path());
        f()
    }

    #[test]
    fn write_amp_unchanged_quota_updates_do_not_replace_the_cache() {
        with_home(|| {
            let key = "label:write-amp";
            store_success(key, &sample());
            let path = path().unwrap();
            let before = std::fs::metadata(&path).unwrap().modified().unwrap();
            for _ in 0..20 {
                update(key, |_| {});
            }
            assert_eq!(
                std::fs::metadata(&path).unwrap().modified().unwrap(),
                before
            );
            assert!(!path.with_extension("bak").exists());
            assert_eq!(fresh(key).unwrap().five_hour, 0.4);
        });
    }

    #[test]
    fn write_amp_equivalent_response_burst_keeps_one_write_but_updates_changed_quota() {
        with_home(|| {
            let key = "label:write-amp-headers";
            let reset = "2999-01-01T00:00:00Z";
            store_response_limits(key, Some((0.4, reset.into())), None);
            let path = path().unwrap();
            let first = std::fs::metadata(&path).unwrap().modified().unwrap();
            let first_deadline = load()[key].retry_not_before_ms;
            for _ in 0..20 {
                store_response_limits(key, Some((0.4, reset.into())), None);
            }
            assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), first);
            assert_eq!(load()[key].retry_not_before_ms, first_deadline);
            store_response_limits(key, Some((0.5, reset.into())), None);
            assert_eq!(fresh(key).unwrap().five_hour, 0.5);
            assert!(!path.with_extension("bak").exists());
        });
    }

    fn sample() -> UsageData {
        UsageData {
            five_hour: 0.4,
            seven_day: 0.2,
            five_hour_resets_at: Some("2999-01-01T00:00:00Z".into()),
            ..Default::default()
        }
    }

    fn with_fable(mut usage: UsageData, utilization: f32, resets_at: &str) -> UsageData {
        usage.model_scoped = vec![ModelScopedUsageWindow {
            model_name: "Fable".into(),
            utilization,
            resets_at: Some(resets_at.into()),
        }];
        usage
    }

    /// The sequence the installed `jcode usage` produced: 94% general and a
    /// full Fable week, then a response with only the general window at 93%.
    #[test]
    fn a_response_that_omits_fable_keeps_the_unexpired_window_with_its_origin() {
        with_home(|| {
            let key = "label:omits-fable";
            let stated = store_success(key, &with_fable(sample(), 1.0, "2999-01-01T00:00:00Z"));
            assert!(stated.carried_model_windows.is_empty());
            let stated_at = load()[key].last_good.as_ref().unwrap().fetched_unix_ms;

            let mut general_only = sample();
            general_only.seven_day = 0.93;
            let kept = store_success(key, &general_only);
            assert_eq!(kept.seven_day, 0.93);
            assert_eq!(kept.model_scoped.len(), 1);
            assert_eq!(kept.model_scoped[0].model_name, "Fable");
            assert_eq!(kept.model_scoped[0].utilization, 1.0);
            assert_eq!(
                kept.carried_model_windows,
                [("Fable".to_string(), stated_at)]
            );

            // A third omission keeps the first sighting as its origin.
            let again = store_success(key, &general_only);
            assert_eq!(
                again.carried_model_windows,
                [("Fable".to_string(), stated_at)]
            );

            // The provider stating Fable again replaces the kept figure.
            let restated = store_success(key, &with_fable(sample(), 0.4, "2999-01-01T00:00:00Z"));
            assert_eq!(restated.model_scoped[0].utilization, 0.4);
            assert!(restated.carried_model_windows.is_empty());
        });
    }

    #[test]
    fn an_omitted_fable_window_is_unconfirmed_after_its_reset() {
        with_home(|| {
            let key = "label:fable-rolled";
            store_success(key, &with_fable(sample(), 1.0, "2999-01-01T00:00:00Z"));
            update(key, |entry| {
                let good = entry.last_good.as_mut().unwrap();
                good.model_scoped[0].2 = Some("2020-01-01T00:00:00Z".into());
            });
            let after = store_success(key, &sample());
            assert!(after.model_scoped.is_empty());
            assert!(after.carried_model_windows.is_empty());
        });
    }

    #[test]
    fn a_redeemed_reset_does_not_bring_back_the_omitted_fable_window() {
        with_home(|| {
            let key = "label:fable-redeemed";
            store_success(key, &with_fable(sample(), 1.0, "2999-01-01T00:00:00Z"));
            invalidate(|candidate| candidate == key);
            let after = store_success(key, &sample());
            assert!(after.model_scoped.is_empty());
            assert!(after.carried_model_windows.is_empty());
        });
    }

    #[test]
    fn response_headers_do_not_erase_the_known_fable_window() {
        with_home(|| {
            let key = "label:headers-fable";
            store_success(key, &with_fable(sample(), 1.0, "2999-01-01T00:00:00Z"));
            let after = store_response_limits(
                key,
                Some((0.5, "2999-01-01T00:00:00Z".into())),
                Some((0.93, "2999-01-01T00:00:00Z".into())),
            );
            assert_eq!(after.model_scoped.len(), 1);
            assert_eq!(after.model_scoped[0].utilization, 1.0);
            assert_eq!(after.carried_model_windows.len(), 1);
        });
    }

    #[test]
    fn routing_hydration_only_imports_recent_saved_last_good_samples() {
        with_home(|| {
            let mut good = sample();
            good.seven_day = 1.0;
            good.seven_day_resets_at = Some("2999-01-01T00:00:00Z".into());
            for key in [
                "label:routing-dated",
                "label:routing-old",
                "label:default",
                "label:",
                "token:external",
            ] {
                store_success(key, &good);
            }
            update("label:routing-dated", |entry| {
                entry.last_good.as_mut().unwrap().fetched_unix_ms -= 3_600_000;
            });
            update("label:routing-old", |entry| {
                entry.last_good.as_mut().unwrap().fetched_unix_ms -= 86_401_000;
            });
            store_error_with_hint("label:routing-dated", "Usage API error (429)", Some("7200"));
            store_error("label:routing-error-only", "Usage API error (401)");
            let imported = saved_account_last_good();
            assert_eq!(imported.len(), 1);
            let usage = &imported["label:routing-dated"];
            assert_eq!(usage.seven_day, 1.0);
            assert!(usage.last_success_at.unwrap().elapsed() >= Duration::from_secs(3600));
            assert!(usage.last_error.as_deref().unwrap().contains("429"));
            assert!(
                usage.refresh_after.unwrap().duration_since(Instant::now())
                    > Duration::from_secs(7198)
            );
        });
    }

    #[test]
    fn anthropic_normal_polling_is_fifteen_minutes_and_openai_stays_five() {
        let at = Instant::now() - Duration::from_secs(600);
        let anthropic = UsageData {
            fetched_at: Some(at),
            ..Default::default()
        };
        let openai = super::super::OpenAIUsageData {
            fetched_at: Some(at),
            ..Default::default()
        };
        assert!(!anthropic.is_stale());
        assert!(openai.is_stale());
    }

    #[test]
    fn new_credentials_clear_auth_errors_but_not_inherited_rate_limit_deadlines() {
        with_home(|| {
            let key = "label:relogin-policy";
            store_error_with_hint(key, "Usage API error (429)", Some("3600"));
            let deadline = load()[key].retry_not_before_ms;
            store_error(key, "Usage API error (401)");
            clear_auth_failure(key);
            let entry = load().remove(key).unwrap();
            assert_eq!(entry.retry_not_before_ms, deadline);
            assert_eq!(entry.adaptive_interval_secs, 1800);
            assert!(entry.error.is_none());
            assert!(fresh(key).is_some());

            let key = "label:relogin-auth-only";
            store_success(key, &sample());
            store_error(key, "Usage API error (401)");
            clear_auth_failure(key);
            assert!(fresh(key).is_none());
            assert!(
                load()
                    .get(key)
                    .is_none_or(|entry| entry.last_good.is_none())
            );
        });
    }

    #[test]
    fn slowdown_survives_success_and_restart_with_matching_ram_deadline() {
        with_home(|| {
            let key = "label:adaptive";
            store_error(key, "429");
            assert_eq!(load()[key].adaptive_interval_secs, 1800);
            let ram = store_success(key, &sample());
            let disk = fresh(key).unwrap();
            assert!(ram.last_error.is_none());
            assert!(ram.last_success_at.is_some());
            let remaining = ram.refresh_after.unwrap().duration_since(Instant::now());
            assert!(remaining > Duration::from_secs(1798));
            assert!(remaining <= Duration::from_secs(1800));
            assert!(
                ram.refresh_after
                    .unwrap()
                    .max(disk.refresh_after.unwrap())
                    .duration_since(ram.refresh_after.unwrap().min(disk.refresh_after.unwrap()))
                    < Duration::from_millis(20)
            );
            store_error(key, "429");
            assert_eq!(load()[key].adaptive_interval_secs, 3600);
            store_success(key, &sample());
            store_error(key, "429");
            assert_eq!(load()[key].adaptive_interval_secs, 3600);
        });
    }

    #[test]
    fn retry_hints_respect_policy_floor_and_can_extend_beyond_adaptive_cap() {
        with_home(|| {
            for hint in ["0", "62", "garbage", "-1", "1.5", "18446744073709551615"] {
                let key = format!("label:hint-{hint}");
                let ram = store_error_with_hint(&key, "429", Some(hint));
                let left = ram.refresh_after.unwrap().duration_since(Instant::now());
                assert!(left > Duration::from_secs(1798), "hint {hint}");
                assert!(left <= Duration::from_secs(1800), "hint {hint}");
                let disk = fresh(&key).unwrap();
                assert!(
                    ram.refresh_after
                        .unwrap()
                        .max(disk.refresh_after.unwrap())
                        .duration_since(
                            ram.refresh_after.unwrap().min(disk.refresh_after.unwrap())
                        )
                        < Duration::from_millis(20)
                );
            }
            let now = now_ms();
            assert_eq!(retry_after_ms("62", now), Some(now + 62_000));
            let future = chrono::DateTime::from_timestamp_millis(now + 7_200_000).unwrap();
            let hint = future.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
            let date_ms = retry_after_ms(&hint, now).unwrap();
            assert!((7_199_000..=7_200_000).contains(&(date_ms - now)));
            let data = store_error_with_hint("label:date", "429", Some(&hint));
            assert!(
                data.refresh_after.unwrap().duration_since(Instant::now())
                    > Duration::from_secs(7198)
            );
            store_success("label:date", &sample());
            assert!(
                fresh("label:date")
                    .unwrap()
                    .refresh_after
                    .unwrap()
                    .duration_since(Instant::now())
                    > Duration::from_secs(7198)
            );
            for invalid in [
                "",
                "yesterday",
                "-62",
                "0.1",
                "999999999999999999999999",
                "Sun, 18 Oct 2020 00:15:00 GMT",
                "62\nInjected",
            ] {
                assert!(retry_after_ms(invalid, now).is_none(), "{invalid}");
            }
        });
    }

    #[test]
    fn reset_and_expired_windows_never_bypass_provider_deadline() {
        with_home(|| {
            let key = "label:reset";
            let mut data = sample();
            data.five_hour_resets_at = Some("2020-01-01T00:00:00Z".into());
            let ram = store_success(key, &data);
            assert!(!ram.is_stale());
            assert!(!fresh(key).unwrap().is_stale());
            let before = load()[key].last_good.as_ref().unwrap().fetched_unix_ms + 900_000;
            invalidate(|candidate| candidate == key);
            assert_eq!(load()[key].retry_not_before_ms, Some(before));
            let cleared = fresh(key).unwrap();
            assert!(!cleared.is_stale());
            assert!(cleared.last_error.is_some());
            assert!(cleared.last_success_at.is_none());
            assert_eq!(cleared.five_hour, 0.0);
        });
    }

    #[test]
    fn legacy_rate_limit_history_is_retained_after_success() {
        with_home(|| {
            let key = "label:legacy";
            let entry: Entry = serde_json::from_value(serde_json::json!({
                "last_good": null,
                "error": "429",
                "error_unix_ms": now_ms()
            }))
            .unwrap();
            crate::storage::write_json_secret(&path().unwrap(), &HashMap::from([(key, entry)]))
                .unwrap();
            assert!(!fresh(key).unwrap().is_stale());
            store_success(key, &sample());
            assert_eq!(load()[key].adaptive_interval_secs, 1800);
        });
    }

    #[test]
    fn old_good_provenance_is_not_resurrected_by_a_long_retry_hint() {
        with_home(|| {
            let key = "label:old-good";
            store_success(key, &sample());
            update(key, |entry| {
                entry.last_good.as_mut().unwrap().fetched_unix_ms -= 86_401_000
            });
            let data = store_error_with_hint(key, "429", Some("100000"));
            assert!(data.last_success_at.is_none());
            assert_eq!(data.five_hour, 0.0);
            assert!(data.last_error.is_some());
        });
    }

    #[test]
    fn success_is_shared_and_rate_limit_keeps_last_good_limits() {
        with_home(|| {
            assert!(fresh("label:a").is_none());
            store_success("label:a", &sample());
            let shared = fresh("label:a").unwrap();
            assert_eq!(shared.five_hour, 0.4);
            assert!(shared.last_error.is_none());

            store_error("label:a", "Usage API error (429 Too Many Requests)");
            let throttled = fresh("label:a").expect("backoff is shared");
            assert_eq!(throttled.five_hour, 0.4);
            assert!(
                throttled
                    .last_error
                    .as_deref()
                    .is_some_and(|error| error.contains("429"))
            );
            // The backoff timestamp, rather than the old successful fetch,
            // is used for retry timing. The returned data must still signal
            // that the displayed limits were not freshly confirmed.
            assert!(throttled.fetched_at.unwrap().elapsed() < Duration::from_secs(1));
            assert_eq!(last_good("label:a").unwrap().seven_day, 0.2);
        });
    }

    #[test]
    fn errors_without_data_back_off_and_invalidate_preserves_cooldown() {
        with_home(|| {
            store_error("label:b", "Usage API error (429 Too Many Requests)");
            let throttled = fresh("label:b").unwrap();
            assert!(throttled.last_error.unwrap().contains("429"));
            invalidate(|key| key == "label:b");
            assert!(
                fresh("label:b")
                    .unwrap()
                    .last_error
                    .unwrap()
                    .contains("429")
            );
        });
    }

    #[test]
    fn expired_backoff_allows_one_new_probe_and_failure_keeps_limits_unknown() {
        with_home(|| {
            let key = "label:expired-backoff-fixture";
            let map = HashMap::from([(
                key.to_string(),
                Entry {
                    last_good: Some(Snapshot {
                        fetched_unix_ms: now_ms() - 1_000_000,
                        five_hour: 0.4,
                        ..Default::default()
                    }),
                    error: Some("Usage API error (429 Too Many Requests)".into()),
                    error_unix_ms: Some(now_ms() - 901_000),
                    ..Default::default()
                },
            )]);
            crate::storage::write_json_secret(&path().unwrap(), &map).unwrap();
            assert!(fresh(key).is_none());
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let data = super::super::flight::fetch(key.into(), || async {
                    super::super::cache_anthropic_usage_failure(
                        key.into(),
                        "Usage API error (429 Too Many Requests)".into(),
                    )
                })
                .await
                .unwrap();
                assert_eq!(data.five_hour, 0.4);
                let snapshot =
                    super::super::anthropic_snapshot_from_usage("fixture".into(), None, &data);
                assert!(snapshot.error.is_some());
                assert_eq!(snapshot.five_hour_ratio, None);
                assert!(!snapshot.exhausted);
                super::super::flight::fetch(key.into(), || async {
                    panic!("renewed backoff must be reused")
                })
                .await
                .unwrap();
            });
        });
    }
}
