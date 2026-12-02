//! Local reported and estimated spend, summed per budget scope and window.
//!
//! The store is a SQLite file next to `model-usage-v1.sqlite3`. Connections are
//! opened per operation so several jcode processes can append at once.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{Datelike, NaiveDate, TimeZone};
use jcode_routing_policy::config::Unit;
use jcode_routing_policy::{AccountId, Scope, Window};
use rusqlite::{Connection, params};

/// One billed call. `account` is the exact routing account id; the provider is
/// derived from it so a row can never disagree with its account.
#[derive(Debug, Clone, PartialEq)]
pub struct SpendRow {
    /// Unix seconds.
    pub at: i64,
    pub account: AccountId,
    pub model: String,
    pub usd: f64,
    pub tokens: u64,
}

#[derive(Debug, Clone)]
pub struct Ledger {
    path: PathBuf,
}

impl Ledger {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn open(&self) -> rusqlite::Result<Connection> {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let db = Connection::open(&self.path)?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
            CREATE TABLE IF NOT EXISTS spend (
              at INTEGER NOT NULL, account TEXT NOT NULL, provider TEXT NOT NULL,
              model TEXT NOT NULL, usd REAL NOT NULL, tokens INTEGER NOT NULL);
            CREATE INDEX IF NOT EXISTS spend_at ON spend(at);
            CREATE TABLE IF NOT EXISTS spend_estimates (
              at INTEGER NOT NULL, account TEXT NOT NULL, model TEXT NOT NULL,
              usd REAL, tokens INTEGER NOT NULL);
            CREATE INDEX IF NOT EXISTS spend_estimates_at ON spend_estimates(at);",
        )?;
        Ok(db)
    }

    /// Appends a row. Rows that carry no spend are ignored.
    pub fn record(&self, row: &SpendRow) -> rusqlite::Result<()> {
        let usd = if row.usd.is_finite() { row.usd } else { 0.0 };
        if usd <= 0.0 && row.tokens == 0 {
            return Ok(());
        }
        self.open()?.execute(
            "INSERT INTO spend(at, account, provider, model, usd, tokens)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                row.at,
                row.account.as_str(),
                row.account.provider(),
                row.model,
                usd.max(0.0),
                i64::try_from(row.tokens).unwrap_or(i64::MAX),
            ],
        )?;
        Ok(())
    }

    pub fn record_estimate(
        &self,
        at: i64,
        account: &AccountId,
        model: &str,
        usd: Option<f64>,
        input_tokens: u64,
    ) -> rusqlite::Result<()> {
        self.open()?.execute(
            "INSERT INTO spend_estimates(at, account, model, usd, tokens) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                at,
                account.as_str(),
                model,
                usd.filter(|cost| cost.is_finite() && *cost >= 0.0),
                i64::try_from(input_tokens).unwrap_or(i64::MAX),
            ],
        )?;
        Ok(())
    }

    /// What `scope` spent in `[from, to]` (unix seconds, inclusive), in `unit`.
    /// Only `Usd` and `Tokens` are ledger units; others are unreadable.
    pub fn sum(&self, scope: &Scope, unit: Unit, from: i64, to: i64) -> Option<f64> {
        let column = match unit {
            Unit::Usd => "usd",
            Unit::Tokens => "tokens",
            Unit::Percent | Unit::Credits => return None,
        };
        let db = self.open().ok()?;
        let mut statement = db
            .prepare(&format!(
                "WITH combined AS (
                    SELECT at, account, model, {column} AS amount FROM spend
                    UNION ALL
                    SELECT at, account, model, {column} AS amount FROM spend_estimates
                 )
                 SELECT account, model, SUM(amount), COUNT(*) = COUNT(amount) FROM combined
                 WHERE at >= ?1 AND at <= ?2 GROUP BY account, model"
            ))
            .ok()?;
        let groups = statement
            .query_map(params![from, to], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<f64>>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            })
            .ok()?;
        let mut total = 0.0;
        for group in groups {
            let (account, model, amount, complete) = group.ok()?;
            if let Some(account) = AccountId::parse(&account)
                && scope.covers(&account, &model)
            {
                if !complete {
                    return None;
                }
                total += amount?;
            }
        }
        Some(total)
    }
}

/// Unix second a window that ends at `now` began. A month starts at local
/// midnight of its anchor day in `tz` (the 1st for a calendar month), so a
/// spend limit follows the user's own month rather than UTC's.
pub fn window_start<Tz: TimeZone>(window: Window, now: i64, tz: &Tz) -> Option<i64> {
    match window {
        Window::Span { secs } => now.checked_sub(i64::try_from(secs).ok()?),
        Window::Month { day } => {
            let local = tz.timestamp_opt(now, 0).single()?;
            let (year, month) = if local.day() >= u32::from(day) {
                (local.year(), local.month())
            } else if local.month() == 1 {
                (local.year() - 1, 12)
            } else {
                (local.year(), local.month() - 1)
            };
            local_midnight(tz, year, month, day)
        }
    }
}

/// Unix second the window running at `now` resets: the next anchor day for a
/// month. A rolling span never resets at one moment, so it has none.
pub fn window_reset<Tz: TimeZone>(window: Window, now: i64, tz: &Tz) -> Option<i64> {
    match window {
        Window::Span { .. } => None,
        Window::Month { day } => {
            let start = tz
                .timestamp_opt(window_start(window, now, tz)?, 0)
                .single()?;
            let (year, month) = if start.month() == 12 {
                (start.year() + 1, 1)
            } else {
                (start.year(), start.month() + 1)
            };
            local_midnight(tz, year, month, day)
        }
    }
}

fn local_midnight<Tz: TimeZone>(tz: &Tz, year: i32, month: u32, day: u8) -> Option<i64> {
    let date = NaiveDate::from_ymd_opt(year, month, u32::from(day))?;
    // A zone can skip local midnight; take the first hour that exists.
    (0..4).find_map(|hour| {
        let naive = date.and_hms_opt(hour, 0, 0)?;
        tz.from_local_datetime(&naive)
            .earliest()
            .map(|start| start.timestamp())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spend_budget_includes_estimated_input_without_fabricating_a_price() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::at(dir.path().join("spend.sqlite3"));
        let account = AccountId::parse("openai").unwrap();
        let scope = Scope::Account(account.clone());
        ledger
            .record(&SpendRow {
                at: 10,
                account: account.clone(),
                model: "fixture-model".into(),
                usd: 1.0,
                tokens: 20,
            })
            .unwrap();
        ledger
            .record_estimate(11, &account, "fixture-model", Some(0.5), 100)
            .unwrap();
        assert_eq!(ledger.sum(&scope, Unit::Tokens, 0, 11), Some(120.0));
        assert_eq!(ledger.sum(&scope, Unit::Usd, 0, 11), Some(1.5));
        ledger
            .record_estimate(12, &account, "other-model", None, 50)
            .unwrap();
        assert_eq!(ledger.sum(&scope, Unit::Tokens, 0, 12), Some(170.0));
        assert_eq!(ledger.sum(&scope, Unit::Usd, 0, 12), None);
        assert_eq!(
            ledger.sum(&Scope::Provider("claude".into()), Unit::Usd, 0, 12),
            Some(0.0)
        );
    }
}
