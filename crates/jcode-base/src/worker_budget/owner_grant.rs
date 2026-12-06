use super::*;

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
        register(&tx, session, initial, started_at)?;
        let mut budget = load(&tx, session)?.context("worker budget ledger unavailable")?;
        if budget.pending.is_some() && budget.pending_baseline.is_none() {
            budget.pending_baseline = Some(budget.remaining(now));
        }
        budget.limits.tool_calls = grant.tool_calls;
        budget.limits.runtime_secs = grant.runtime_secs;
        if let Some(before) = budget.pending_baseline {
            let after = budget.remaining(now);
            let added = BudgetDelta {
                requests: 0,
                tool_calls: after.tool_calls.saturating_sub(before.tool_calls),
                runtime_secs: after.runtime_secs.saturating_sub(before.runtime_secs),
            };
            if budget
                .pending
                .as_ref()
                .is_some_and(|request| request.extra.fits(added))
                && let Some(request) = budget.pending.take()
            {
                budget.pending_baseline = None;
                budget.resume(now);
                budget.usage.warned = false;
                budget.denial = None;
                let outcome = BudgetDecision::Grant {
                    extra: request.extra,
                };
                audit(&tx, &request, Some(&outcome), now)?;
                resolved = Some(request);
            }
        }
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

pub fn spawn_grant_state(session: &str) -> Result<(Option<SpawnGrantEdit>, Option<SpawnLimits>)> {
    let Some(mut db) = open(false)? else {
        return Ok((None, None));
    };
    let tx = db.transaction()?;
    let grant = load_edit(&tx, session)?;
    let limits = load(&tx, session)?.map(|budget| budget.limits);
    Ok((grant, limits))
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
    fn owner_edit_settles_a_fully_funded_pending_request() {
        let mut db = Connection::open_in_memory().unwrap();
        initialize(&db).unwrap();
        let limits = SpawnLimits {
            tool_calls: Some(10),
            runtime_secs: Some(10),
            ..Default::default()
        };
        register(&db, "worker", limits, 5).unwrap();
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
        assert_eq!(unchanged.paused_since, Some(15));

        assert_eq!(unchanged.remaining(20).tool_calls, 5);
        edit.runtime_secs = Some(40);
        assert_eq!(
            set_in(&mut db, "worker", edit, Some((limits, 5)), 30).unwrap(),
            Some(request)
        );
        let resumed = load(&db, "worker").unwrap().unwrap();
        assert!(resumed.pending.is_none());
        assert_eq!(resumed.paused_since, None);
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
        register(&db, "worker", initial, 5).unwrap();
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
