use super::*;

pub fn set_spawn_grant(
    session: &str,
    grant: SpawnGrantEdit,
    worker: Option<(SpawnLimits, i64)>,
) -> Result<()> {
    let mut db = open(true)?.context("worker budget ledger unavailable")?;
    set_in(&mut db, session, grant, worker)
}

fn set_in(
    db: &mut Connection,
    session: &str,
    grant: SpawnGrantEdit,
    worker: Option<(SpawnLimits, i64)>,
) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some((initial, started_at)) = worker {
        register(&tx, session, initial, started_at)?;
        let mut budget = load(&tx, session)?.context("worker budget ledger unavailable")?;
        budget.limits.tool_calls = grant.tool_calls;
        budget.limits.runtime_secs = grant.runtime_secs;
        store(&tx, session, &budget)?;
    }
    tx.execute_batch("CREATE TABLE IF NOT EXISTS owner_spawn_grants (session TEXT PRIMARY KEY, grant TEXT NOT NULL)")?;
    tx.execute(
        "INSERT OR REPLACE INTO owner_spawn_grants(session, grant) VALUES (?1, ?2)",
        params![session, serde_json::to_string(&grant)?],
    )?;
    tx.commit()?;
    Ok(())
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
        set_in(&mut db, "worker", edit.clone(), Some((initial, 5))).unwrap();
        edit.tool_calls = Some(25);
        set_in(&mut db, "worker", edit.clone(), Some((initial, 8))).unwrap();
        let budget = load(&db, "worker").unwrap().unwrap();
        assert_eq!(load_edit(&db, "worker").unwrap(), Some(edit.clone()));
        set_in(&mut db, "root", edit.clone(), None).unwrap();
        assert_eq!(load_edit(&db, "root").unwrap(), Some(edit));
        assert!(load(&db, "root").unwrap().is_none());
        assert_eq!(budget.started_at, 5);
        assert_eq!(budget.remaining(10).tool_calls, 16);
        assert_eq!(budget.remaining(10).runtime_secs, 595);
        assert_eq!(budget.limits.requests, Some(10));
    }
}
