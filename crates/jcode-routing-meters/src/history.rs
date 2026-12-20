//! Local request history: the owner's trailing spend and per-account capacity
//! calibration, read from `request-usage-v1.sqlite3`.
//!
//! The request ledger already records every completed provider request with
//! its time, provider, route (`api_method`, which carries `@label` for a
//! routed login), token counters and API-equivalent cost (micros USD). Nothing
//! new is persisted: the routing snapshot reads this existing history.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use jcode_routing_policy::config::Unit;
use jcode_routing_policy::{AccountId, Reading};
use rusqlite::{Connection, OpenFlags, params_from_iter, types::Type};

/// A percent window must have moved at least this far before it refines the
/// plan prior: smaller movements are too noisy to price a whole window.
pub const MIN_CALIBRATION_PCT: f64 = 5.0;

const WEEK_SECS: i64 = 7 * 86_400;

#[derive(Debug, Clone)]
pub struct UsageHistory {
    path: PathBuf,
    report_read_error: Option<fn(&rusqlite::Error)>,
}

impl UsageHistory {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            report_read_error: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read failures leave history unknown. The caller can report them separately.
    pub fn with_read_error_reporter(mut self, report: fn(&rusqlite::Error)) -> Self {
        self.report_read_error = Some(report);
        self
    }

    fn read<T>(&self, query: impl FnOnce(&Connection) -> rusqlite::Result<Option<T>>) -> Option<T> {
        if !self.path.exists() {
            return None;
        }
        let result = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .and_then(|db| {
            db.busy_timeout(Duration::from_secs(1))?;
            query(&db)
        });
        match result {
            Ok(value) => value,
            Err(error) => {
                if let Some(report) = self.report_read_error {
                    report(&error);
                }
                None
            }
        }
    }

    pub(crate) fn forecasts(
        &self,
        providers: &[String],
        now: i64,
    ) -> Option<BTreeMap<String, f64>> {
        let families = provider_filters(providers);
        if families.is_empty() {
            return None;
        }
        self.read(|db| {
            let placeholders = placeholders(3, families.len());
            let mut stmt = db.prepare(&forecast_sql(&placeholders))?;
            let mut params = vec![iso(now - WEEK_SECS), iso(now)];
            params.extend(families);
            let mut rows = stmt.query(params_from_iter(params.iter()))?;
            let mut costs = BTreeMap::<String, i128>::new();
            while let Some(row) = rows.next()? {
                let name: String = row.get(0)?;
                let micros: i64 = row.get(1)?;
                let name = name.to_ascii_lowercase();
                let family =
                    provider_family(name.strip_prefix("openai-compatible:").unwrap_or(&name));
                *costs.entry(family).or_default() += i128::from(micros);
            }
            Ok(Some(
                costs
                    .into_iter()
                    .map(|(family, micros)| {
                        (
                            family,
                            micros.max(0) as f64 / 1_000_000.0 / WEEK_SECS as f64,
                        )
                    })
                    .collect(),
            ))
        })
    }

    /// Measured scale in API-equivalent USD per percent: cost of the turns
    /// served by `account` in its percent windows' current periods divided by
    /// the percent each window moved. The longest complete window wins.
    pub fn measured_scale(
        &self,
        account: &AccountId,
        readings: &[Reading],
        now: i64,
    ) -> Option<f64> {
        let families = provider_filters(&[account.provider().to_string()]);
        if families.is_empty() {
            return None;
        }
        self.read(|db| measured_scale(db, &families, account, readings, now))
    }
}

fn measured_scale(
    db: &Connection,
    families: &[String],
    account: &AccountId,
    readings: &[Reading],
    now: i64,
) -> rusqlite::Result<Option<f64>> {
    let Some(earliest) = earliest_request(db, families)? else {
        return Ok(None);
    };
    let mut best: Option<(u64, f64, f64)> = None;
    for reading in readings {
        if reading.unit != Unit::Percent
            || reading.model_class.is_some()
            || !reading.used.is_finite()
            || reading.used < MIN_CALIBRATION_PCT
            || reading.used > 100.0
        {
            continue;
        }
        let Some(resets_at) = reading.resets_at.filter(|at| *at > now) else {
            continue;
        };
        let span = reading.window.approx_secs();
        let start = resets_at.saturating_sub(span as i64);
        if start >= now {
            continue;
        }
        // A window that began before recorded history cannot be priced
        // from the part of it that was recorded.
        if earliest > start {
            continue;
        }
        let (total, priced, micros) = account_spend(db, families, account, start, now)?;
        if total == 0 || priced != total || micros <= 0 {
            continue;
        }
        let measured = micros as f64 / 1_000_000.0 / reading.used;
        if !(measured.is_finite() && measured > 0.0) {
            continue;
        }
        let better = best.is_none_or(|(best_span, best_used, _)| {
            span > best_span || (span == best_span && reading.used > best_used)
        });
        if better {
            best = Some((span, reading.used, measured));
        }
    }
    Ok(best.map(|(_, _, measured)| measured))
}

// `at` is compared as raw text: the writer stores `chrono::Utc::now().to_rfc3339()`
// (always `+00:00`, 0/3/6/9 fractional digits), which sorts chronologically and
// against the whole-second bounds from `iso`. `provider` is matched with NOCASE
// on its own column so `requests_provider_at(provider COLLATE NOCASE, at)` serves
// both predicates; wrapping either column in a function forces a full scan.
pub(crate) fn forecast_sql(placeholders: &str) -> String {
    format!(
        "SELECT r.provider, SUM(s.cost_micros)
         FROM requests r JOIN request_stats s USING(request_id)
         WHERE r.provider COLLATE NOCASE IN ({placeholders})
           AND r.at >= ?1 AND r.at <= ?2 AND s.cost_micros IS NOT NULL
         GROUP BY r.provider COLLATE NOCASE"
    )
}

pub(crate) fn spend_sql(filter: &str, placeholders: &str) -> String {
    format!(
        "SELECT COUNT(*), COUNT(s.cost_micros), COALESCE(SUM(s.cost_micros), 0)
         FROM requests r LEFT JOIN request_stats s USING(request_id)
         WHERE r.provider COLLATE NOCASE IN ({placeholders})
           AND r.at >= ?1 AND r.at <= ?2
           {filter}"
    )
}

fn iso(now: i64) -> String {
    DateTime::<Utc>::from_timestamp(now, 0)
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
        .to_rfc3339()
}

pub(crate) fn placeholders(start: usize, count: usize) -> String {
    (0..count)
        .map(|index| format!("?{}", start + index))
        .collect::<Vec<_>>()
        .join(", ")
}

/// SQL values matching request `provider` rows for these routing providers.
fn provider_filters(providers: &[String]) -> Vec<String> {
    let mut out = BTreeSet::new();
    for provider in providers {
        let family = provider_family(provider);
        out.insert(family.clone());
        match family.as_str() {
            "claude" => {
                out.insert("anthropic".into());
                out.insert("claude-oauth".into());
            }
            "openai" => {
                out.insert("codex".into());
                out.insert("openai-oauth".into());
            }
            other => {
                out.insert(format!("openai-compatible:{other}"));
            }
        }
    }
    out.into_iter().collect()
}

pub(crate) fn provider_family(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "anthropic" | "claude" | "claude-oauth" => "claude".into(),
        "codex" | "openai" | "openai-oauth" => "openai".into(),
        other => other.into(),
    }
}

pub(crate) fn earliest_request(
    db: &Connection,
    families: &[String],
) -> rusqlite::Result<Option<i64>> {
    // One indexed MIN probe per family; a combined IN + ORDER BY would sort every row.
    let mut earliest: Option<String> = None;
    for family in families {
        let raw: Option<String> = db.query_row(
            "SELECT MIN(at) FROM requests WHERE provider COLLATE NOCASE = ?1",
            [family],
            |row| row.get(0),
        )?;
        if let Some(raw) = raw
            && earliest.as_ref().is_none_or(|best| raw < *best)
        {
            earliest = Some(raw);
        }
    }
    earliest
        .map(|raw| {
            DateTime::parse_from_rfc3339(&raw)
                .map(|at| at.timestamp())
                .map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(error))
                })
        })
        .transpose()
}

/// `(total requests, priced requests, cost micros)` attributed to `account`
/// in `[from, to]`.
fn account_spend(
    db: &Connection,
    families: &[String],
    account: &AccountId,
    from: i64,
    to: i64,
) -> rusqlite::Result<(usize, usize, i64)> {
    let label = account.label();
    let start = if label.is_some() { 4 } else { 3 };
    let placeholders = placeholders(start, families.len());
    let filter = if label.is_some() {
        "AND substr(r.api_method, -length(?3) - 1) = '@' || ?3"
    } else {
        "AND instr(r.api_method, '@') = 0"
    };
    let mut stmt = db.prepare(&spend_sql(filter, &placeholders))?;
    let mut params: Vec<String> = vec![iso(from), iso(to)];
    if let Some(label) = label {
        params.push(label.to_string());
    }
    params.extend(families.iter().cloned());
    let (total, priced, micros): (i64, i64, i64) = stmt
        .query_row(params_from_iter(params.iter()), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    Ok((
        usize::try_from(total.max(0)).unwrap_or(usize::MAX),
        usize::try_from(priced.max(0)).unwrap_or(usize::MAX),
        micros.max(0),
    ))
}
