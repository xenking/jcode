use super::*;
use jcode_session_types::budget::WorkerBudgetConfig;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum BudgetPhase {
    #[default]
    Requested,
    Reminded,
    Escalated,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Notice {
    phase: BudgetPhase,
    at: i64,
}

#[derive(Debug, Serialize)]
pub struct PendingBudget {
    pub request: BudgetRequest,
    #[serde(flatten)]
    pub meter: BudgetMeter,
    #[serde(skip)]
    notice: Notice,
}

impl PendingBudget {
    pub fn phase(&self) -> BudgetPhase {
        self.notice.phase
    }

    pub fn deadline(&self, config: WorkerBudgetConfig) -> i64 {
        let delay = match self.phase() {
            BudgetPhase::Requested => config.worker_budget_retry_secs,
            BudgetPhase::Reminded => config.worker_budget_escalate_secs,
            BudgetPhase::Escalated => config.worker_budget_timeout_secs,
        };
        self.notice.at.saturating_add(i64::from(delay.max(1)))
    }
}

fn snapshot(budget: &Budget, request: BudgetRequest, now: i64) -> PendingBudget {
    PendingBudget {
        request,
        meter: budget.meter(now),
        notice: budget.notice,
    }
}

pub fn is_pending(request: &BudgetRequest) -> Result<bool> {
    let Some(db) = open(false)? else {
        return Ok(false);
    };
    Ok(load(&db, &request.worker)?
        .and_then(|budget| budget.pending)
        .is_some_and(|pending| pending.id == request.id))
}

pub struct BudgetStatus {
    pub worker: String,
    pub meter: BudgetMeter,
    pub request: Option<BudgetRequest>,
}

pub fn status_for<'a>(ids: impl IntoIterator<Item = &'a str>) -> Result<Vec<BudgetStatus>> {
    let Some(db) = open(false)? else {
        return Ok(Vec::new());
    };
    let now = Utc::now().timestamp();
    let mut statuses = Vec::new();
    for id in ids {
        if let Some(budget) = load(&db, id)? {
            statuses.push(BudgetStatus {
                worker: id.to_owned(),
                meter: budget.meter(now),
                request: budget.pending,
            });
        }
    }
    Ok(statuses)
}

pub fn pending_requests() -> Result<Vec<PendingBudget>> {
    let Some(db) = open(false)? else {
        return Ok(Vec::new());
    };
    let now = Utc::now().timestamp();
    let mut statement = db.prepare(
        "SELECT state FROM worker_budgets WHERE json_type(state, '$.pending') = 'object'",
    )?;
    let mut requests = Vec::new();
    for row in statement.query_map([], |row| row.get::<_, String>(0))? {
        let mut budget: Budget = serde_json::from_str(&row?)?;
        if let Some(request) = budget.pending.take() {
            requests.push(snapshot(&budget, request, now));
        }
    }
    Ok(requests)
}

/// Advance only the notice still pending with this ID and phase. Reassignment
/// changes the ID so cards and model actions shown to the old decider are stale.
pub fn advance_notice(
    pending: &PendingBudget,
    phase: BudgetPhase,
    reassign: Option<(String, String)>,
) -> Result<Option<PendingBudget>> {
    let mut db = open(false)?.context("worker budget ledger unavailable")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut budget) = load(&tx, &pending.request.worker)? else {
        return Ok(None);
    };
    let Some(mut request) = budget.pending.take() else {
        return Ok(None);
    };
    if budget.notice != pending.notice || request.id != pending.request.id {
        return Ok(None);
    }
    let now = Utc::now().timestamp();
    if let Some((id, coordinator)) = reassign {
        request.id = id;
        request.coordinator = coordinator;
        audit(&tx, &request, None, now)?;
    }
    budget.notice = Notice { phase, at: now };
    budget.pending = Some(request.clone());
    store(&tx, &request.worker, &budget)?;
    tx.commit()?;
    Ok(Some(snapshot(&budget, request, now)))
}

pub struct Submission {
    pub pending: PendingBudget,
    pub replaced: Option<BudgetRequest>,
    pub notify: bool,
}

pub fn submit(request: BudgetRequest) -> Result<Submission> {
    let mut db = open(false)?.context("worker budget ledger unavailable")?;
    submit_in(&mut db, request, Utc::now().timestamp())
}

pub(super) fn submit_in(
    db: &mut Connection,
    mut request: BudgetRequest,
    now: i64,
) -> Result<Submission> {
    ensure!(
        request.worker != request.coordinator,
        "a worker cannot request budget from itself"
    );
    ensure!(
        request.extra != BudgetDelta::default() && request.extra.fits(BudgetDelta::MAX_EXTENSION),
        "extension must be positive and at most {} calls / {} seconds / {} provider requests",
        BudgetDelta::MAX_EXTENSION.tool_calls,
        BudgetDelta::MAX_EXTENSION.runtime_secs,
        BudgetDelta::MAX_EXTENSION.requests,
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
    ensure!(
        request.extra.requests == 0 || budget.limits.requests.is_some(),
        "requests is already unlimited",
    );
    ensure!(
        request.extra.tool_calls == 0 || budget.limits.tool_calls.is_some(),
        "tool_calls is already unlimited"
    );
    ensure!(
        request.extra.runtime_secs == 0 || budget.limits.runtime_secs.is_some(),
        "runtime_secs is already unlimited"
    );
    let replaced = budget.pending.take();
    if let Some(previous) = &replaced {
        if budget.notice.phase == BudgetPhase::Escalated {
            request.coordinator.clone_from(&previous.coordinator);
        }
        if previous.coordinator == request.coordinator
            && previous.extra == request.extra
            && previous.reason == request.reason
            && previous.remaining_work == request.remaining_work
        {
            return Ok(Submission {
                pending: snapshot(&budget, previous.clone(), now),
                replaced: None,
                notify: false,
            });
        }
    } else {
        budget.notice = Notice {
            phase: BudgetPhase::Requested,
            at: now,
        };
        // Waiting for the decision does not count against the runtime.
        budget.settle(now);
    }
    audit(&tx, &request, None, now)?;
    budget.pending = Some(request.clone());
    budget.pending_baseline = Some(budget.remaining(now));
    store(&tx, &request.worker, &budget)?;
    tx.commit()?;
    Ok(Submission {
        pending: snapshot(&budget, request, now),
        replaced,
        notify: true,
    })
}
