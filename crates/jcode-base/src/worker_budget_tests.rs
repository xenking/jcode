use super::pending::submit_in;
use super::provider_requests::reserve_in;
use super::*;

fn db() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    initialize(&db).unwrap();
    db
}

fn delta(tool_calls: u64, runtime_secs: u64) -> BudgetDelta {
    BudgetDelta {
        tool_calls,
        runtime_secs,
        ..Default::default()
    }
}

fn request(worker: &str, coordinator: &str, extra: BudgetDelta) -> BudgetRequest {
    BudgetRequest {
        id: format!("request-{worker}"),
        worker: worker.into(),
        coordinator: coordinator.into(),
        extra,
        reason: "One check remains".into(),
        remaining_work: "Run it and report the result".into(),
    }
}

fn calls(tool_calls: u64) -> SpawnLimits {
    SpawnLimits {
        tool_calls: Some(tool_calls),
        ..Default::default()
    }
}

fn requests(limit: u32) -> SpawnLimits {
    SpawnLimits {
        requests: Some(limit),
        ..Default::default()
    }
}

fn more_requests(requests: u32) -> BudgetDelta {
    BudgetDelta {
        requests,
        ..Default::default()
    }
}

#[test]
fn requests_resume_only_after_a_grant_and_stay_granted_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite3");
    let mut db = Connection::open(&path).unwrap();
    initialize(&db).unwrap();
    register_running(&db, "worker", requests(1), 0).unwrap();
    assert_eq!(
        reserve_in(&mut db, "worker", 0).unwrap(),
        ProviderRequest::Allowed
    );
    assert_eq!(
        reserve_in(&mut db, "worker", 1).unwrap(),
        ProviderRequest::Exhausted { used: 1, limit: 1 }
    );
    let extra = more_requests(1);
    let extension = request("worker", "root", extra);
    submit_in(&mut db, extension.clone(), 1).unwrap();
    assert_eq!(
        reserve_in(&mut db, "worker", 1).unwrap(),
        ProviderRequest::Pending
    );
    decide_in(
        &mut db,
        "worker",
        "root",
        &extension.id,
        &BudgetDecision::Grant { extra },
        2,
    )
    .unwrap();
    drop(db);
    let mut db = Connection::open(&path).unwrap();
    assert_eq!(
        reserve_in(&mut db, "worker", 1).unwrap(),
        ProviderRequest::Allowed
    );
    assert_eq!(
        reserve_in(&mut db, "worker", 2).unwrap(),
        ProviderRequest::Exhausted { used: 2, limit: 2 }
    );
}

#[test]
fn denied_requests_do_not_dispatch_or_request_again() {
    let mut db = db();
    register_running(&db, "worker", requests(1), 0).unwrap();
    // A worker already at its limit before upgrading still needs a grant.
    assert_eq!(
        reserve_in(&mut db, "worker", 1).unwrap(),
        ProviderRequest::Exhausted { used: 1, limit: 1 }
    );
    let extension = request("worker", "root", more_requests(1));
    submit_in(&mut db, extension.clone(), 1).unwrap();
    let reason = "No more provider calls".to_string();
    decide_in(
        &mut db,
        "worker",
        "root",
        &extension.id,
        &BudgetDecision::Deny {
            reason: reason.clone(),
        },
        2,
    )
    .unwrap();
    for _ in 0..2 {
        assert_eq!(
            reserve_in(&mut db, "worker", 1).unwrap(),
            ProviderRequest::Denied(reason.clone())
        );
    }
}

#[test]
fn a_coordinator_cannot_widen_its_request_ceiling_or_spend_delegated_requests() {
    let mut db = db();
    register_running(&db, "parent", requests(2), 0).unwrap();
    assert_eq!(
        reserve_in(&mut db, "parent", 0).unwrap(),
        ProviderRequest::Allowed
    );
    let extra = more_requests(1);
    let grant = BudgetDecision::Grant { extra };
    for (child, cap) in [("at-ceiling", 2), ("first", 1), ("second", 1)] {
        register_running(&db, child, requests(cap), 0).unwrap();
        submit_in(&mut db, request(child, "parent", extra), 1).unwrap();
    }
    assert!(
        decide_in(
            &mut db,
            "at-ceiling",
            "parent",
            "request-at-ceiling",
            &grant,
            2
        )
        .unwrap_err()
        .to_string()
        .contains("exceed the coordinator's grant")
    );
    decide_in(&mut db, "first", "parent", "request-first", &grant, 2).unwrap();
    assert!(
        decide_in(&mut db, "second", "parent", "request-second", &grant, 2)
            .unwrap_err()
            .to_string()
            .contains("remaining budget")
    );
    assert_eq!(
        reserve_in(&mut db, "parent", 1).unwrap(),
        ProviderRequest::Exhausted { used: 2, limit: 2 }
    );
}

#[test]
fn warn_once_at_eighty_percent_and_refuse_the_first_extra_call() {
    let mut db = db();
    register_running(&db, "worker", calls(5), 0).unwrap();
    for _ in 0..3 {
        assert!(admit(&mut db, "worker", false, 0).unwrap().protects_store());
    }
    assert_eq!(warn(&mut db, "worker", 0).unwrap(), None);
    admit(&mut db, "worker", false, 0).unwrap();
    let warning = warn(&mut db, "worker", 0).unwrap().unwrap();
    assert!(warning.contains("tool_calls: 4/5") && warning.contains("request_budget"));
    assert_eq!(warn(&mut db, "worker", 0).unwrap(), None);
    admit(&mut db, "worker", false, 0).unwrap();
    let error = admit(&mut db, "worker", false, 0).unwrap_err();
    assert!(error.is::<Exhausted>());
    assert!(error.to_string().contains("5/5"));
    assert!(admit(&mut db, "worker", true, 0).unwrap().protects_store());

    submit_in(&mut db, request("worker", "root", delta(5, 0)), 1).unwrap();
    decide_in(
        &mut db,
        "worker",
        "root",
        "request-worker",
        &BudgetDecision::Grant { extra: delta(5, 0) },
        2,
    )
    .unwrap();
    assert_eq!(warn(&mut db, "worker", 2).unwrap(), None);
    for _ in 0..3 {
        admit(&mut db, "worker", false, 2).unwrap();
    }
    assert!(
        warn(&mut db, "worker", 2)
            .unwrap()
            .unwrap()
            .contains("8/10")
    );
}

#[test]
fn denial_remains_blocked_and_one_approved_extension_reopens_immediately() {
    let mut db = db();
    register_running(&db, "worker", calls(1), 0).unwrap();
    admit(&mut db, "worker", false, 0).unwrap();
    let requested = request("worker", "root", delta(1, 0));
    submit_in(&mut db, requested.clone(), 1).unwrap();
    for actor in ["worker", "sibling"] {
        assert!(
            decide_in(
                &mut db,
                "worker",
                actor,
                &requested.id,
                &BudgetDecision::Grant { extra: delta(1, 0) },
                2
            )
            .is_err()
        );
    }
    decide_in(
        &mut db,
        "worker",
        "root",
        &requested.id,
        &BudgetDecision::Deny {
            reason: "Time to report".into(),
        },
        3,
    )
    .unwrap();
    assert!(
        admit(&mut db, "worker", false, 4)
            .unwrap_err()
            .to_string()
            .contains("Time to report")
    );
    submit_in(
        &mut db,
        BudgetRequest {
            id: "second-request".into(),
            ..requested
        },
        5,
    )
    .unwrap();
    let grant = BudgetDecision::Grant { extra: delta(1, 0) };
    assert!(decide_in(&mut db, "worker", "root", "request-worker", &grant, 6).is_err());
    decide_in(&mut db, "worker", "root", "second-request", &grant, 6).unwrap();
    assert!(decide_in(&mut db, "worker", "root", "second-request", &grant, 6).is_err());
    assert!(admit(&mut db, "worker", false, 7).unwrap().protects_store());
    assert!(
        admit(&mut db, "worker", false, 8)
            .unwrap_err()
            .to_string()
            .contains("2/2")
    );
}

#[test]
fn nested_extensions_debit_the_parents_remaining_budget_across_children() {
    let mut db = db();
    register_running(&db, "parent", calls(3), 0).unwrap();
    admit(&mut db, "parent", false, 0).unwrap();
    for child in ["first", "second"] {
        register_running(&db, child, calls(1), 0).unwrap();
        submit_in(&mut db, request(child, "parent", delta(2, 0)), 1).unwrap();
    }
    let grant = BudgetDecision::Grant { extra: delta(2, 0) };
    decide_in(&mut db, "first", "parent", "request-first", &grant, 1).unwrap();
    assert!(
        decide_in(&mut db, "second", "parent", "request-second", &grant, 1)
            .unwrap_err()
            .to_string()
            .contains("remaining budget")
    );
    assert!(
        admit(&mut db, "parent", false, 2)
            .unwrap_err()
            .is::<Exhausted>()
    );
}

#[test]
fn rerouting_pending_budget_revokes_the_old_coordinator_and_request() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let db = open(true).unwrap().unwrap();
    register_running(&db, "worker", calls(1), Utc::now().timestamp()).unwrap();
    drop(db);
    admit_tool("worker", false).unwrap();

    let pending = submit(request("worker", "parent", delta(1, 0)))
        .unwrap()
        .pending;
    let route = || Some(("fallback-request".into(), "root".into()));
    let fallback = advance_notice(&pending, BudgetPhase::Escalated, route())
        .unwrap()
        .unwrap()
        .request;
    assert!(
        advance_notice(&pending, BudgetPhase::Escalated, route())
            .unwrap()
            .is_none()
    );
    let persisted = pending_requests().unwrap();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].request, fallback);
    assert_eq!(persisted[0].phase(), BudgetPhase::Escalated);
    assert_eq!(persisted[0].meter.usage.tool_calls, 1);
    assert_eq!(persisted[0].meter.tool_call_limit, Some(1));
    let decision = BudgetDecision::Grant { extra: delta(1, 0) };
    assert!(decide("worker", "parent", &fallback.id, &decision).is_err());
    assert!(decide("worker", "root", &pending.request.id, &decision).is_err());
    decide("worker", "root", &fallback.id, &decision).unwrap();
    assert!(pending_requests().unwrap().is_empty());
    assert!(admit_tool("worker", false).unwrap().owns_tool_calls());
    assert!(admit_tool("worker", false).unwrap_err().is::<Exhausted>());
}

#[test]
fn unchanged_request_does_not_notify_again_and_replacement_revokes_old_id() {
    let mut db = db();
    register_running(&db, "worker", calls(1), 0).unwrap();
    let original = request("worker", "root", delta(1, 0));
    assert!(submit_in(&mut db, original.clone(), 1).unwrap().notify);
    let duplicate = submit_in(
        &mut db,
        BudgetRequest {
            id: "duplicate".into(),
            ..original.clone()
        },
        2,
    )
    .unwrap();
    assert!(!duplicate.notify);
    assert_eq!(duplicate.pending.request, original);
    let replacement = BudgetRequest {
        id: "replacement".into(),
        extra: delta(2, 0),
        reason: "Two checks now remain".into(),
        ..original.clone()
    };
    let update = submit_in(&mut db, replacement.clone(), 3).unwrap();
    assert!(update.notify);
    assert_eq!(update.replaced, Some(original));
    assert_eq!(update.pending.request, replacement);
    let grant = BudgetDecision::Grant { extra: delta(2, 0) };
    assert!(decide_in(&mut db, "worker", "root", "request-worker", &grant, 4).is_err());
    decide_in(&mut db, "worker", "root", "replacement", &grant, 4).unwrap();
}

#[test]
fn reload_preserves_runtime_usage_request_and_approved_limit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("budget.sqlite3");
    let mut db = Connection::open(&path).unwrap();
    initialize(&db).unwrap();
    let limits = SpawnLimits {
        runtime_secs: Some(10),
        ..calls(2)
    };
    register_running(&db, "worker", limits, 0).unwrap();
    admit(&mut db, "worker", false, 1).unwrap();
    assert!(
        warn(&mut db, "worker", 8)
            .unwrap()
            .unwrap()
            .contains("runtime_secs: 8/10")
    );
    let requested = request("worker", "root", delta(0, 5));
    submit_in(&mut db, requested.clone(), 10).unwrap();
    drop(db);
    let mut db = Connection::open(&path).unwrap();
    assert!(
        admit(&mut db, "worker", false, 10)
            .unwrap_err()
            .to_string()
            .contains("runtime_secs 10/10")
    );
    let decided = decide_in(
        &mut db,
        "worker",
        "root",
        &requested.id,
        &BudgetDecision::Grant { extra: delta(0, 5) },
        11,
    )
    .unwrap();
    assert_eq!(decided, requested);
    drop(db);
    let mut db = Connection::open(path).unwrap();
    register_running(&db, "worker", limits, 0).unwrap();
    assert_eq!(warn(&mut db, "worker", 12).unwrap(), None);
    assert!(
        admit(&mut db, "worker", false, 12)
            .unwrap()
            .protects_store()
    );
    assert!(
        admit(&mut db, "worker", false, 12)
            .unwrap_err()
            .to_string()
            .contains("tool_calls 2/2")
    );
}

#[test]
fn time_grant_adds_usable_time_even_after_an_overdue_request_and_wait() {
    let mut db = db();
    register_running(
        &db,
        "worker",
        SpawnLimits {
            runtime_secs: Some(20),
            ..Default::default()
        },
        0,
    )
    .unwrap();
    let request = request("worker", "root", delta(0, 5));
    submit_in(&mut db, request, 23).unwrap();
    assert!(
        admit(&mut db, "worker", false, 36)
            .unwrap_err()
            .to_string()
            .contains("23/20")
    );
    decide_in(
        &mut db,
        "worker",
        "root",
        "request-worker",
        &BudgetDecision::Grant { extra: delta(0, 5) },
        37,
    )
    .unwrap();
    assert!(
        admit(&mut db, "worker", false, 41)
            .unwrap()
            .protects_store()
    );
    assert!(
        admit(&mut db, "worker", false, 42)
            .unwrap_err()
            .is::<Exhausted>()
    );
}

#[test]
fn zero_config_means_unlimited_but_unset_means_default() {
    use jcode_session_types::budget::WorkerBudgetConfig;
    let defaults: WorkerBudgetConfig = serde_json::from_value(serde_json::json!({})).unwrap();
    assert_eq!(defaults.initial().tool_calls, Some(600));
    assert_eq!(defaults.initial().runtime_secs, Some(28_800));
    let unlimited: WorkerBudgetConfig = serde_json::from_value(
        serde_json::json!({"worker_default_tool_calls": 0, "worker_default_runtime_secs": 0}),
    )
    .unwrap();
    let mut db = db();
    register_running(&db, "worker", unlimited.initial(), 0).unwrap();
    for _ in 0..601 {
        assert!(
            admit(&mut db, "worker", false, 28_801)
                .unwrap()
                .protects_store()
        );
    }
    assert_eq!(warn(&mut db, "worker", 28_801).unwrap(), None);
}

#[tokio::test]
async fn native_budget_keeps_the_non_file_tool_guard_and_allows_reporting() {
    use crate::hooks::{GateDecision, run_pre_tool_gate_with_budget};
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let input = serde_json::json!({
        "command": concat!("cat worker-budgets", ".sqlite3")
    })
    .to_string();
    let guarded =
        run_pre_tool_gate_with_budget("worker", None, "bash", &input, ToolBudget::Native).await;
    assert!(matches!(guarded.decision, GateDecision::Block { .. }));
    for tool in ["swarm", "todo"] {
        let reporter =
            run_pre_tool_gate_with_budget("worker", None, tool, &input, ToolBudget::Native).await;
        assert_eq!(reporter.decision, GateDecision::Allow);
    }
    let root =
        run_pre_tool_gate_with_budget("root", None, "bash", &input, ToolBudget::Legacy).await;
    assert_eq!(root.decision, GateDecision::Allow);
}

fn runtime(secs: u64) -> SpawnLimits {
    SpawnLimits {
        runtime_secs: Some(secs),
        ..Default::default()
    }
}

fn used_secs(db: &Connection, worker: &str, now: i64) -> u64 {
    load(db, worker).unwrap().unwrap().active_secs(now)
}

/// The same check the ledger failed before the active clock: a daemon that was
/// down for hours leaves its worker's runtime where it was.
#[test]
fn a_worker_whose_daemon_was_down_for_hours_is_not_out_of_runtime() {
    let mut db = db();
    register_running(&db, "worker", runtime(600), 0).unwrap();
    assert!(
        admit(&mut db, "worker", false, 8 * 3600)
            .unwrap()
            .protects_store()
    );
}

/// Eight hours of daemon downtime, or a host asleep, are not worker runtime.
#[test]
fn a_gap_with_no_heartbeat_adds_at_most_one_tick() {
    let mut db = db();
    register_running(&db, "worker", runtime(600), 0).unwrap();
    assert!(
        admit(&mut db, "worker", false, 8 * 3600)
            .unwrap()
            .protects_store()
    );
    assert_eq!(used_secs(&db, "worker", 8 * 3600), 30);
    assert!(
        admit(&mut db, "worker", false, 8 * 3600 + 1)
            .unwrap()
            .protects_store()
    );
}

#[test]
fn a_killed_daemon_costs_the_worker_at_most_the_last_tick() {
    let mut db = db();
    register_running(&db, "worker", runtime(600), 0).unwrap();
    update_clock_in(&mut db, "worker", 10_000, |_| {}).unwrap();
    update_clock_in(&mut db, "worker", 20_000, |_| {}).unwrap();
    // The daemon is killed 7 s after its last heartbeat. A new one starts 8 h on.
    let restart_ms = 8 * 3600 * 1000;
    assert_eq!(
        reset_after_restart_in(&mut db, restart_ms, owner(1, 1), |_| false).unwrap(),
        1
    );
    assert_eq!(used_secs(&db, "worker", restart_ms / 1000 + 60), 20);
    // The resumed turn counts from the restart, not from the old tick.
    update_clock_in(&mut db, "worker", restart_ms + 1_000, |clock| {
        clock.running = true;
    })
    .unwrap();
    let in_use = update_clock_in(&mut db, "worker", restart_ms + 6_000, |_| {})
        .unwrap()
        .unwrap();
    assert_eq!(in_use.used_secs, 25);
    assert_eq!(
        reset_after_restart_in(&mut db, restart_ms + 7_000, owner(1, 1), |_| false).unwrap(),
        1
    );
    assert_eq!(
        reset_after_restart_in(&mut db, restart_ms + 8_000, owner(1, 1), |_| false).unwrap(),
        0
    );
}

#[test]
fn time_between_turns_is_not_runtime() {
    let mut db = db();
    register_running(&db, "worker", runtime(600), 0).unwrap();
    update_clock_in(&mut db, "worker", 20_000, |clock| clock.running = false).unwrap();
    update_clock_in(&mut db, "worker", 3 * 3600 * 1000, |clock| {
        clock.running = true
    })
    .unwrap();
    update_clock_in(&mut db, "worker", 3 * 3600 * 1000 + 5_000, |clock| {
        clock.running = false;
    })
    .unwrap();
    assert_eq!(used_secs(&db, "worker", 4 * 3600), 25);
}

/// A coordinator that takes hours to decide does not spend the worker's time.
#[test]
fn waiting_for_a_budget_decision_is_not_runtime() {
    let mut db = db();
    register_running(&db, "worker", runtime(100), 0).unwrap();
    submit_in(&mut db, request("worker", "root", delta(0, 50)), 20).unwrap();
    assert_eq!(used_secs(&db, "worker", 20 + 6 * 3600), 20);
    decide_in(
        &mut db,
        "worker",
        "root",
        "request-worker",
        &BudgetDecision::Grant {
            extra: delta(0, 50),
        },
        20 + 6 * 3600,
    )
    .unwrap();
    assert_eq!(used_secs(&db, "worker", 20 + 6 * 3600), 20);
    assert!(
        admit(&mut db, "worker", false, 20 + 6 * 3600 + 5)
            .unwrap()
            .protects_store()
    );
    assert_eq!(used_secs(&db, "worker", 20 + 6 * 3600 + 5), 25);
}

#[test]
fn a_row_written_before_the_clock_keeps_the_time_it_measured() {
    let db = db();
    register_running(&db, "worker", runtime(600), 0).unwrap();
    let mut budget = load(&db, "worker").unwrap().unwrap();
    budget.clock = None;
    store(&db, "worker", &budget).unwrap();
    assert_eq!(used_secs(&db, "worker", 100), 100);
}

/// Reads and decisions use whole seconds. They must not make a heartbeat's
/// milliseconds count twice.
#[test]
fn a_turn_ending_within_the_second_it_started_counts_only_its_own_milliseconds() {
    let mut db = db();
    register_running(&db, "worker", runtime(600), 0).unwrap();
    update_clock_in(&mut db, "worker", 10_800, |clock| clock.running = true).unwrap();
    let ended = update_clock_in(&mut db, "worker", 10_900, |clock| clock.running = false)
        .unwrap()
        .unwrap();
    let state = load(&db, "worker").unwrap().unwrap().clock.unwrap();
    assert_eq!(ended.used_secs, 10);
    // 10.8 s from the registration tick, then 100 ms: never 900 on top of that.
    assert_eq!(state.active_ms, 10_900);
    // A whole-second decision between two heartbeats adds nothing either.
    update_clock_in(&mut db, "worker", 11_000, |clock| clock.running = true).unwrap();
    let mut budget = load(&db, "worker").unwrap().unwrap();
    budget.settle(11);
    store(&db, "worker", &budget).unwrap();
    update_clock_in(&mut db, "worker", 11_300, |_| {}).unwrap();
    let state = load(&db, "worker").unwrap().unwrap().clock.unwrap();
    assert_eq!(state.active_ms, 10_900 + 300);
}

fn owner(pid: u32, image: u64) -> ClockOwner {
    ClockOwner { pid, image }
}

/// Daemons on other sockets share the ledger. A restart clears the clocks of
/// images that are gone, never those of a live daemon or of a turn the new
/// image already started.
#[test]
fn a_restart_clears_only_the_clocks_of_images_that_are_gone() {
    let mut db = db();
    for worker in ["previous", "current", "alive", "dead"] {
        register_running(&db, worker, runtime(600), 0).unwrap();
    }
    for (worker, who) in [
        // The same pid, before a reload exec.
        ("previous", owner(10, 1)),
        // A turn this image started before the reset ran.
        ("current", owner(10, 2)),
        ("alive", owner(20, 7)),
        ("dead", owner(30, 7)),
    ] {
        update_clock_in(&mut db, worker, 5_000, |clock| clock.owner = Some(who)).unwrap();
    }
    let reset = reset_after_restart_in(&mut db, 9_000, owner(10, 2), |pid| pid == 20).unwrap();
    assert_eq!(reset, 2);
    let running = |worker| load(&db, worker).unwrap().unwrap().clock.unwrap().running;
    assert!(
        !running("previous"),
        "the previous image of this pid is over"
    );
    assert!(
        running("current"),
        "a turn this image started keeps its clock"
    );
    assert!(running("alive"), "another live daemon keeps its clock");
    assert!(!running("dead"));
}

/// A session adopted for its runtime keeps its tool calls with the hook that
/// governed them, so the gate must still run that hook.
#[test]
fn a_runtime_only_row_does_not_take_over_tool_call_admission() {
    let mut db = db();
    register_running(&db, "adopted", runtime(600), 0).unwrap();
    let mut budget = load(&db, "adopted").unwrap().unwrap();
    budget.runtime_only = true;
    store(&db, "adopted", &budget).unwrap();
    let adopted = admit(&mut db, "adopted", false, 5).unwrap();
    assert!(!adopted.owns_tool_calls());
    assert!(
        adopted.protects_store(),
        "the ledger's store stays protected"
    );
    assert_eq!(
        admit(&mut db, "adopted", true, 5).unwrap(),
        ToolBudget::RuntimeOnly
    );
    // The runtime limit is still the ledger's.
    let mut spent = load(&db, "adopted").unwrap().unwrap();
    spent.clock.as_mut().unwrap().active_ms = 601_000;
    store(&db, "adopted", &spent).unwrap();
    assert!(
        admit(&mut db, "adopted", false, 5)
            .unwrap_err()
            .to_string()
            .contains("runtime_secs")
    );
    register_running(&db, "native", runtime(600), 0).unwrap();
    assert_eq!(
        admit(&mut db, "native", false, 5).unwrap(),
        ToolBudget::Native
    );
}
