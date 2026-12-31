use super::{open, path};
use anyhow::{Result, ensure};
use chrono::{SecondsFormat, Utc};
use jcode_usage_types::{
    ModelUsageStats, SessionUsageStats, UsageStats, UsageStatsQuery, UsageTotals,
};
use rusqlite::{Connection, params};
use std::{collections::BTreeMap, path::Path};

pub fn stats(query: &UsageStatsQuery) -> Result<UsageStats> {
    stats_at(&path()?, query)
}

fn stats_at(path: &Path, query: &UsageStatsQuery) -> Result<UsageStats> {
    ensure!(
        query.session_ids.len() <= 256,
        "At most 256 session IDs can be queried at once"
    );
    ensure!(
        !matches!((query.since_ms, query.until_ms), (Some(since), Some(until)) if since >= until),
        "The lower time bound must be before the upper bound"
    );
    let bound = |ms| {
        chrono::DateTime::<Utc>::from_timestamp_millis(ms)
            .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true))
            .ok_or_else(|| anyhow::anyhow!("Time bound is out of range"))
    };
    let since = query.since_ms.map(bound).transpose()?;
    let until = query.until_ms.map(bound).transpose()?;
    if !path.exists() {
        return Ok(UsageStats::default());
    }
    let db = open(path)?;
    // One SQLite read snapshot for the overall/model totals and optional session groups.
    let tx = db.unchecked_transaction()?;
    let ids = serde_json::to_string(&query.session_ids)?;
    let scope = if query.session_ids.is_empty() {
        ""
    } else {
        "AND session_id IN (SELECT value FROM json_each(?3))"
    };
    let grouped = |db: &Connection, sessions: bool| -> Result<_> {
        let session = if sessions { "session_id" } else { "''" };
        let mut stmt = db.prepare(&format!(
            "SELECT {session}, provider, model, COUNT(*),
                    SUM(max(0, uncached_input - coalesce(cache_write, 0))), SUM(output),
                    SUM(cached_input), coalesce(SUM(cache_write), 0), COUNT(cache_write),
                    SUM(cost_micros), COUNT(cost_micros), coalesce(SUM(estimated_cost), 0), MAX(at)
             FROM requests LEFT JOIN request_stats USING(request_id)
             WHERE (?1 IS NULL OR julianday(at) >= julianday(?1))
               AND (?2 IS NULL OR julianday(at) < julianday(?2))
               AND ?3 IS NOT NULL {scope}
             GROUP BY {session}, provider, model"
        ))?;
        let groups = stmt
            .query_map(params![since, until, ids], |row| {
                let mut totals = UsageTotals {
                    requests: row.get(3)?,
                    input_tokens: row.get(4)?,
                    output_tokens: row.get(5)?,
                    cache_read_tokens: row.get(6)?,
                    cache_write_tokens: row.get(7)?,
                    cache_write_reported_requests: row.get(8)?,
                    cost_micros: row.get(9)?,
                    priced_requests: row.get(10)?,
                    estimated_cost_requests: row.get(11)?,
                    ..UsageTotals::default()
                };
                finalize(&mut totals);
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    totals,
                    row.get::<_, String>(12)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(groups)
    };
    let mut result = UsageStats::default();
    for (_, provider, model, totals, _) in grouped(&tx, false)? {
        add(&mut result.total, &totals);
        result.by_model.push(ModelUsageStats {
            provider,
            model,
            totals,
        });
    }
    finalize(&mut result.total);
    result
        .by_model
        .sort_by_key(|row| std::cmp::Reverse(row.totals.requests));
    if query.group_by_session {
        let mut sessions = BTreeMap::new();
        for (session_id, provider, model, totals, last) in grouped(&tx, true)? {
            let (last_seen, entry) = sessions.entry(session_id.clone()).or_insert_with(|| {
                (
                    String::new(),
                    SessionUsageStats {
                        session_id,
                        provider: String::new(),
                        model: String::new(),
                        totals: UsageTotals::default(),
                    },
                )
            });
            if last > *last_seen {
                *last_seen = last;
                entry.provider = provider;
                entry.model = model;
            }
            add(&mut entry.totals, &totals);
        }
        result.by_session = sessions
            .into_values()
            .map(|(_, mut row)| {
                finalize(&mut row.totals);
                row
            })
            .collect();
    }
    Ok(result)
}

fn add(total: &mut UsageTotals, from: &UsageTotals) {
    total.requests += from.requests;
    total.input_tokens += from.input_tokens;
    total.output_tokens += from.output_tokens;
    total.cache_read_tokens += from.cache_read_tokens;
    total.cache_write_tokens += from.cache_write_tokens;
    total.cache_write_reported_requests += from.cache_write_reported_requests;
    if let Some(cost) = from.cost_micros {
        *total.cost_micros.get_or_insert(0) += cost;
    }
    total.priced_requests += from.priced_requests;
    total.estimated_cost_requests += from.estimated_cost_requests;
}

fn finalize(total: &mut UsageTotals) {
    let reads = total.cache_read_tokens as f64;
    let denominator = total.input_tokens as f64 + reads;
    total.cache_hit_ratio = if denominator > 0.0 {
        Some(reads / denominator)
    } else {
        None
    };
}

#[cfg(test)]
mod tests;
