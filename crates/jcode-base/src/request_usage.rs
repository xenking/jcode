//! Durable reported usage and unconfirmed spend, summarized by route for
//! `jcode usage --requests`.
use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;
use std::{path::Path, time::Duration};

mod outcomes;
mod stats;
pub use outcomes::{
    ReportVerdict, RequestContext, RequestPrefix, RequestRole, TerminalState, WorkerSpawn,
    finish_worker, mark_request_unsent, record_request_context, record_tool_call,
    record_tool_error, register_daemon, register_worker, report_verdict,
};
pub use stats::stats;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestRecord {
    pub request_id: String,
    pub session_id: String,
    pub provider: String,
    pub model: String,
    /// The route's authentication/runtime method, empty when unknown.
    pub api_method: String,
    pub cached_input: u64,
    /// Prompt tokens the provider had to process, cache writes included.
    pub uncached_input: u64,
    pub cache_write: Option<u64>,
    pub output: u64,
    pub cost_micros: Option<u64>,
    pub estimated_cost: bool,
    /// The kv-cache monitor's reason when this request missed, else `None`.
    pub miss_reason: Option<String>,
    pub missed_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RouteSummary {
    pub provider: String,
    pub model: String,
    pub api_method: String,
    pub requests: u64,
    pub cached_input: u64,
    pub uncached_input: u64,
    pub output: u64,
    /// Real cache misses: expected rewrites (compaction, daily rollover) are
    /// not among them, nor in `missed_tokens` or `miss_reasons`.
    pub misses: u64,
    pub missed_tokens: u64,
    /// Miss counts by reason, most frequent first.
    pub miss_reasons: Vec<(String, u64)>,
    /// Requests that rewrote the cache by design, and the prompt tokens they
    /// had to process (cache writes included).
    pub expected_rewrites: u64,
    pub rewritten_tokens: u64,
    pub unknown_attempts: u64,
    pub unknown_input_tokens_estimate: u64,
    pub first_request: String,
    pub last_request: String,
}

fn path() -> Result<std::path::PathBuf> {
    Ok(crate::storage::jcode_dir()?.join("request-usage-v1.sqlite3"))
}

fn open(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(2))?;
    // Switching to WAL takes an exclusive lock on a rollback-journal database.
    // A concurrent opener can still use the current mode without losing usage.
    if let Err(error) = db.pragma_update(None, "journal_mode", "WAL")
        && !matches!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
        )
    {
        return Err(error.into());
    }
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS requests (
          request_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, at TEXT NOT NULL,
          provider TEXT NOT NULL, model TEXT NOT NULL, api_method TEXT NOT NULL,
          cached_input INTEGER NOT NULL, uncached_input INTEGER NOT NULL, output INTEGER NOT NULL,
          miss_reason TEXT, missed_tokens INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS requests_route ON requests(provider, model, api_method);
        CREATE INDEX IF NOT EXISTS requests_provider_at ON requests(provider COLLATE NOCASE, at);
        CREATE TABLE IF NOT EXISTS unknown_attempts (
          session_id TEXT NOT NULL, at TEXT NOT NULL,
          provider TEXT NOT NULL, model TEXT NOT NULL, api_method TEXT NOT NULL,
          reason TEXT NOT NULL, estimated_input_tokens INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS requests_session ON requests(session_id);
        CREATE TABLE IF NOT EXISTS request_stats (
          request_id TEXT PRIMARY KEY REFERENCES requests(request_id),
          cache_write INTEGER, cost_micros INTEGER, estimated_cost INTEGER NOT NULL);",
    )?;
    Ok(db)
}

/// Record a completed request. A repeated `request_id` is counted once.
pub fn record(request: &RequestRecord) -> Result<()> {
    record_at(&path()?, request)
}

pub fn record_unknown(
    session_id: &str,
    provider: &str,
    model: &str,
    api_method: &str,
    reason: jcode_session_types::UnknownSpendReason,
    estimated_input_tokens: u64,
) -> Result<()> {
    open(&path()?)?.execute(
        "INSERT INTO unknown_attempts VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            session_id,
            chrono::Utc::now().to_rfc3339(),
            provider,
            model,
            api_method,
            serde_json::to_string(&reason)?,
            i64::try_from(estimated_input_tokens).unwrap_or(i64::MAX),
        ],
    )?;
    Ok(())
}

fn record_at(path: &Path, request: &RequestRecord) -> Result<()> {
    let mut db = open(path)?;
    let tx = db.transaction()?;
    let inserted = tx.execute(
        "INSERT INTO requests
         (request_id, session_id, at, provider, model, api_method, cached_input, uncached_input,
          output, miss_reason, missed_tokens)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
         ON CONFLICT(request_id) DO NOTHING",
        params![
            request.request_id,
            request.session_id,
            chrono::Utc::now().to_rfc3339(),
            request.provider,
            request.model,
            request.api_method,
            request.cached_input,
            request.uncached_input,
            request.output,
            request.miss_reason,
            request.missed_tokens,
        ],
    )?;
    if inserted != 0 {
        tx.execute(
            "INSERT INTO request_stats VALUES (?1,?2,?3,?4)",
            params![
                request.request_id,
                request.cache_write,
                request.cost_micros,
                request.estimated_cost
            ],
        )?;
    }
    Ok(tx.commit()?)
}

/// Totals per route, busiest first. Empty when nothing was recorded yet.
pub fn summarize() -> Result<Vec<RouteSummary>> {
    let path = path()?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    summarize_at(&path)
}

/// The wire reasons of `MissReason::is_expected_rewrite`, as an SQL list.
const EXPECTED: &str = "('compaction', 'daily_rollover')";

fn summarize_at(path: &Path) -> Result<Vec<RouteSummary>> {
    let db = open(path)?;
    let mut routes = db
        .prepare(&format!(
            "WITH combined AS (
                SELECT provider, model, api_method, at, cached_input, uncached_input,
                       output, miss_reason, missed_tokens, 0 AS unknown, 0 AS estimate FROM requests
                UNION ALL
                SELECT provider, model, api_method, at, 0, 0, 0, NULL, 0, 1, estimated_input_tokens
                FROM unknown_attempts
             )
             SELECT provider, model, api_method, COUNT(*), SUM(cached_input), SUM(uncached_input),
                SUM(output),
                COUNT(CASE WHEN miss_reason NOT IN {EXPECTED} THEN 1 END),
                SUM(CASE WHEN miss_reason NOT IN {EXPECTED} THEN missed_tokens ELSE 0 END),
                MIN(at), MAX(at),
                COUNT(CASE WHEN miss_reason IN {EXPECTED} THEN 1 END),
                SUM(CASE WHEN miss_reason IN {EXPECTED} THEN uncached_input ELSE 0 END),
                SUM(unknown), SUM(estimate)
             FROM combined GROUP BY provider, model, api_method ORDER BY COUNT(*) DESC, model"
        ))?
        .query_map([], |row| {
            Ok(RouteSummary {
                provider: row.get(0)?,
                model: row.get(1)?,
                api_method: row.get(2)?,
                requests: row.get(3)?,
                cached_input: row.get(4)?,
                uncached_input: row.get(5)?,
                output: row.get(6)?,
                misses: row.get(7)?,
                missed_tokens: row.get(8)?,
                miss_reasons: Vec::new(),
                first_request: row.get(9)?,
                last_request: row.get(10)?,
                expected_rewrites: row.get(11)?,
                rewritten_tokens: row.get(12)?,
                unknown_attempts: row.get(13)?,
                unknown_input_tokens_estimate: row.get(14)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut reasons = db.prepare(&format!(
        "SELECT miss_reason, COUNT(*) FROM requests
         WHERE provider=?1 AND model=?2 AND api_method=?3
           AND miss_reason IS NOT NULL AND miss_reason NOT IN {EXPECTED}
         GROUP BY miss_reason ORDER BY COUNT(*) DESC, miss_reason"
    ))?;
    for route in &mut routes {
        route.miss_reasons = reasons
            .query_map(
                params![route.provider, route.model, route.api_method],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect::<rusqlite::Result<_>>()?;
    }
    Ok(routes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_usage_is_readable_while_wal_mode_cannot_be_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.sqlite3");
        record_at(&path, &request("saved", 0, 100, None)).unwrap();
        let mut reader = Connection::open(&path).unwrap();
        let journal: String = reader
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(journal, "wal");
        reader
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        let snapshot = reader.transaction().unwrap();
        let count = snapshot
            .query_row("SELECT COUNT(*) FROM requests", [], |row| {
                row.get::<_, u64>(0)
            })
            .unwrap();
        assert_eq!(count, 1);

        let routes = summarize_at(&path).unwrap();
        assert_eq!(routes[0].requests, 1);
    }

    fn request(id: &str, cached: u64, uncached: u64, miss: Option<&str>) -> RequestRecord {
        RequestRecord {
            request_id: id.into(),
            session_id: "s".into(),
            provider: "Claude".into(),
            model: "m".into(),
            api_method: "claude-oauth".into(),
            cached_input: cached,
            uncached_input: uncached,
            cache_write: None,
            output: 5,
            cost_micros: None,
            estimated_cost: false,
            miss_reason: miss.map(str::to_owned),
            missed_tokens: if miss.is_some() { 900 } else { 0 },
        }
    }

    #[test]
    fn totals_per_route_survive_a_reopen_and_ignore_a_repeated_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.sqlite3");
        record_at(&path, &request("r1", 0, 1000, None)).unwrap();
        record_at(&path, &request("r2", 1000, 40, None)).unwrap();
        // A new process (the daemon restarted) keeps counting on the same file.
        record_at(
            &path,
            &request("r3", 200, 900, Some("input_prefix_changed")),
        )
        .unwrap();
        record_at(
            &path,
            &request("r3", 200, 900, Some("input_prefix_changed")),
        )
        .unwrap();
        let mut other = request("r4", 0, 10, None);
        other.model = "other".into();
        record_at(&path, &other).unwrap();

        let routes = summarize_at(&path).unwrap();
        assert_eq!(routes.len(), 2);
        let route = &routes[0];
        assert_eq!((route.model.as_str(), route.requests), ("m", 3));
        assert_eq!((route.cached_input, route.uncached_input), (1200, 1940));
        assert_eq!((route.misses, route.missed_tokens), (1, 900));
        assert_eq!(
            route.miss_reasons,
            vec![("input_prefix_changed".to_owned(), 1)]
        );
        assert_eq!(routes[1].requests, 1);
    }

    #[test]
    fn expected_rewrites_are_their_own_number_not_misses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.sqlite3");
        record_at(&path, &request("r1", 1000, 40, None)).unwrap();
        record_at(&path, &request("r2", 0, 130_000, Some("compaction"))).unwrap();
        record_at(&path, &request("r3", 0, 90_000, Some("daily_rollover"))).unwrap();
        record_at(
            &path,
            &request("r4", 200, 900, Some("input_prefix_changed")),
        )
        .unwrap();

        let route = &summarize_at(&path).unwrap()[0];
        assert_eq!((route.misses, route.missed_tokens), (1, 900));
        assert_eq!(
            route.miss_reasons,
            vec![("input_prefix_changed".to_owned(), 1)]
        );
        assert_eq!(
            (route.expected_rewrites, route.rewritten_tokens),
            (2, 220_000)
        );
        // The ids the SQL list spells are exactly the ones the monitor calls expected.
        for id in ["compaction", "daily_rollover"] {
            assert!(crate::kv_cache_monitor::MissReason::id_is_expected_rewrite(
                id
            ));
        }
    }
}
