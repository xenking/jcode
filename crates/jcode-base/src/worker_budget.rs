//! The worker-budget ledger belongs to the daemon, not the session writer.
//! One transaction admits a call or records both sides of a delegation.
use anyhow::{Context, Result, ensure};
use chrono::Utc;
use jcode_session_types::budget::{
    BudgetDecision, BudgetDelta, BudgetMeter, BudgetRequest, BudgetUsage,
};
use jcode_session_types::{SpawnGrant, SpawnGrantEdit, SpawnLimits};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

mod owner_grant;
mod pending;
mod provider_requests;
pub use owner_grant::{set_spawn_grant, spawn_grant_state};
use pending::Notice;
pub use pending::{
    BudgetPhase, BudgetStatus, PendingBudget, advance_notice, is_pending, pending_requests,
    status_for, submit,
};
pub use provider_requests::{ProviderRequest, reserve_provider_request};

pub(crate) fn targets_protected_files(tool: &str, input: &str) -> bool {
    if matches!(tool, "swarm" | "todo") {
        return false;
    }
    if input.contains("worker-budgets.sqlite3")
        || input.match_indices("worker-budget").any(|(offset, stem)| {
            let rest = &input[offset + stem.len()..];
            rest.starts_with(".json") || rest.starts_with("-state.json")
        })
    {
        return true;
    }
    matches!(tool, "edit" | "write" | "apply_patch")
        && ["hooks", "config.toml"].iter().any(|name| {
            input.contains(&format!(".jcode/{name}"))
                || crate::storage::jcode_dir()
                    .is_ok_and(|home| input.contains(&*home.join(name).to_string_lossy()))
        })
}

#[derive(Debug, Serialize, Deserialize)]
struct Budget {
    limits: SpawnLimits,
    started_at: i64,
    usage: BudgetUsage,
    pending: Option<BudgetRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_baseline: Option<BudgetDelta>,
    #[serde(default)]
    notice: Notice,
    #[serde(default)]
    paused_since: Option<i64>,
    denial: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request_denial: Option<String>,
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
            "worker_budget_exhausted: {} {}/{}. Use swarm action=request_budget with an amount, reason, and remaining_work",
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
        pending_baseline: None,
        notice: Notice::default(),
        paused_since: None,
        denial: None,
        request_denial: None,
    };
    db.execute(
        "INSERT OR IGNORE INTO worker_budgets(session, state) VALUES (?1, ?2)",
        params![id, serde_json::to_string(&budget)?],
    )?;
    Ok(())
}

pub fn register_spawn(id: &str, grant: Option<&SpawnGrant>) -> Result<Option<SpawnGrant>> {
    let Some(grant) = grant else { return Ok(None) };
    let db = open(true)?.context("worker budget ledger unavailable")?;
    register(&db, id, grant.limits, Utc::now().timestamp())?;
    Ok(grant.persisted_policy())
}

pub fn effective_limits(worker: &str) -> Result<Option<SpawnLimits>> {
    let Some(db) = open(false)? else {
        return Ok(None);
    };
    Ok(load(&db, worker)?.map(|budget| budget.limits))
}

impl Budget {
    fn measurements(&self, now: i64) -> [(&'static str, u64, Option<u64>); 2] {
        let age = self
            .paused_since
            .unwrap_or(now)
            .saturating_sub(self.started_at)
            .max(0)
            .unsigned_abs();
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

    fn resume(&mut self, now: i64) {
        if let Some(since) = self.paused_since.take() {
            self.started_at = self
                .started_at
                .saturating_add(now.saturating_sub(since).max(0));
        }
    }

    fn remaining(&self, now: i64) -> BudgetDelta {
        let [(_, used_calls, calls), (_, used_secs, secs)] = self.measurements(now);
        BudgetDelta {
            requests: self.limits.requests.map_or(u32::MAX, |limit| {
                limit.saturating_sub(self.used_provider_requests())
            }),
            tool_calls: calls.map_or(u64::MAX, |limit| limit.saturating_sub(used_calls)),
            runtime_secs: secs.map_or(u64::MAX, |limit| limit.saturating_sub(used_secs)),
        }
    }

    fn meter(&self, now: i64) -> BudgetMeter {
        let [
            (_, tool_calls, tool_call_limit),
            (_, runtime_secs, runtime_secs_limit),
        ] = self.measurements(now);
        BudgetMeter {
            usage: BudgetDelta {
                requests: self.used_provider_requests(),
                tool_calls,
                runtime_secs,
            },
            tool_call_limit,
            runtime_secs_limit,
            request_limit: self.limits.requests,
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
    budget.usage.tool_calls = budget.usage.tool_calls.saturating_add(1);
    store(&tx, worker, &budget)?;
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

pub fn decide(
    worker: &str,
    actor: &str,
    request_id: &str,
    decision: &BudgetDecision,
) -> Result<BudgetRequest> {
    let mut db = open(false)?.context("worker budget ledger unavailable")?;
    if matches!(decision, BudgetDecision::Grant { extra } if extra.requests > 0)
        && load(&db, actor)?.is_none()
    {
        provider_requests::ensure_unmetered_coordinator(actor)?;
    }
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
    request_id: &str,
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
    ensure!(pending.id == request_id, "budget request has changed");
    budget.pending_baseline = None;
    budget.resume(now);
    match decision {
        BudgetDecision::Grant { extra } => {
            ensure!(
                *extra != BudgetDelta::default() && extra.fits(pending.extra),
                "grant must be positive and within the requested extension"
            );
            if extra.requests > 0 {
                budget.extend_provider_requests(extra.requests)?;
            }
            if let Some(mut parent) = load(&tx, actor)? {
                if extra.requests > 0 {
                    parent.restore_provider_requests(actor)?;
                    ensure!(
                        parent
                            .limits
                            .requests
                            .is_none_or(|limit| budget.limits.requests <= Some(limit)),
                        "target provider request limit would exceed the coordinator's grant"
                    );
                }
                ensure!(
                    extra.fits(parent.remaining(now)),
                    "grant exceeds the coordinator's remaining budget"
                );
                parent.usage.delegated.requests = parent
                    .usage
                    .delegated
                    .requests
                    .saturating_add(extra.requests);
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
            if extra.runtime_secs != 0 {
                let [_, (_, used, _)] = budget.measurements(now);
                budget.limits.runtime_secs =
                    budget.limits.runtime_secs.map(|limit| limit.max(used));
            }
            extend(&mut budget.limits.runtime_secs, extra.runtime_secs)?;
            budget.usage.warned = false;
            budget.denial = None;
        }
        BudgetDecision::Deny { reason } => {
            ensure!(
                !reason.trim().is_empty() && reason.len() <= 2000,
                "denial reason requires 1 to 2000 bytes"
            );
            budget.denial = Some(reason.clone());
            if pending.extra.requests > 0 {
                budget.request_denial = Some(reason.clone());
            }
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
