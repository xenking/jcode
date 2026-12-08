use super::*;
use crate::request_usage::{RequestRecord, record_at};

const SPAWN: &str = "2026-12-07T13:00:00.000000000Z";
const FIRST: &str = "2026-12-07T13:00:01.000000000Z";
const NEXT: &str = "2026-12-07T13:00:02.000000000Z";
const END: &str = "2026-12-07T13:00:03.000000000Z";

fn worker(session_id: &str, socket: &str) -> Event {
    Event::Spawn(
        WorkerSpawn {
            session_id: session_id.into(),
            coordinator_session_id: "root".into(),
            model: "test-model".into(),
            effort: Some("high".into()),
            profile: Some("task".into()),
            isolation: WorkerIsolation::ReadOnly,
            daemon_socket: socket.into(),
        },
        None,
    )
}

fn request(session: &str, id: &str, prefix: Option<RequestPrefix>) -> Event {
    Event::Request(RequestContext {
        session_id: session.into(),
        request_id: id.into(),
        role: RequestRole::Worker,
        profile: Some("task".into()),
        prefix,
    })
}

#[test]
fn migrates_existing_ledger_without_changing_rows_or_old_query() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ledger.sqlite3");
    let existing = open(&path)?;
    existing.execute_batch("INSERT INTO requests VALUES
        ('old','legacy','2026-12-07T12:00:00Z','p','m','a',3,5,7,NULL,0);
        INSERT INTO request_stats VALUES ('old',2,13,1);
        INSERT INTO unknown_attempts VALUES ('legacy','2026-12-07T12:00:01Z','p','m','a','unknown',11);")?;
    drop(existing);
    let mut db = open_outcomes(&path)?;
    write_event(
        &mut db,
        request(
            "legacy",
            "new",
            Some(RequestPrefix {
                system_bytes: 12,
                tools: vec![],
            }),
        ),
        FIRST,
    )?;
    drop(db);
    let db = open_outcomes(&path)?;
    assert_eq!(
        db.query_row(
            "SELECT cached_input,uncached_input,output,cache_write,cost_micros,estimated_cost
        FROM requests JOIN request_stats USING(request_id) WHERE request_id='old'",
            [],
            |row| Ok((
                row.get::<_, u64>(0)?,
                row.get::<_, u64>(1)?,
                row.get::<_, u64>(2)?,
                row.get::<_, u64>(3)?,
                row.get::<_, u64>(4)?,
                row.get::<_, bool>(5)?
            ))
        )?,
        (3, 5, 7, 2, 13, true)
    );
    assert_eq!(
        db.query_row(
            "SELECT estimated_input_tokens FROM unknown_attempts",
            [],
            |row| row.get::<_, u64>(0)
        )?,
        11
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM session_first_prefix", [], |row| row
            .get::<_, usize>(
            0
        ))?,
        0
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM worker_outcomes", [], |row| row
            .get::<_, usize>(0))?,
        0
    );
    Ok(())
}

#[test]
fn stores_each_first_terminal_state_and_report_verdict() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = open_outcomes(&dir.path().join("ledger.sqlite3"))?;
    for (status, limit, report, stored, verdict) in [
        (
            "ready",
            None,
            "**PASS** verified",
            "completed",
            Some("PASS"),
        ),
        (
            "crashed",
            None,
            "ISSUES: failed to start",
            "failed",
            Some("ISSUES"),
        ),
        ("stopped", None, "before PASS", "stopped", None),
        (
            "failed",
            Some(SpawnLimitKind::Runtime),
            "BLOCKED | deadline",
            "timed_out",
            Some("BLOCKED"),
        ),
        (
            "completed",
            Some(SpawnLimitKind::Cost),
            "PASSED is not PASS",
            "budget_exhausted",
            None,
        ),
    ] {
        let terminal = TerminalState::from_swarm_status(status, limit).expect("terminal state");
        write_event(&mut db, worker(stored, "test.sock"), SPAWN)?;
        write_event(
            &mut db,
            Event::Finish(stored.into(), terminal, report_verdict(report)),
            END,
        )?;
        write_event(
            &mut db,
            Event::Finish(stored.into(), TerminalState::Stopped, None),
            END,
        )?;
        let recorded: (String, Option<String>, String) = db.query_row(
            "SELECT terminal_state,verdict,ended_at FROM worker_outcomes WHERE session_id=?1",
            [stored],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(
            recorded,
            (stored.into(), verdict.map(String::from), END.into())
        );
    }
    assert!(TerminalState::from_swarm_status("thinking", None).is_none());
    Ok(())
}

#[test]
fn same_socket_restart_closes_only_previous_process_workers() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = open_outcomes(&dir.path().join("ledger.sqlite3"))?;
    write_event(&mut db, worker("crashed", "primary.sock"), SPAWN)?;
    write_event(&mut db, worker("attached", "primary.sock"), SPAWN)?;
    write_event(&mut db, worker("untouched", "private.sock"), SPAWN)?;
    db.execute(
        "UPDATE worker_runs SET daemon_pid=0 WHERE session_id!='attached'",
        [],
    )?;
    write_event(
        &mut db,
        Event::Daemon("primary.sock".into(), std::process::id()),
        END,
    )?;
    assert_eq!(
        db.query_row(
            "SELECT session_id,terminal_state FROM worker_outcomes",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        )?,
        ("crashed".into(), "failed".into())
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM worker_outcomes", [], |r| r
            .get::<_, u64>(0))?,
        1
    );
    Ok(())
}

#[test]
fn keeps_only_first_prefix_and_joins_reported_usage_to_attempts() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ledger.sqlite3");
    let mut db = open_outcomes(&path)?;
    write_event(&mut db, worker("worker", "test.sock"), SPAWN)?;
    write_event(
        &mut db,
        request(
            "worker",
            "unsent-first",
            Some(RequestPrefix {
                system_bytes: 99,
                tools: vec![],
            }),
        ),
        FIRST,
    )?;
    write_event(&mut db, Event::Unsent("unsent-first".into()), FIRST)?;
    let eager = ToolDefinition::new("read", "UTF-8 🐈", serde_json::json!({"type":"object"}));
    let expected = serde_json::to_vec(&[&eager])?.len();
    write_event(
        &mut db,
        request(
            "worker",
            "first",
            Some(RequestPrefix {
                system_bytes: "🦀".len(),
                tools: vec![
                    eager,
                    ToolDefinition::new("lazy", "deferred", serde_json::Value::Null).deferred(),
                ],
            }),
        ),
        FIRST,
    )?;
    write_event(
        &mut db,
        request(
            "worker",
            "next",
            Some(RequestPrefix {
                system_bytes: 99,
                tools: vec![],
            }),
        ),
        NEXT,
    )?;
    write_event(&mut db, request("worker", "unsent", None), NEXT)?;
    write_event(&mut db, Event::Unsent("unsent".into()), NEXT)?;
    write_event(&mut db, Event::ToolCall("worker".into()), NEXT)?;
    write_event(&mut db, Event::ToolError("worker".into()), NEXT)?;
    write_event(
        &mut db,
        Event::Finish("worker".into(), TerminalState::Completed, None),
        END,
    )?;
    write_event(
        &mut db,
        request("worker", "followup", None),
        "2026-12-07T13:00:04.000000000Z",
    )?;
    record_at(
        &path,
        &RequestRecord {
            request_id: "first".into(),
            session_id: "worker".into(),
            provider: "test".into(),
            model: "test-model".into(),
            api_method: "test".into(),
            cached_input: 5,
            uncached_input: 7,
            cache_write: None,
            output: 11,
            cost_micros: Some(13),
            estimated_cost: true,
            miss_reason: None,
            missed_tokens: 0,
        },
    )?;
    let prefix = db.query_row(
        "SELECT request_id,system_bytes,tool_definition_bytes,eager_tool_count,deferred_tool_count
        FROM session_first_prefix",
        [],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, usize>(1)?,
                r.get::<_, usize>(2)?,
                r.get::<_, usize>(3)?,
                r.get::<_, usize>(4)?,
            ))
        },
    )?;
    assert_eq!(prefix, ("first".into(), 4, expected, 1, 1));
    let usage = db.query_row(
        "SELECT provider_requests,requests_with_usage,tool_calls,tool_errors,input_tokens,
        cached_input_tokens,output_tokens,api_equivalent_cost_micros FROM worker_outcomes",
        [],
        |r| {
            (0..8)
                .map(|i| r.get::<_, u64>(i))
                .collect::<rusqlite::Result<Vec<_>>>()
        },
    )?;
    assert_eq!(usage, [2, 1, 1, 1, 12, 5, 11, 13]);
    Ok(())
}
