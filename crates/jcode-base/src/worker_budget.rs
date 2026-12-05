//! The worker-budget ledger belongs to the daemon, not the session writer.
//! One transaction admits a call or records both sides of a delegation.
use anyhow::{Context, Result, ensure};
use chrono::Utc;
use jcode_session_types::SpawnLimits;
use jcode_session_types::budget::{BudgetDecision, BudgetDelta, BudgetRequest, BudgetUsage};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
struct Budget {
    limits: SpawnLimits,
    started_at: i64,
    usage: BudgetUsage,
    pending: Option<BudgetRequest>,
    denial: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Exhausted {
    resource: &'static str,
    used: u64,
    limit: u64,
    denial: Option<String>,
}

impl std::fmt::Display for Exhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "worker_budget_exhausted: {} {}/{}. Use swarm action=request_budget",
            self.resource, self.used, self.limit
        )?;
        if let Some(reason) = &self.denial {
            write!(f, ". Coordinator denied the last request: {reason}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Exhausted {}

fn open(create: bool) -> Result<Option<Connection>> {
    let path = crate::storage::jcode_dir()?.join("worker-budgets.sqlite3");
    if !create && !path.try_exists()? {
        return Ok(None);
    }
    let connection = Connection::open(path)?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    if create {
        initialize(&connection)?;
    }
    Ok(Some(connection))
}

fn initialize(db: &Connection) -> Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS worker_budgets (session TEXT PRIMARY KEY, state TEXT NOT NULL);
                      CREATE TABLE IF NOT EXISTS worker_budget_audit (sequence INTEGER PRIMARY KEY, session TEXT NOT NULL, request TEXT NOT NULL, decision TEXT, created_at INTEGER NOT NULL);")?;
    Ok(())
}

fn load(db: &Connection, worker: &str) -> Result<Option<Budget>> {
    let json = db
        .query_row(
            "SELECT state FROM worker_budgets WHERE session=?1",
            [worker],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    json.map(|s| serde_json::from_str(&s).context("invalid stored worker budget"))
        .transpose()
}

fn store(db: &Connection, worker: &str, budget: &Budget) -> Result<()> {
    db.execute(
        "UPDATE worker_budgets SET state=?2 WHERE session=?1",
        params![worker, serde_json::to_string(budget)?],
    )?;
    Ok(())
}

fn audit(
    db: &Connection,
    request: &BudgetRequest,
    decision: Option<&BudgetDecision>,
    now: i64,
) -> Result<()> {
    db.execute("INSERT INTO worker_budget_audit(session, request, decision, created_at) VALUES (?1, ?2, ?3, ?4)", params![request.worker, serde_json::to_string(request)?, decision.map(serde_json::to_string).transpose()?, now])?;
    Ok(())
}

fn register(db: &Connection, id: &str, limits: SpawnLimits, started_at: i64) -> Result<()> {
    let budget = Budget {
        limits,
        started_at,
        usage: BudgetUsage::default(),
        pending: None,
        denial: None,
    };
    db.execute(
        "INSERT OR IGNORE INTO worker_budgets(session, state) VALUES (?1, ?2)",
        params![id, serde_json::to_string(&budget)?],
    )?;
    Ok(())
}

pub fn register_worker(session: &crate::session::Session) -> Result<()> {
    if session.is_swarm_worker()
        && let Some(grant) = session.spawn_grant()
    {
        let db = open(true)?.context("worker budget ledger unavailable")?;
        if load(&db, session.id())?.is_some() {
            return Ok(());
        }
        register(
            &db,
            session.id(),
            grant.limits,
            session.created_at().timestamp(),
        )?;
    }
    Ok(())
}

pub fn effective_limits(worker: &str) -> Result<Option<SpawnLimits>> {
    let Some(db) = open(false)? else {
        return Ok(None);
    };
    Ok(load(&db, worker)?.map(|budget| budget.limits))
}

impl Budget {
    fn measurements(&self, now: i64) -> [(&'static str, u64, Option<u64>); 2] {
        let age = now.saturating_sub(self.started_at).max(0).unsigned_abs();
        [
            (
                "tool_calls",
                self.usage
                    .tool_calls
                    .saturating_add(self.usage.delegated.tool_calls),
                self.limits.tool_calls,
            ),
            (
                "runtime_secs",
                age.saturating_add(self.usage.delegated.runtime_secs),
                self.limits.runtime_secs,
            ),
        ]
    }

    fn remaining(&self, now: i64) -> BudgetDelta {
        let [(_, used_calls, calls), (_, used_secs, secs)] = self.measurements(now);
        BudgetDelta {
            tool_calls: calls.map_or(u64::MAX, |limit| limit.saturating_sub(used_calls)),
            runtime_secs: secs.map_or(u64::MAX, |limit| limit.saturating_sub(used_secs)),
        }
    }
}

/// True means this worker is governed by the native ledger, even if unlimited.
pub fn admit_tool(worker: &str, reporting: bool) -> Result<bool> {
    let Some(mut db) = open(false)? else {
        return Ok(false);
    };
    admit(&mut db, worker, reporting, Utc::now().timestamp())
}

fn admit(db: &mut Connection, worker: &str, reporting: bool, now: i64) -> Result<bool> {
    if load(db, worker)?.is_none() {
        return Ok(false);
    }
    if reporting {
        return Ok(true);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut budget = load(&tx, worker)?.context("worker budget disappeared")?;
    for (resource, used, limit) in budget.measurements(now) {
        if let Some(limit) = limit
            && used >= limit
        {
            return Err(Exhausted {
                resource,
                used,
                limit,
                denial: budget.denial,
            }
            .into());
        }
    }
    if budget.limits.tool_calls.is_some() {
        budget.usage.tool_calls += 1;
        store(&tx, worker, &budget)?;
    }
    tx.commit()?;
    Ok(true)
}

pub fn take_warning(worker: &str) -> Result<Option<String>> {
    let Some(mut db) = open(false)? else {
        return Ok(None);
    };
    warn(&mut db, worker, Utc::now().timestamp())
}

fn warn(db: &mut Connection, worker: &str, now: i64) -> Result<Option<String>> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut budget) = load(&tx, worker)? else {
        return Ok(None);
    };
    if budget.usage.warned {
        return Ok(None);
    }
    let measurements = budget.measurements(now);
    if !measurements
        .iter()
        .any(|(_, used, limit)| limit.is_some_and(|limit| *used >= limit - limit / 5))
    {
        return Ok(None);
    }
    budget.usage.warned = true;
    store(&tx, worker, &budget)?;
    tx.commit()?;
    let used = measurements
        .into_iter()
        .filter_map(|(resource, used, limit)| Some(format!("{resource}: {used}/{}", limit?)))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Some(format!(
        "<system-reminder>Worker budget nearing exhaustion ({used}). Use swarm action=request_budget with tool_calls and/or runtime_secs, reason, and remaining_work.</system-reminder>"
    )))
}

pub fn is_pending(request: &BudgetRequest) -> Result<bool> {
    let Some(db) = open(false)? else {
        return Ok(false);
    };
    Ok(load(&db, &request.worker)?
        .and_then(|budget| budget.pending)
        .is_some_and(|pending| pending.id == request.id))
}

pub fn pending_requests() -> Result<Vec<BudgetRequest>> {
    let Some(db) = open(false)? else {
        return Ok(Vec::new());
    };
    let mut statement = db.prepare("SELECT state FROM worker_budgets")?;
    let mut pending = Vec::new();
    for row in statement.query_map([], |row| row.get::<_, String>(0))? {
        if let Some(request) = serde_json::from_str::<Budget>(&row?)?.pending {
            pending.push(request);
        }
    }
    Ok(pending)
}

pub fn reroute(previous_id: &str, request: BudgetRequest) -> Result<Option<BudgetRequest>> {
    let mut db = open(false)?.context("worker budget ledger unavailable")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut budget) = load(&tx, &request.worker)? else {
        return Ok(None);
    };
    if budget
        .pending
        .as_ref()
        .is_none_or(|pending| pending.id != previous_id)
    {
        return Ok(None);
    }
    audit(&tx, &request, None, Utc::now().timestamp())?;
    budget.pending = Some(request.clone());
    store(&tx, &request.worker, &budget)?;
    tx.commit()?;
    Ok(Some(request))
}

pub fn submit(request: BudgetRequest) -> Result<BudgetRequest> {
    let mut db = open(false)?.context("worker budget ledger unavailable")?;
    submit_in(&mut db, request, Utc::now().timestamp())
}

fn submit_in(db: &mut Connection, mut request: BudgetRequest, now: i64) -> Result<BudgetRequest> {
    ensure!(
        request.worker != request.coordinator,
        "a worker cannot request budget from itself"
    );
    ensure!(
        request.extra != BudgetDelta::default() && request.extra.fits(BudgetDelta::MAX_EXTENSION),
        "extension must be positive and at most {} calls / {} seconds",
        BudgetDelta::MAX_EXTENSION.tool_calls,
        BudgetDelta::MAX_EXTENSION.runtime_secs
    );
    ensure!(
        [&request.reason, &request.remaining_work]
            .into_iter()
            .all(|s| !s.trim().is_empty() && s.len() <= 2000),
        "reason and remaining_work each require 1 to 2000 bytes"
    );
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut budget =
        load(&tx, &request.worker)?.context("only a budgeted worker can request an extension")?;
    if let Some(pending) = budget.pending.take() {
        ensure!(
            pending.extra == request.extra,
            "a budget request is already pending: {}",
            pending.id
        );
        if pending.coordinator == request.coordinator {
            return Ok(pending);
        }
        request = BudgetRequest {
            id: request.id,
            coordinator: request.coordinator,
            ..pending
        };
    }
    ensure!(
        request.extra.tool_calls == 0 || budget.limits.tool_calls.is_some(),
        "tool_calls is already unlimited"
    );
    ensure!(
        request.extra.runtime_secs == 0 || budget.limits.runtime_secs.is_some(),
        "runtime_secs is already unlimited"
    );
    audit(&tx, &request, None, now)?;
    budget.pending = Some(request.clone());
    store(&tx, &request.worker, &budget)?;
    tx.commit()?;
    Ok(request)
}

pub fn decide(
    worker: &str,
    actor: &str,
    request_id: Option<&str>,
    decision: &BudgetDecision,
) -> Result<BudgetRequest> {
    let mut db = open(false)?.context("worker budget ledger unavailable")?;
    decide_in(
        &mut db,
        worker,
        actor,
        request_id,
        decision,
        Utc::now().timestamp(),
    )
}

fn decide_in(
    db: &mut Connection,
    worker: &str,
    actor: &str,
    request_id: Option<&str>,
    decision: &BudgetDecision,
    now: i64,
) -> Result<BudgetRequest> {
    ensure!(worker != actor, "a worker cannot decide its own budget");
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut budget = load(&tx, worker)?.context("target worker has no budget")?;
    let pending = budget
        .pending
        .take()
        .context("target worker has no pending budget request")?;
    ensure!(
        pending.coordinator == actor,
        "only the coordinator receiving this request can decide it"
    );
    ensure!(
        request_id.is_none_or(|id| pending.id == id),
        "budget request has changed"
    );
    match decision {
        BudgetDecision::Grant { extra } => {
            ensure!(
                *extra != BudgetDelta::default() && extra.fits(pending.extra),
                "grant must be positive and within the requested extension"
            );
            if let Some(mut parent) = load(&tx, actor)? {
                ensure!(
                    extra.fits(parent.remaining(now)),
                    "grant exceeds the coordinator's remaining budget"
                );
                parent.usage.delegated.tool_calls = parent
                    .usage
                    .delegated
                    .tool_calls
                    .saturating_add(extra.tool_calls);
                parent.usage.delegated.runtime_secs = parent
                    .usage
                    .delegated
                    .runtime_secs
                    .saturating_add(extra.runtime_secs);
                store(&tx, actor, &parent)?;
            }
            extend(&mut budget.limits.tool_calls, extra.tool_calls)?;
            extend(&mut budget.limits.runtime_secs, extra.runtime_secs)?;
            budget.denial = None;
        }
        BudgetDecision::Deny { reason } => {
            ensure!(
                !reason.trim().is_empty() && reason.len() <= 2000,
                "denial reason requires 1 to 2000 bytes"
            );
            budget.denial = Some(reason.clone());
        }
    }
    audit(&tx, &pending, Some(decision), now)?;
    store(&tx, worker, &budget)?;
    tx.commit()?;
    Ok(pending)
}

fn extend(limit: &mut Option<u64>, extra: u64) -> Result<()> {
    if extra != 0 {
        *limit = Some(
            limit
                .and_then(|limit| limit.checked_add(extra))
                .context("invalid extension for this worker limit")?,
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "worker_budget_tests.rs"]
mod tests;
