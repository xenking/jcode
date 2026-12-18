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
use std::collections::HashMap;

pub mod exhaustion;
mod owner_grant;
mod pending;
mod provider_requests;
pub use owner_grant::{
    SpawnGrantState, extend_worker_budget, set_spawn_grant, spawn_grant_state, spawn_grant_states,
    worker_budget_meter,
};
use pending::Notice;
pub use pending::{
    BudgetPhase, BudgetStatus, PendingBudget, advance_notice, is_pending, pending_requests,
    status_for, submit,
};
pub use provider_requests::{ProviderRequest, reserve_provider_request};

pub const LEDGER_FILENAME: &str = concat!("worker-budgets", ".sqlite3");

/// The native ledger's record of a remote grant charged to a coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteCharge {
    /// The coordinator has no native ledger row, so nothing was charged.
    NotGoverned,
    /// This call added the grant to the coordinator's delegated usage.
    Charged,
    /// The same credit was already charged; nothing changed.
    AlreadyCharged,
}

#[derive(Debug, Serialize, Deserialize)]
struct Budget {
    limits: SpawnLimits,
    started_at: i64,
    usage: BudgetUsage,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    hits: Vec<exhaustion::LimitHit>,
    pending: Option<BudgetRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_baseline: Option<BudgetDelta>,
    #[serde(default)]
    notice: Notice,
    /// Only read to migrate a row written before `clock`: it froze wall time.
    #[serde(default, skip_serializing)]
    paused_since: Option<i64>,
    /// Active running time. See [`ActiveClock`].
    #[serde(default)]
    clock: Option<ActiveClock>,
    /// Adopted from a session that predates the ledger. Only its runtime is
    /// native, so its tool calls stay with the hook that governed them before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    runtime_only: bool,
    denial: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request_denial: Option<String>,
    /// A hosted federation request is pending; the runtime clock waits.
    #[serde(default)]
    runtime_paused: bool,
}

/// Time a worker spent working, as opposed to time that merely passed.
///
/// The clock advances only while a turn runs and no budget decision is
/// pending, and a persisted tick bounds what any gap can add. A daemon that was
/// down, a host that slept, and a turn waiting for a coordinator therefore
/// cost nothing beyond one tick, however long they lasted.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct ActiveClock {
    active_ms: u64,
    /// A turn is running. A daemon that exits leaves this set, so the next
    /// daemon clears it with [`reset_after_restart`].
    running: bool,
    /// The daemon image running that turn. Daemons on other sockets share this
    /// ledger, and a restart must not stop the clocks of a live one.
    #[serde(default)]
    owner: Option<ClockOwner>,
    /// The last moment `active_ms` was brought up to date.
    tick_ms: i64,
}

/// One image of a daemon process. A reload execs into the same pid, so the pid
/// alone cannot tell a turn of the previous image from one this image started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ClockOwner {
    pid: u32,
    image: u64,
}

impl ClockOwner {
    fn this_image() -> Self {
        static IMAGE: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| {
                    u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
                })
        });
        Self {
            pid: std::process::id(),
            image: *IMAGE,
        }
    }
}

/// The most one observation adds. Heartbeats arrive well inside this, so a
/// larger gap means the process was dead or the host asleep.
const MAX_TICK_MS: i64 = 30_000;
/// How often a running turn persists its tick.
pub const HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(10);

impl ActiveClock {
    fn idle_at(now_ms: i64, active_ms: u64) -> Self {
        Self {
            active_ms,
            running: false,
            owner: None,
            tick_ms: now_ms,
        }
    }

    fn accrue(&mut self, now_ms: i64, counting: bool) {
        if self.running && counting {
            let gap = now_ms.saturating_sub(self.tick_ms).clamp(0, MAX_TICK_MS);
            self.active_ms = self.active_ms.saturating_add(gap.unsigned_abs());
        }
        // An observation at a coarser clock must not move the tick back, or the
        // next one would count the same milliseconds again.
        self.tick_ms = self.tick_ms.max(now_ms);
    }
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
    let path = crate::storage::jcode_dir()?.join(LEDGER_FILENAME);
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
                      CREATE TABLE IF NOT EXISTS worker_budget_audit (sequence INTEGER PRIMARY KEY, session TEXT NOT NULL, request TEXT NOT NULL, decision TEXT, created_at INTEGER NOT NULL);
                      CREATE TABLE IF NOT EXISTS worker_budget_grants (session TEXT NOT NULL, grant_key TEXT NOT NULL, PRIMARY KEY (session, grant_key));
                      CREATE TABLE IF NOT EXISTS worker_budget_charges (credit TEXT PRIMARY KEY, coordinator TEXT NOT NULL, amount TEXT NOT NULL, state TEXT NOT NULL, created_at INTEGER NOT NULL);")?;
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

/// A worker whose turn is running from `started_at`, for tests that move `now`.
#[cfg(test)]
fn register_running(db: &Connection, id: &str, limits: SpawnLimits, started_at: i64) -> Result<()> {
    register(db, id, limits, started_at, started_at)?;
    let mut budget = load(db, id)?.context("registered worker")?;
    if let Some(clock) = budget.clock.as_mut() {
        clock.running = true;
    }
    store(db, id, &budget)
}

/// A worker's meter starts with the time it already spent since `started_at`.
fn register(
    db: &Connection,
    id: &str,
    limits: SpawnLimits,
    started_at: i64,
    now: i64,
) -> Result<()> {
    let spent_ms = now.saturating_sub(started_at).max(0).unsigned_abs() * 1000;
    let budget = Budget {
        limits,
        started_at,
        usage: BudgetUsage::default(),
        hits: Vec::new(),
        pending: None,
        pending_baseline: None,
        notice: Notice::default(),
        paused_since: None,
        clock: Some(ActiveClock::idle_at(now.saturating_mul(1000), spent_ms)),
        runtime_only: false,
        denial: None,
        request_denial: None,
        runtime_paused: false,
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
    let now = Utc::now().timestamp();
    register(&db, id, grant.limits, now, now)?;
    Ok(grant.persisted_policy())
}

pub fn effective_limits(worker: &str) -> Result<Option<SpawnLimits>> {
    let Some(db) = open(false)? else {
        return Ok(None);
    };
    Ok(load(&db, worker)?.map(|budget| budget.limits))
}

fn load_charge(db: &Connection, credit: &str) -> Result<Option<(String, BudgetDelta, String)>> {
    let row: Option<(String, String, String)> = db
        .query_row(
            "SELECT coordinator, amount, state FROM worker_budget_charges WHERE credit=?1",
            [credit],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    row.map(|(coordinator, amount, state)| {
        Ok((
            coordinator,
            serde_json::from_str(&amount).context("invalid stored remote credit charge")?,
            state,
        ))
    })
    .transpose()
}

fn release_charge_row(
    db: &Connection,
    credit: &str,
    coordinator: &str,
    amount: BudgetDelta,
) -> Result<()> {
    if let Some(mut parent) = load(db, coordinator)? {
        parent.usage.delegated.requests = parent
            .usage
            .delegated
            .requests
            .saturating_sub(amount.requests);
        parent.usage.delegated.tool_calls = parent
            .usage
            .delegated
            .tool_calls
            .saturating_sub(amount.tool_calls);
        parent.usage.delegated.runtime_secs = parent
            .usage
            .delegated
            .runtime_secs
            .saturating_sub(amount.runtime_secs);
        store(db, coordinator, &parent)?;
    }
    db.execute(
        "UPDATE worker_budget_charges SET state='released' WHERE credit=?1 AND state='charged'",
        [credit],
    )?;
    Ok(())
}

/// Charge a remote grant to its coordinator's native budget under the credit
/// id. The first call records the charge and adds it to `usage.delegated` in
/// one transaction; a replay with the same credit id changes nothing.
pub fn charge_remote_grant(
    coordinator: &str,
    credit: &str,
    extra: BudgetDelta,
) -> Result<RemoteCharge> {
    ensure!(
        extra != BudgetDelta::default(),
        "remote grant must be positive"
    );
    let Some(mut db) = open(false)? else {
        return Ok(RemoteCharge::NotGoverned);
    };
    initialize(&db)?;
    let now = Utc::now().timestamp();
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some((existing, amount, state)) = load_charge(&tx, credit)? {
        ensure!(
            existing == coordinator && amount == extra,
            "remote credit is already recorded with a different grant"
        );
        return match state.as_str() {
            "charged" => Ok(RemoteCharge::AlreadyCharged),
            "released" => anyhow::bail!("remote credit was already released"),
            _ => anyhow::bail!("remote credit state is invalid"),
        };
    }
    let Some(mut parent) = load(&tx, coordinator)? else {
        return Ok(RemoteCharge::NotGoverned);
    };
    if extra.requests > 0 {
        parent.restore_provider_requests(coordinator)?;
    }
    charge_delegated(&mut parent, extra, now)?;
    store(&tx, coordinator, &parent)?;
    tx.execute(
        "INSERT INTO worker_budget_charges(credit,coordinator,amount,state,created_at) VALUES(?1,?2,?3,'charged',?4)",
        params![credit, coordinator, serde_json::to_string(&extra)?, now],
    )?;
    tx.commit()?;
    Ok(RemoteCharge::Charged)
}

/// Return one remote charge under its credit id, exactly once.
pub fn release_remote_charge(credit: &str) -> Result<bool> {
    let Some(mut db) = open(false)? else {
        return Ok(false);
    };
    initialize(&db)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some((coordinator, amount, state)) = load_charge(&tx, credit)? else {
        return Ok(false);
    };
    if state != "charged" {
        return Ok(false);
    }
    release_charge_row(&tx, credit, &coordinator, amount)?;
    tx.commit()?;
    Ok(true)
}

/// Release charged rows whose credit id is not in `keep`: orphan charges
/// from a crash between the native charge and the federation commit, and
/// charges whose federation credit was released before use.
pub fn settle_remote_charges(keep: &[String]) -> Result<usize> {
    let Some(mut db) = open(false)? else {
        return Ok(0);
    };
    initialize(&db)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let rows = {
        let mut statement = tx.prepare(
            "SELECT credit, coordinator, amount FROM worker_budget_charges WHERE state='charged'",
        )?;
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    let mut released = 0;
    for (credit, coordinator, amount) in rows {
        if keep.iter().any(|id| id == &credit) {
            continue;
        }
        let amount: BudgetDelta = serde_json::from_str(&amount)?;
        release_charge_row(&tx, &credit, &coordinator, amount)?;
        released += 1;
    }
    tx.commit()?;
    Ok(released)
}

/// Apply a coordinator's runtime extension once per grant key. A replay of the
/// same answer, or a daemon restart between receiving and applying it, finds
/// the saved key and changes nothing.
pub fn apply_runtime_extension_once(session: &str, key: &str, extra_secs: u64) -> Result<bool> {
    let Some(mut db) = open(false)? else {
        return Ok(false);
    };
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS worker_budget_grants (session TEXT NOT NULL, grant_key TEXT NOT NULL, PRIMARY KEY (session, grant_key));",
    )?;
    let now = Utc::now().timestamp();
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO worker_budget_grants(session, grant_key) VALUES (?1, ?2)",
        params![session, key],
    )?;
    if inserted == 0 {
        return Ok(false);
    }
    if let Some(mut budget) = load(&tx, session)? {
        budget.settle(now);
        if extra_secs != 0
            && let Some(limit) = budget.limits.runtime_secs
        {
            let [_, (_, used, _)] = budget.measurements(now);
            budget.limits.runtime_secs = Some(
                limit
                    .max(used)
                    .checked_add(extra_secs)
                    .context("invalid extension for the runtime limit")?,
            );
        }
        budget.discard_obsolete_hits();
        budget.usage.warned = false;
        budget.denial = None;
        budget.request_denial = None;
        store(&tx, session, &budget)?;
    }
    tx.commit()?;
    Ok(true)
}

/// A worker's runtime measure at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeUse {
    pub used_secs: u64,
    /// None when the worker has no runtime limit.
    pub limit_secs: Option<u64>,
    /// A budget decision is pending, so the runtime does not advance.
    pub paused: bool,
    /// A turn is running and the runtime advances with it.
    pub running: bool,
}

impl Budget {
    fn counting(&self) -> bool {
        self.pending.is_none() && !self.runtime_paused
    }

    fn runtime_use(&self, now: i64) -> RuntimeUse {
        RuntimeUse {
            used_secs: self
                .active_secs(now)
                .saturating_add(self.usage.delegated.runtime_secs),
            limit_secs: self.limits.runtime_secs,
            paused: !self.counting(),
            running: self.clock_at(now).running,
        }
    }
}

/// Pause or resume the runtime clock for a hosted worker whose extension
/// request is pending. The time spent waiting for the coordinator does not
/// count against its runtime limit.
pub fn set_runtime_paused(session: &str, paused: bool) -> Result<()> {
    let Some(mut db) = open(false)? else {
        return Ok(());
    };
    let now = Utc::now().timestamp();
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut budget) = load(&tx, session)? else {
        return Ok(());
    };
    if budget.runtime_paused == paused {
        return Ok(());
    }
    budget.settle(now);
    budget.runtime_paused = paused;
    store(&tx, session, &budget)?;
    tx.commit()?;
    Ok(())
}

/// Give a session that predates the ledger a native runtime meter. It starts
/// with the time since `started_at`, which is all the old measure knew, up to
/// the limit.
/// Requests and tool calls stay with their older owners.
pub fn adopt_runtime(worker: &str, limit_secs: u64, started_at: i64) -> Result<()> {
    let db = open(true)?.context("worker budget ledger unavailable")?;
    let limits = SpawnLimits {
        runtime_secs: Some(limit_secs),
        ..SpawnLimits::default()
    };
    // Wall time since creation includes every hour the session sat idle or the
    // daemon was down. Never start past the limit, so an old worker can still
    // ask for more time instead of being refused for good.
    let now = Utc::now().timestamp();
    let started_at =
        started_at.max(now.saturating_sub(i64::try_from(limit_secs).unwrap_or(i64::MAX)));
    if load(&db, worker)?.is_some() {
        return Ok(());
    }
    register(&db, worker, limits, started_at, now)?;
    let mut budget = load(&db, worker)?.context("adopted worker budget disappeared")?;
    budget.runtime_only = true;
    store(&db, worker, &budget)
}

/// The worker's runtime, if the ledger governs it.
pub fn runtime_use(worker: &str) -> Result<Option<RuntimeUse>> {
    let Some(db) = open(false)? else {
        return Ok(None);
    };
    Ok(load(&db, worker)?.map(|budget| budget.runtime_use(Utc::now().timestamp())))
}

/// A turn of `worker` started: its runtime advances until [`end_active`].
pub fn begin_active(worker: &str) -> Result<Option<RuntimeUse>> {
    update_clock(worker, |clock| {
        clock.running = true;
        clock.owner = Some(ClockOwner::this_image());
    })
}

/// A turn of `worker` is still running. Persists the tick that bounds what a
/// kill or a sleep can cost, and reports the runtime so far.
pub fn heartbeat(worker: &str) -> Result<Option<RuntimeUse>> {
    update_clock(worker, |_| {})
}

pub fn end_active(worker: &str) -> Result<Option<RuntimeUse>> {
    update_clock(worker, |clock| {
        clock.running = false;
        clock.owner = None;
    })
}

fn update_clock(worker: &str, change: impl FnOnce(&mut ActiveClock)) -> Result<Option<RuntimeUse>> {
    let Some(mut db) = open(false)? else {
        return Ok(None);
    };
    update_clock_in(&mut db, worker, Utc::now().timestamp_millis(), change)
}

fn update_clock_in(
    db: &mut Connection,
    worker: &str,
    now_ms: i64,
    change: impl FnOnce(&mut ActiveClock),
) -> Result<Option<RuntimeUse>> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut budget) = load(&tx, worker)? else {
        return Ok(None);
    };
    let mut clock = budget.clock_at(now_ms.div_euclid(1000));
    clock.accrue(now_ms, budget.counting());
    change(&mut clock);
    budget.clock = Some(clock);
    let changed = budget.record_hits(now_ms.div_euclid(1000));
    store(&tx, worker, &budget)?;
    tx.commit()?;
    exhaustion::committed(changed);
    Ok(Some(budget.runtime_use(now_ms.div_euclid(1000))))
}

/// A new daemon starts with no turn running. The previous one may have died
/// mid-turn, so clear what it left set. The time since its last tick is
/// dropped, not counted: that is the bounded error a kill costs. A clock a turn
/// of this image started, or one owned by another daemon that is still alive on
/// another socket, is left running.
pub fn reset_after_restart() -> Result<usize> {
    let Some(mut db) = open(false)? else {
        return Ok(0);
    };
    reset_after_restart_in(
        &mut db,
        Utc::now().timestamp_millis(),
        ClockOwner::this_image(),
        crate::platform::is_process_running,
    )
}

fn reset_after_restart_in(
    db: &mut Connection,
    now_ms: i64,
    this_image: ClockOwner,
    is_alive: impl Fn(u32) -> bool,
) -> Result<usize> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let workers = {
        let mut statement = tx.prepare("SELECT session FROM worker_budgets")?;
        statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    let mut reset = 0;
    for worker in workers {
        let Some(mut budget) = load(&tx, &worker)? else {
            continue;
        };
        if let Some(clock) = budget.clock.as_mut()
            && clock.running
            && !clock.owner.is_some_and(|owner| {
                owner == this_image || (owner.pid != this_image.pid && is_alive(owner.pid))
            })
        {
            clock.running = false;
            clock.owner = None;
            clock.tick_ms = now_ms;
            store(&tx, &worker, &budget)?;
            reset += 1;
        }
    }
    tx.commit()?;
    Ok(reset)
}

impl Budget {
    /// The clock as of `now`. A row written before the clock existed derives
    /// it from the wall time it measured then.
    fn clock_at(&self, now: i64) -> ActiveClock {
        let now_ms = now.saturating_mul(1000);
        let mut clock = self.clock.unwrap_or_else(|| {
            let end = self.paused_since.unwrap_or(now);
            ActiveClock::idle_at(
                now_ms,
                end.saturating_sub(self.started_at).max(0).unsigned_abs() * 1000,
            )
        });
        clock.accrue(now_ms, self.counting());
        clock
    }

    fn active_secs(&self, now: i64) -> u64 {
        self.clock_at(now).active_ms / 1000
    }

    /// Bring the stored clock up to `now`. Call it before a change that
    /// starts or stops the pause, so the change is not back-dated.
    fn settle(&mut self, now: i64) {
        self.clock = Some(self.clock_at(now));
    }

    fn measurements(&self, now: i64) -> [(&'static str, u64, Option<u64>); 2] {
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
                self.active_secs(now)
                    .saturating_add(self.usage.delegated.runtime_secs),
                self.limits.runtime_secs,
            ),
        ]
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

/// How the native ledger governs one worker's tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolBudget {
    /// No ledger row: the legacy hook governs everything.
    Legacy,
    /// The ledger holds the worker's runtime only. Its tool calls stay with the
    /// hook that governed them, but the store itself is the ledger's to protect.
    RuntimeOnly,
    /// The ledger governs the worker, even if unlimited.
    Native,
}

impl ToolBudget {
    /// The budget store must not be reachable by the worker's tools.
    pub fn protects_store(self) -> bool {
        self != Self::Legacy
    }

    /// The retired per-worker tool-budget hook is redundant.
    pub fn owns_tool_calls(self) -> bool {
        self == Self::Native
    }
}

/// Admit one tool call. A worker with a ledger row is governed, even if unlimited.
pub fn admit_tool(worker: &str, reporting: bool) -> Result<ToolBudget> {
    let Some(mut db) = open(false)? else {
        return Ok(ToolBudget::Legacy);
    };
    admit(&mut db, worker, reporting, Utc::now().timestamp())
}

fn admit(db: &mut Connection, worker: &str, reporting: bool, now: i64) -> Result<ToolBudget> {
    let Some(governed) = load(db, worker)? else {
        return Ok(ToolBudget::Legacy);
    };
    let scope = if governed.runtime_only {
        ToolBudget::RuntimeOnly
    } else {
        ToolBudget::Native
    };
    if reporting {
        return Ok(scope);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut budget = load(&tx, worker)?.context("worker budget disappeared")?;
    for (resource, used, limit) in budget.measurements(now) {
        if let Some(limit) = limit
            && used >= limit
        {
            if budget.record_hits(now) {
                store(&tx, worker, &budget)?;
                tx.commit()?;
                exhaustion::committed(true);
            }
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
    let changed = budget.record_hits(now);
    store(&tx, worker, &budget)?;
    tx.commit()?;
    exhaustion::committed(changed);
    Ok(scope)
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
    // The wait for this decision ends here and does not count.
    budget.settle(now);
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
    match decision {
        BudgetDecision::Grant { extra } => {
            ensure!(
                *extra != BudgetDelta::default() && extra.fits(pending.extra),
                "grant must be positive and within the requested extension"
            );
            budget.apply_extension(*extra, now)?;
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
                charge_delegated(&mut parent, *extra, now)?;
                store(&tx, actor, &parent)?;
            }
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

/// The single rule for a grant against its coordinator's remaining native
/// budget. Local `decide_in` and remote grants both call this.
fn charge_delegated(parent: &mut Budget, extra: BudgetDelta, now: i64) -> Result<()> {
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
    Ok(())
}

impl Budget {
    fn apply_extension(&mut self, extra: BudgetDelta, now: i64) -> Result<()> {
        if extra.requests > 0 {
            self.extend_provider_requests(extra.requests)?;
        }
        extend(&mut self.limits.tool_calls, extra.tool_calls)?;
        if extra.runtime_secs != 0 {
            let [_, (_, used, _)] = self.measurements(now);
            self.limits.runtime_secs = self.limits.runtime_secs.map(|limit| limit.max(used));
        }
        extend(&mut self.limits.runtime_secs, extra.runtime_secs)?;
        self.discard_obsolete_hits();
        self.usage.warned = false;
        self.denial = None;
        Ok(())
    }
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
