use anyhow::Result;
use jcode_session_types::{AttemptIdentity, StoredTokenUsage};
use rusqlite::{Connection, OpenFlags};
use std::{collections::HashMap, path::Path, time::Duration};

struct Receipt {
    provider: String,
    model: String,
    cached: u64,
    uncached: u64,
    output: u64,
    micros: u64,
}

/// Optional read-only snapshot. An unavailable ledger must not block history.
#[derive(Default)]
pub struct ApiEquivalents(HashMap<String, Receipt>);

impl ApiEquivalents {
    pub fn for_session(session: &str) -> Self {
        match super::path().and_then(|path| Self::read(&path, session)) {
            Ok(prices) => prices,
            Err(error) => {
                crate::logging::debug(&format!("Request prices unavailable: {error}"));
                Self::default()
            }
        }
    }

    fn read(path: &Path, session: &str) -> Result<Self> {
        if !path.is_file() {
            return Ok(Self::default());
        }
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.busy_timeout(Duration::from_millis(25))?;
        let mut statement = db.prepare(
            "SELECT r.request_id, r.provider, r.model, r.cached_input, r.uncached_input,
                    r.output, s.cost_micros
             FROM requests r JOIN request_stats s ON s.request_id = r.request_id
             WHERE r.session_id = ?1 AND s.estimated_cost = 1 AND s.cost_micros IS NOT NULL
             ORDER BY r.rowid DESC LIMIT 16384",
        )?;
        let rows = statement.query_map([session], |row| {
            Ok((
                row.get(0)?,
                Receipt {
                    provider: row.get(1)?,
                    model: row.get(2)?,
                    cached: row.get(3)?,
                    uncached: row.get(4)?,
                    output: row.get(5)?,
                    micros: row.get(6)?,
                },
            ))
        })?;
        Ok(Self(rows.collect::<rusqlite::Result<_>>()?))
    }

    pub fn nanos(&self, id: &AttemptIdentity, usage: &StoredTokenUsage) -> Option<u64> {
        if usage.unpriced
            || usage.partial
            || usage.response_only
            || usage.metered_cost_nanos.is_some()
        {
            return None;
        }
        let row = self.0.get(id.request_id.as_deref()?)?;
        if row.provider != id.provider
            || row.model != id.model
            || row.output != usage.output_tokens
            || row.cached != usage.cache_read_input_tokens.unwrap_or(0)
            || row.uncached.checked_add(row.cached)? != usage.prompt_tokens?
        {
            return None;
        }
        row.micros.checked_mul(1_000)
    }
}
