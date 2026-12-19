//! Daemon-side routing meters: one [`Snapshot`] of every routing account's usage
//! for the routing engine, plus the local priced spend ledger behind budgets.
//!
//! [`snapshot`] never touches the network. Claude and OpenAI readings come from
//! the per-account usage caches `/usage` and the account pickers already fill,
//! OpenCode and Cursor readings from samples published by their usage fetchers. Call
//! [`prefetch`] from a background task to keep the caches warm. Unknown, failed
//! or rolled-over meters produce no reading.
//!
//! Spend limits count what jcode itself priced. [`record_priced_spend`] appends
//! one row per billed API-key call to `spend-ledger-v1.sqlite3` under the jcode
//! home, next to `model-usage-v1.sqlite3`. Spend made by other tools or by
//! sessions that never ran a priced TUI client is not in it.

use std::time::Duration;

use chrono::Local;
use jcode_routing_meters::{Ledger, Meters, SnapshotCache, SpendRow, UsageHistory};
use jcode_routing_policy::{AccountId, Balance, Grant, Policy, Reading, Snapshot};

use crate::usage::{self, MultiAccountProviderKind};

/// How long a built snapshot answers repeated decisions.
const SNAPSHOT_TTL: Duration = Duration::from_secs(10);

static SNAPSHOTS: SnapshotCache = SnapshotCache::new(SNAPSHOT_TTL);

fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The spend ledger for the current jcode home.
pub fn ledger() -> Option<Ledger> {
    let dir = crate::storage::jcode_dir().ok()?;
    Some(Ledger::at(dir.join("spend-ledger-v1.sqlite3")))
}

/// The request ledger that already records every completed turn's timestamp,
/// route and API-equivalent cost, when the home has one.
pub fn usage_history() -> Option<UsageHistory> {
    let Ok(dir) = crate::storage::jcode_dir() else {
        crate::logging::debug("Routing history unavailable: could not resolve the Jcode home");
        return None;
    };
    let path = dir.join("request-usage-v1.sqlite3");
    match path.try_exists() {
        Ok(true) => Some(UsageHistory::at(path).with_read_error_reporter(|error| {
            crate::logging::debug_lazy(|| match error.sqlite_error_code() {
                Some(code) => format!("Could not read routing history: SQLite {code:?}"),
                None => "Could not read routing history: invalid data".into(),
            });
        })),
        Ok(false) => None,
        Err(error) => {
            crate::logging::debug_lazy(|| {
                format!("Could not check routing history: {:?}", error.kind())
            });
            None
        }
    }
}

/// Meters read from caches only.
struct CachedMeters;

impl Meters for CachedMeters {
    fn readings(&self, account: &AccountId, now: i64) -> Option<Vec<Reading>> {
        match account.provider() {
            "claude" | "anthropic" => {
                let label = account
                    .label()
                    .map(str::to_string)
                    .or_else(crate::auth::claude::active_account_label)?;
                usage::anthropic_account_readings(&label, now)
            }
            "openai" => {
                let label = account
                    .label()
                    .map(str::to_string)
                    .or_else(crate::auth::codex::active_account_label)?;
                usage::openai_account_readings(&label, now)
            }
            _ => usage::published_account_readings(account, now),
        }
    }

    fn grants(&self, account: &AccountId, now: i64) -> Vec<Grant> {
        let (Some(kind), Some(label)) = (
            match account.provider() {
                "claude" | "anthropic" => Some(MultiAccountProviderKind::Anthropic),
                "openai" => Some(MultiAccountProviderKind::OpenAI),
                _ => None,
            },
            account.label(),
        ) else {
            return Vec::new();
        };
        usage::account_grants(kind, label, now)
    }

    fn balances(&self, account: &AccountId, _now: i64) -> Vec<Balance> {
        match account.provider() {
            "openai" => account
                .label()
                .map(str::to_string)
                .or_else(crate::auth::codex::active_account_label)
                .map_or_else(Vec::new, |label| usage::openai_account_balances(&label)),
            _ => Vec::new(),
        }
    }
}

/// One account's readings from the caches alone, for a page that lists
/// credentials without a routing entry. `None` is unknown.
pub fn account_readings(account: &AccountId, now: i64) -> Option<Vec<Reading>> {
    CachedMeters
        .readings(account, now)
        .filter(|readings| !readings.is_empty())
}

/// The measured state of every account and ledger budget in `policy` at `now`
/// (unix seconds), shared for a few seconds between callers. Availability is
/// `Ready` for every account: egress and eviction are the caller's to layer on.
pub fn snapshot(policy: &Policy, now: i64) -> Snapshot {
    SNAPSHOTS.get(policy, || fresh_snapshot(policy, now))
}

pub(crate) fn fresh_snapshot(policy: &Policy, now: i64) -> Snapshot {
    let ledger = ledger();
    let history = usage_history();
    jcode_routing_meters::build(
        policy,
        now,
        &CachedMeters,
        ledger.as_ref(),
        history.as_ref(),
        &Local,
    )
}

/// Forget the shared snapshot, so a test that changes a cache sees it at once.
#[cfg(test)]
pub(crate) fn invalidate_snapshots() {
    SNAPSHOTS.invalidate();
}

/// Refreshes the caches [`snapshot`] reads: saved Claude and OpenAI logins, then
/// every other provider's usage report. Each fetcher keeps its own freshness
/// rules, so calling this often is cheap.
pub async fn prefetch() {
    let _ = usage::fetch_oauth_account_usage(MultiAccountProviderKind::Anthropic).await;
    let _ = usage::fetch_oauth_account_usage(MultiAccountProviderKind::OpenAI).await;
    let _ = usage::fetch_all_provider_usage().await;
    SNAPSHOTS.invalidate();
}

/// The routing account a spend-ledger source key bills. Legacy keys map to the
/// bare provider id (`openai-compatible:deepseek` is `deepseek`, `claude:api-key`
/// is `claude`); a key that already is an account id (`opencode-go:second`,
/// `openrouter`) is kept exactly.
pub fn account_id_for_source_key(source_key: &str) -> Option<AccountId> {
    let key = source_key.trim();
    let raw = if let Some(profile) = key.strip_prefix("openai-compatible:") {
        profile
    } else if key == "claude:api-key" {
        "claude"
    } else if key == "openai:api-key" {
        "openai"
    } else {
        key
    };
    AccountId::parse(raw)
}

/// Records one billed API-key call in the activity totals shown by `/usage` and
/// in the routing spend ledger. `source_key` is the activity ledger key.
pub fn record_priced_spend(source_key: &str, model: &str, usd: f64, tokens: u64) {
    crate::provider_activity::record_spend(source_key, usd);
    record_ledger_row(source_key, model, usd, tokens, now_unix());
}

/// Charge an estimated prompt to local routing caps only. An unavailable price
/// is not a zero-dollar reading. Reported API-key activity and provider quotas
/// remain separate.
pub fn record_estimated_spend(
    source_key: &str,
    routed_account: Option<&str>,
    model: &str,
    input_tokens: u64,
) {
    let key = crate::auth::spend_ledger_key(source_key);
    let Some(account) = routed_account
        .and_then(AccountId::parse)
        .or_else(|| account_id_for_source_key(&key))
    else {
        return;
    };
    let Some(ledger) = ledger() else {
        return;
    };
    let usd = crate::provider::pricing::metered_pricing_for_source(source_key, model)
        .and_then(|price| price.input_price_per_mtok_micros)
        .map(|price| price as f64 * input_tokens as f64 / 1_000_000_000_000.0);
    match ledger.record_estimate(now_unix(), &account, model, usd, input_tokens) {
        Ok(()) => SNAPSHOTS.invalidate(),
        Err(error) => {
            crate::logging::warn(&format!("estimated spend ledger write failed: {error}"))
        }
    }
}

fn record_ledger_row(source_key: &str, model: &str, usd: f64, tokens: u64, at: i64) {
    let (Some(account), Some(ledger)) = (account_id_for_source_key(source_key), ledger()) else {
        return;
    };
    let row = SpendRow {
        at,
        account,
        model: model.trim().to_string(),
        usd,
        tokens,
    };
    if let Err(error) = ledger.record(&row) {
        crate::logging::warn(&format!("spend ledger write failed: {error}"));
    }
}

#[cfg(test)]
#[path = "routing_meters_tests.rs"]
mod tests;
