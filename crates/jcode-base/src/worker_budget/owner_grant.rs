use super::*;

pub fn worker_budget_meter(session: &str) -> Result<Option<BudgetMeter>> {
    let Some(db) = open(false)? else {
        return Ok(None);
    };
    let Some(mut budget) = load(&db, session)? else {
        return Ok(None);
    };
    budget.restore_provider_requests(session)?;
    Ok(Some(budget.owner_meter(session, Utc::now().timestamp())))
}

/// An authenticated owner supplies new budget directly, not as a model grant
/// from another worker. Spawn rights, policy ceilings and counters are untouched.
pub fn extend_worker_budget(
    session: &str,
    extra: BudgetDelta,
) -> Result<(BudgetMeter, Option<BudgetRequest>)> {
    let mut db = open(false)?.context("session has no worker budget")?;
    extend_in(&mut db, session, extra, Utc::now().timestamp())
}

fn extend_in(
    db: &mut Connection,
    session: &str,
    extra: BudgetDelta,
    now: i64,
) -> Result<(BudgetMeter, Option<BudgetRequest>)> {
    const MAX_EXTENSION: BudgetDelta = BudgetDelta {
        tool_calls: 10_000,
        runtime_secs: 86_400,
        requests: 1_000,
    };
    ensure!(
        extra != BudgetDelta::default() && extra.fits(MAX_EXTENSION),
        "extension needs a positive amount within 10000 tool calls, 86400 seconds and 1000 provider requests"
    );
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut budget = load(&tx, session)?.context("session has no worker budget")?;
    budget.restore_provider_requests(session)?;
    budget.settle(now);
    budget.remember_pending_baseline(now);
    budget.apply_extension(extra, now)?;
    let resolved = budget.settle_funded_request(&tx, now)?;
    store(&tx, session, &budget)?;
    tx.commit()?;
    Ok((budget.owner_meter(session, now), resolved))
}

pub fn set_spawn_grant(
    session: &str,
    grant: SpawnGrantEdit,
    worker: Option<(SpawnLimits, i64)>,
) -> Result<Option<BudgetRequest>> {
    let mut db = open(true)?.context("worker budget ledger unavailable")?;
    set_in(&mut db, session, grant, worker, Utc::now().timestamp())
}

fn set_in(
    db: &mut Connection,
    session: &str,
    grant: SpawnGrantEdit,
    worker: Option<(SpawnLimits, i64)>,
    now: i64,
) -> Result<Option<BudgetRequest>> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut resolved = None;
    if let Some((initial, started_at)) = worker {
        register(&tx, session, initial, started_at, now)?;
        let mut budget = load(&tx, session)?.context("worker budget ledger unavailable")?;
        // The wait for a pending decision ends with this edit and does not count.
        budget.settle(now);
        budget.remember_pending_baseline(now);
        budget.limits.tool_calls = grant.tool_calls;
        budget.limits.runtime_secs = grant.runtime_secs;
        budget.discard_obsolete_hits();
        resolved = budget.settle_funded_request(&tx, now)?;
        store(&tx, session, &budget)?;
    }
    tx.execute_batch("CREATE TABLE IF NOT EXISTS owner_spawn_grants (session TEXT PRIMARY KEY, grant TEXT NOT NULL)")?;
    tx.execute(
        "INSERT OR REPLACE INTO owner_spawn_grants(session, grant) VALUES (?1, ?2)",
        params![session, serde_json::to_string(&grant)?],
    )?;
    tx.commit()?;
    Ok(resolved)
}

impl Budget {
    fn owner_meter(&self, session: &str, now: i64) -> BudgetMeter {
        let mut meter = self.meter(now);
        if meter.request_limit.is_none()
            && let Ok(saved) = crate::session::Session::load_startup_stub(session)
        {
            let used = u32::try_from(saved.spawn_usage().requests).unwrap_or(u32::MAX);
            meter.usage.requests = used.saturating_add(self.usage.delegated.requests);
        }
        meter
    }

    fn remember_pending_baseline(&mut self, now: i64) {
        if self.pending.is_some() && self.pending_baseline.is_none() {
            self.pending_baseline = Some(self.remaining(now));
        }
    }

    fn settle_funded_request(
        &mut self,
        db: &Connection,
        now: i64,
    ) -> Result<Option<BudgetRequest>> {
        let Some(before) = self.pending_baseline else {
            return Ok(None);
        };
        let after = self.remaining(now);
        let added = BudgetDelta {
            requests: after.requests.saturating_sub(before.requests),
            tool_calls: after.tool_calls.saturating_sub(before.tool_calls),
            runtime_secs: after.runtime_secs.saturating_sub(before.runtime_secs),
        };
        if !self
            .pending
            .as_ref()
            .is_some_and(|request| request.extra.fits(added))
        {
            return Ok(None);
        }
        let request = self
            .pending
            .take()
            .context("pending budget request disappeared")?;
        self.pending_baseline = None;
        self.usage.warned = false;
        self.denial = None;
        let outcome = BudgetDecision::Grant {
            extra: request.extra,
        };
        audit(db, &request, Some(&outcome), now)?;
        Ok(Some(request))
    }
}

pub type SpawnGrantState = (Option<SpawnGrantEdit>, Option<SpawnLimits>);

pub fn spawn_grant_state(session: &str) -> Result<SpawnGrantState> {
    spawn_grant_states([session])?
        .remove(session)
        .context("missing spawn grant state")?
}

/// Live grant state of many sessions from one connection and transaction.
/// The outer error is a ledger failure; a bad row only fails its own session.
pub fn spawn_grant_states<'a>(
    sessions: impl IntoIterator<Item = &'a str>,
) -> Result<HashMap<String, Result<SpawnGrantState>>> {
    let sessions = sessions.into_iter();
    let Some(mut db) = open(false)? else {
        return Ok(sessions.map(|s| (s.to_owned(), Ok((None, None)))).collect());
    };
    let tx = db.transaction()?;
    Ok(sessions
        .map(|session| {
            let state = load_edit(&tx, session)
                .and_then(|grant| Ok((grant, load(&tx, session)?.map(|budget| budget.limits))));
            (session.to_owned(), state)
        })
        .collect())
}

fn load_edit(db: &Connection, session: &str) -> Result<Option<SpawnGrantEdit>> {
    let exists: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type='table' AND name='owner_spawn_grants')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let json: Option<String> = db
        .query_row(
            "SELECT grant FROM owner_spawn_grants WHERE session=?1",
            [session],
            |row| row.get(0),
        )
        .optional()?;
    json.map(|json| serde_json::from_str(&json).context("invalid saved owner spawn grant"))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jcode_session_types::SpawnRights;

    #[test]
    fn owner_extension_is_bounded_and_atomic_across_metered_dimensions() {
        let mut db = Connection::open_in_memory().unwrap();
        initialize(&db).unwrap();
        let limits = SpawnLimits {
            requests: Some(2),
            runtime_secs: Some(10),
            ..Default::default()
        };
        register_running(&db, "worker", limits, 5).unwrap();
        let mut budget = load(&db, "worker").unwrap().unwrap();
        budget.usage.requests = Some(2);
        store(&db, "worker", &budget).unwrap();

        for extra in [
            BudgetDelta::default(),
            BudgetDelta {
                requests: 1_001,
                ..Default::default()
            },
            BudgetDelta {
                requests: 1,
                tool_calls: 1,
                ..Default::default()
            },
        ] {
            assert!(extend_in(&mut db, "worker", extra, 15).is_err());
            assert_eq!(load(&db, "worker").unwrap().unwrap().limits, limits);
        }

        let extra = BudgetDelta {
            requests: 1,
            runtime_secs: 30,
            ..Default::default()
        };
        let (meter, resolved) = extend_in(&mut db, "worker", extra, 15).unwrap();
        assert!(resolved.is_none());
        assert_eq!(meter.request_limit, Some(3));
        assert_eq!(meter.usage.requests, 2);
        assert_eq!(meter.runtime_secs_limit, Some(40));
        assert_eq!(meter.usage.runtime_secs, 10);
        assert_eq!(
            provider_requests::reserve_in(&mut db, "worker", 0).unwrap(),
            ProviderRequest::Allowed
        );
        assert_eq!(
            provider_requests::reserve_in(&mut db, "worker", 0).unwrap(),
            ProviderRequest::Exhausted { used: 3, limit: 3 }
        );
        assert!(load_edit(&db, "worker").unwrap().is_none());
    }

    #[test]
    fn owner_edit_settles_a_fully_funded_pending_request() {
        let mut db = Connection::open_in_memory().unwrap();
        initialize(&db).unwrap();
        let limits = SpawnLimits {
            tool_calls: Some(10),
            runtime_secs: Some(10),
            ..Default::default()
        };
        register_running(&db, "worker", limits, 5).unwrap();
        let request = BudgetRequest {
            id: "request".into(),
            worker: "worker".into(),
            coordinator: "root".into(),
            extra: BudgetDelta {
                tool_calls: 5,
                runtime_secs: 30,
                requests: 0,
            },
            reason: "need time".into(),
            remaining_work: "verify".into(),
        };
        let mut budget = load(&db, "worker").unwrap().unwrap();
        budget.usage.tool_calls = 10;
        store(&db, "worker", &budget).unwrap();
        pending::submit_in(&mut db, request.clone(), 15).unwrap();
        let mut edit = SpawnGrantEdit {
            rights: SpawnRights {
                depth: 0,
                max_agents: 0,
                models: vec![],
                profiles: vec![],
            },
            tool_calls: Some(15),
            runtime_secs: Some(10),
        };
        assert_eq!(
            set_in(&mut db, "worker", edit.clone(), Some((limits, 5)), 20).unwrap(),
            None
        );
        let unchanged = load(&db, "worker").unwrap().unwrap();
        assert_eq!(unchanged.pending.as_ref(), Some(&request));

        assert_eq!(unchanged.remaining(20).tool_calls, 5);
        edit.runtime_secs = Some(40);
        assert_eq!(
            set_in(&mut db, "worker", edit, Some((limits, 5)), 30).unwrap(),
            Some(request)
        );
        let resumed = load(&db, "worker").unwrap().unwrap();
        assert!(resumed.pending.is_none());
        assert_eq!(resumed.remaining(30).runtime_secs, 30);
        assert_eq!(resumed.remaining(30).tool_calls, 5);
    }

    #[test]
    fn owner_edit_preserves_usage_and_noneditable_limits() {
        let mut db = Connection::open_in_memory().unwrap();
        initialize(&db).unwrap();
        let initial = SpawnLimits {
            requests: Some(10),
            tool_calls: Some(80),
            ..Default::default()
        };
        register_running(&db, "worker", initial, 5).unwrap();
        let mut budget = load(&db, "worker").unwrap().unwrap();
        budget.usage.tool_calls = 9;
        store(&db, "worker", &budget).unwrap();
        let mut edit = SpawnGrantEdit {
            rights: SpawnRights {
                depth: 1,
                max_agents: 2,
                models: vec![],
                profiles: vec![],
            },
            tool_calls: Some(15),
            runtime_secs: Some(600),
        };
        set_in(&mut db, "worker", edit.clone(), Some((initial, 5)), 10).unwrap();
        edit.tool_calls = Some(25);
        set_in(&mut db, "worker", edit.clone(), Some((initial, 8)), 10).unwrap();
        let budget = load(&db, "worker").unwrap().unwrap();
        assert_eq!(load_edit(&db, "worker").unwrap(), Some(edit.clone()));
        set_in(&mut db, "root", edit.clone(), None, 10).unwrap();
        assert_eq!(load_edit(&db, "root").unwrap(), Some(edit));
        assert!(load(&db, "root").unwrap().is_none());
        assert_eq!(budget.started_at, 5);
        assert_eq!(budget.remaining(10).tool_calls, 16);
        assert_eq!(budget.remaining(10).runtime_secs, 595);
        assert_eq!(budget.limits.requests, Some(10));
    }
}
