use super::*;

fn todo(id: &str, status: &str, stage: Option<u32>) -> TodoItem {
    TodoItem {
        id: id.to_string(),
        content: format!("task {id}"),
        status: status.to_string(),
        priority: "high".to_string(),
        stage,
        ..Default::default()
    }
}

fn laned(id: &str, stage: u32, group: &str) -> TodoItem {
    let mut item = todo(id, "pending", Some(stage));
    item.group = Some(group.to_string());
    item
}

#[test]
fn completion_lane_snapshot_preserves_incomplete_and_cancelled_tasks() {
    let mut completed = laned("offline", 1, "security");
    completed.status = "completed".into();
    let mut cancelled = laned("obsolete", 1, "security");
    cancelled.status = "cancelled".into();
    let snapshot = completion_lane_plan(&[
        completed,
        laned("live acceptance", 1, "security"),
        cancelled,
    ])
    .unwrap();
    assert!(snapshot.contains("Phase 1 · security: 1/3 completed"));
    assert!(snapshot.contains("- [completed] task offline"));
    assert!(snapshot.contains("- [pending] task live acceptance"));
    assert!(snapshot.contains("- [cancelled] task obsolete"));
    assert_eq!(completion_lane_plan(&[]), None);
}

#[test]
fn completion_lane_snapshot_bounds_tasks_and_preserves_total() {
    let todos: Vec<_> = (0..30).map(|i| laned(&i.to_string(), 2, "tests")).collect();
    let snapshot = completion_lane_plan(&todos).unwrap();
    assert!(snapshot.contains("0/30 completed"));
    assert!(snapshot.contains("18 more tasks"));
    assert_eq!(snapshot.lines().count(), 14);
}

fn deps(items: &[PlanItem]) -> Vec<(String, Vec<String>)> {
    items
        .iter()
        .map(|item| (item.id.clone(), item.blocked_by.clone()))
        .collect()
}

#[test]
fn explicit_item_completion_releases_lane_before_source_lane_or_phase() {
    let mut early = laned("consumer", 2, "consumer");
    early.lane_after = Some(vec!["contract".into()]);
    let mut todos = vec![
        laned("contract", 1, "api"),
        laned("implementation", 1, "api"),
        laned("unrelated", 1, "docs"),
        early,
        laned("default", 2, "default"),
    ];
    let before = plan_items_from_todos(&todos);
    let consumer = before
        .iter()
        .find(|item| item.id == "lane:2:consumer")
        .unwrap();
    assert_eq!(consumer.blocked_by, vec!["lane:1:api"]);
    assert!(
        !crate::plan::summarize_plan_graph(&before)
            .ready_ids
            .contains(&consumer.id)
    );
    todos[0].status = "completed".into();
    let after = resync_lane_plan(&todos, &before).unwrap();
    assert_eq!(
        crate::plan::newly_ready_item_ids(&before, &after),
        vec!["lane:2:consumer"]
    );
    let default = after
        .iter()
        .find(|item| item.id == "lane:2:default")
        .unwrap();
    assert_eq!(default.blocked_by, vec!["lane:1:api", "lane:1:docs"]);
    assert_eq!(todos[1].status, "pending");
}

#[test]
fn explicit_dependencies_require_all_items_and_fail_closed_on_removal_or_cancel() {
    let mut consumer = laned("consumer", 3, "consumer");
    consumer.lane_after = Some(vec!["a".into(), "b".into()]);
    let mut todos = vec![laned("a", 1, "source"), laned("b", 1, "source"), consumer];
    assert_eq!(
        plan_items_from_todos(&todos)[1].blocked_by,
        vec!["lane:1:source"]
    );
    todos[0].status = "completed".into();
    assert_eq!(
        plan_items_from_todos(&todos)[1].blocked_by,
        vec!["lane:1:source"]
    );
    todos[1].status = "cancelled".into();
    let cancelled = plan_items_from_todos(&todos);
    assert!(
        crate::plan::summarize_plan_graph(&cancelled)
            .ready_ids
            .is_empty()
    );
    todos.remove(1);
    assert!(
        crate::plan::summarize_plan_graph(&plan_items_from_todos(&todos))
            .ready_ids
            .is_empty()
    );
}

#[test]
fn worker_item_save_unblocks_consumer_while_worker_lane_is_unfinished() {
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::TempDir::new().unwrap();
    let previous_home = jcode_env::var_os("JCODE_HOME");
    crate::env::set_var("JCODE_HOME", home.path());
    let mut consumer = laned("consumer", 2, "consumer");
    consumer.lane_after = Some(vec!["contract".into()]);
    let todos = vec![
        laned("contract", 1, "api"),
        laned("implementation", 1, "api"),
        laned("unrelated", 1, "docs"),
        consumer,
    ];
    crate::todo::save_todos("early-coordinator", &todos).unwrap();
    let before = plan_items_from_todos(&todos);
    seed_spawn_lane(
        "early-coordinator",
        "early-worker",
        "lane:1:api",
        false,
        None,
    )
    .unwrap();
    let mut worker = crate::todo::load_todos("early-worker").unwrap();
    worker[0].status = "completed".into();
    crate::todo::save_todos("early-worker", &worker).unwrap();
    let updated = crate::todo::load_todos("early-coordinator").unwrap();
    let after = resync_lane_plan(&updated, &before).unwrap();
    assert!(
        crate::plan::summarize_plan_graph(&after)
            .ready_ids
            .contains(&"lane:2:consumer".into())
    );
    assert_eq!(updated[1].status, "pending");
    assert_eq!(updated[2].status, "pending");
    if let Some(previous_home) = previous_home {
        crate::env::set_var("JCODE_HOME", previous_home);
    } else {
        crate::env::remove_var("JCODE_HOME");
    }
}

/// A lane the coordinator claimed for itself (`@self`, set when it marks
/// an item in_progress) has no worker to reuse. Reporting `@self` as the
/// owner made spawns into that lane fail with ENOENT (mizaru, 2026-12-10).
#[test]
fn self_claimed_lane_has_no_spawn_owner() {
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::TempDir::new().unwrap();
    let _home = jcode_env::EnvVarGuard::set("JCODE_HOME", home.path());
    let mut mine = laned("mine", 2, "flow-map");
    mine.status = "in_progress".into();
    mine.assigned_to = Some("@self".into());
    let mut own_id = laned("own-id", 2, "escapes");
    own_id.status = "in_progress".into();
    own_id.assigned_to = Some("self-coordinator".into());
    let mut worker = laned("worker", 2, "industry");
    worker.status = "in_progress".into();
    worker.assigned_to = Some("session_worker_1".into());
    crate::todo::save_todos("self-coordinator", &[mine, own_id, worker]).unwrap();

    assert_eq!(
        open_spawn_lane_owner("self-coordinator", "lane:2:flow-map").unwrap(),
        None
    );
    assert_eq!(
        open_spawn_lane_owner("self-coordinator", "lane:2:escapes").unwrap(),
        None
    );
    assert_eq!(
        open_spawn_lane_owner("self-coordinator", "lane:2:industry")
            .unwrap()
            .as_deref(),
        Some("session_worker_1")
    );
}

#[test]
fn sequential_todos_chain() {
    let items = plan_items_from_todos(&[todo("a", "pending", None), todo("b", "pending", None)]);
    assert_eq!(
        deps(&items),
        vec![
            ("lane:todo:a".into(), vec![]),
            ("lane:todo:b".into(), vec!["lane:todo:a".to_string()])
        ]
    );
}

#[test]
fn each_lane_is_one_item_and_stages_chain() {
    let items = plan_items_from_todos(&[
        laned("p1", 1, "parser"),
        laned("u1", 1, "ui"),
        laned("p2", 1, "parser"),
        laned("i1", 2, "integration"),
        laned("i2", 2, "integration"),
        laned("r1", 2, "release"),
    ]);
    let stage_one = vec!["lane:1:parser".to_string(), "lane:1:ui".to_string()];
    assert_eq!(
        deps(&items),
        vec![
            ("lane:1:parser".into(), vec![]),
            ("lane:1:ui".into(), vec![]),
            ("lane:2:integration".into(), stage_one.clone()),
            ("lane:2:release".into(), stage_one),
        ]
    );
    assert_eq!(items[0].content, "parser: task p1, task p2");
    assert_eq!(items[0].subsystem.as_deref(), Some("parser"));
}

#[test]
fn stages_order_and_completed_todos_are_skipped() {
    let items = plan_items_from_todos(&[
        todo("done", "completed", Some(1)),
        todo("a", "pending", Some(1)),
        todo("b", "pending", Some(2)),
        todo("c", "in_progress", Some(2)),
        todo("d", "pending", Some(3)),
        todo("x", "cancelled", Some(3)),
    ]);
    let lane = |id: &str| format!("lane:todo:{id}");
    assert_eq!(
        deps(&items),
        vec![
            (lane("a"), vec![]),
            (lane("b"), vec![lane("a")]),
            (lane("c"), vec![lane("a")]),
            (lane("d"), vec![lane("b"), lane("c")]),
        ]
    );
    assert!(items.iter().all(|item| item.status == "queued"));
}

#[test]
fn details_reach_the_matching_todo_only() {
    let mut todos = vec![todo("a", "pending", None), todo("b", "pending", None)];
    todos[0].details = Some("  Edit src/x.rs; keep API stable.  ".into());
    assert_eq!(
        details_for(&mut todos, "a", "task a").as_deref(),
        Some("Edit src/x.rs; keep API stable.")
    );
    assert_eq!(details_for(&mut todos, "b", "task b"), None);
    todos[1].details = Some("   ".into());
    assert_eq!(details_for(&mut todos, "b", "task b"), None);
}

#[test]
fn plain_plan_items_keep_details_brief() {
    let mut todos = vec![todo("plain", "pending", None)];
    todos[0].details = Some("Edit src/a.rs only.".into());
    assert!(!is_lane_task("plain"));
    assert_eq!(
        details_for(&mut todos, "plain", "task plain").as_deref(),
        Some("Edit src/a.rs only.")
    );
}

#[test]
fn assignment_matches_by_id_then_content() {
    let mut todos = vec![todo("a", "pending", None), todo("b", "pending", None)];
    assert!(apply_assignment(&mut todos, "a", "task a", "session_fox_1"));
    assert_eq!(todos[0].assigned_to.as_deref(), Some("session_fox_1"));
    assert_eq!(todos[0].status, "in_progress");

    assert!(apply_assignment(
        &mut todos,
        "plan-7",
        "  Task   B ",
        "session_ox_2"
    ));
    assert_eq!(todos[1].assigned_to.as_deref(), Some("session_ox_2"));
    assert!(!apply_assignment(
        &mut todos,
        "zzz",
        "nothing",
        "session_ox_2"
    ));
}

#[test]
fn only_success_completes_the_todo() {
    let mut todos = vec![todo("a", "in_progress", None)];
    assert!(!apply_task_status(&mut todos, "a", "task a", "failed"));
    assert_eq!(todos[0].status, "in_progress");
    assert!(apply_task_status(&mut todos, "a", "task a", "done"));
    assert_eq!(todos[0].status, "completed");
}

#[test]
fn plan_reconcile_links_lanes_and_completes_idempotently() {
    let mut todos = vec![
        laned("p1", 1, "parser"),
        laned("p2", 1, "parser"),
        laned("u1", 1, "ui"),
    ];
    let mut items = plan_items_from_todos(&todos);
    items[0].assigned_to = Some("session_fox_1".into());
    items[0].status = "done".into();
    items[1].assigned_to = Some("session_ox_2".into());
    items[1].status = "running".into();
    assert!(apply_plan(&mut todos, &items));
    assert_eq!(todos[0].status, "completed");
    assert_eq!(todos[1].status, "completed");
    assert_eq!(todos[0].assigned_to.as_deref(), Some("session_fox_1"));
    assert_eq!(todos[1].assigned_to.as_deref(), Some("session_fox_1"));
    // A running lane's status is driven by the worker's own todo list,
    // so assignment only records the owner.
    assert_eq!(todos[2].status, "pending");
    assert_eq!(todos[2].assigned_to.as_deref(), Some("session_ox_2"));
    assert!(!apply_plan(&mut todos, &items), "second pass is a no-op");
}

#[test]
fn flat_plan_hands_self_or_previous_worker_assignment_to_exact_worker() {
    for owner in ["@self", "session_previous_worker"] {
        let mut todos = vec![todo("a", "in_progress", None)];
        todos[0].assigned_to = Some(owner.into());
        let item = PlanItem {
            id: "a".into(),
            content: "task a".into(),
            status: "running".into(),
            priority: "high".into(),
            subsystem: None,
            file_scope: vec![],
            blocked_by: vec![],
            assigned_to: Some("session_next_worker".into()),
        };

        assert!(
            apply_plan(&mut todos, std::slice::from_ref(&item)),
            "{owner}"
        );
        assert_eq!(todos[0].assigned_to.as_deref(), Some("session_next_worker"));
        assert_eq!(todos[0].status, "in_progress");
        assert!(
            !apply_plan(&mut todos, &[item]),
            "an exact worker match must be a no-op"
        );
    }
}

#[test]
fn lane_plan_hands_self_assignment_to_worker_without_changing_statuses() {
    let mut todos = vec![laned("p1", 1, "parser"), laned("p2", 1, "parser")];
    todos[0].status = "in_progress".into();
    todos[0].assigned_to = Some("@self".into());
    todos[1].assigned_to = Some("session_worker".into());
    let mut items = plan_items_from_todos(&todos);
    items[0].assigned_to = Some("session_worker".into());
    items[0].status = "running".into();

    assert!(apply_plan(&mut todos, &items));
    assert!(
        todos
            .iter()
            .all(|todo| todo.assigned_to.as_deref() == Some("session_worker"))
    );
    assert_eq!(todos[0].status, "in_progress");
    assert_eq!(todos[1].status, "pending");
    assert!(!apply_plan(&mut todos, &items));
}

#[test]
fn lane_plan_resyncs_from_todos_keeping_running_state() {
    let mut todos = vec![laned("p1", 1, "parser"), laned("u1", 1, "ui")];
    let mut plan = plan_items_from_todos(&todos);
    plan[0].status = "running".into();
    plan[0].assigned_to = Some("session_fox_1".into());
    todos.push(laned("d1", 1, "docs"));
    let next = resync_lane_plan(&todos, &plan).expect("plan changed");
    let ids: Vec<&str> = next.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, ["lane:1:parser", "lane:1:ui", "lane:1:docs"]);
    assert_eq!(next[0].status, "running");
    assert_eq!(next[0].assigned_to.as_deref(), Some("session_fox_1"));
    assert_eq!(resync_lane_plan(&todos, &next), None);
    let mut done = next.clone();
    done[1].status = "done".into();
    todos.retain(|t| t.id != "u1");
    let after = resync_lane_plan(&todos, &done).expect("plan changed");
    assert!(
        after
            .iter()
            .any(|i| i.id == "lane:1:ui" && i.status == "done")
    );
    let mut hand = plan.clone();
    hand[0].id = "custom".into();
    assert_eq!(resync_lane_plan(&todos, &hand), None);
}

#[test]
fn spawned_lane_keeps_original_prompt_and_omits_its_duplicate_details() {
    let prompt = "Work from the source.\nKeep the diagnostic logs.";
    let mut first = laned("first", 1, "parser");
    first.details = Some(prompt.into());
    let mut second = laned("second", 1, "parser");
    second.details = Some("Keep logs".into());
    let rendered = lane_brief(&[first, second], false, Some(prompt));
    let startup = spawn_lane_message(Some(prompt), &rendered);
    assert_eq!(startup.matches(prompt).count(), 1);
    assert!(startup.starts_with(prompt));
    assert!(startup.contains("Keep logs"));
}

#[test]
fn spawn_lane_message_starts_without_a_duplicate_prompt() {
    let brief = lane_brief(&[laned("p1", 1, "parser")], false, None);
    let startup = spawn_lane_message(None, &brief);
    assert!(startup.starts_with("Begin your assigned todo lane."));
    assert!(startup.contains("task p1"));
    assert_eq!(startup, spawn_lane_message(Some("  "), &brief));
    let startup = spawn_lane_message(Some("Extra context"), &brief);
    assert!(startup.starts_with("Extra context\n\nAuthoritative assigned todo lane:"));
    assert!(startup.ends_with(&brief));
}

#[test]
fn spawn_lane_seeding_persists_only_the_explicit_phase_lane() {
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::TempDir::new().unwrap();
    let previous_home = jcode_env::var_os("JCODE_HOME");
    crate::env::set_var("JCODE_HOME", home.path());
    crate::todo::save_todos(
        "spawn-coordinator",
        &[
            laned("p1", 1, "parser"),
            laned("p2", 1, "parser"),
            laned("later", 2, "parser"),
        ],
    )
    .unwrap();
    let brief = seed_spawn_lane(
        "spawn-coordinator",
        "spawn-worker",
        "lane:1:parser",
        false,
        None,
    )
    .unwrap();
    let seeded = crate::todo::load_todos("spawn-worker").unwrap();
    assert_eq!(seeded.len(), 2);
    assert!(brief.contains("task p1"));
    assert!(!brief.contains("task later"));
    let coordinator = crate::todo::load_todos("spawn-coordinator").unwrap();
    assert_eq!(coordinator[0].assigned_to.as_deref(), Some("spawn-worker"));
    assert_eq!(coordinator[2].assigned_to, None);
    assert!(
        seed_spawn_lane(
            "spawn-coordinator",
            "empty-worker",
            "lane:3:parser",
            false,
            None
        )
        .is_err()
    );
    assert!(seed_spawn_lane("spawn-coordinator", "empty-worker", "parser", false, None).is_err());
    let mut updated = seeded;
    updated[0].status = "completed".into();
    crate::todo::save_todos("spawn-worker", &updated).unwrap();
    assert_eq!(
        crate::todo::load_todos("spawn-coordinator").unwrap()[0].status,
        "completed"
    );
    assert!(assignment_brief("spawn-coordinator", "lane:1:parser", "").is_some());
    updated[1].status = "completed".into();
    crate::todo::save_todos("spawn-worker", &updated).unwrap();
    assert!(assignment_brief("spawn-coordinator", "lane:1:parser", "").is_none());
    assert!(seed_spawn_lane("spawn-coordinator", "retry", "lane:1:parser", false, None).is_err());
    assert!(!crate::todo::todos_exist("retry").unwrap());
    // A directory at the destination forces the atomic todo save to fail.
    std::fs::create_dir(home.path().join("todos/blocked-worker.json")).unwrap();
    let before = crate::todo::load_todos("spawn-coordinator").unwrap();
    assert!(
        seed_spawn_lane(
            "spawn-coordinator",
            "blocked-worker",
            "lane:2:parser",
            false,
            None
        )
        .is_err()
    );
    assert_eq!(
        crate::todo::load_todos("spawn-coordinator").unwrap(),
        before
    );
    assert!(
        !home
            .path()
            .join("todos/blocked-worker-lane-links.json")
            .exists()
    );

    seed_spawn_lane("spawn-coordinator", "first", "lane:2:parser", false, None).unwrap();
    let mut late = crate::todo::load_todos("first").unwrap();
    assert!(
        seed_spawn_lane(
            "spawn-coordinator",
            "blocked-worker",
            "lane:2:parser",
            false,
            None
        )
        .is_err()
    );
    late[0].status = "in_progress".into();
    crate::todo::save_todos("first", &late).unwrap();
    let owner = &crate::todo::load_todos("spawn-coordinator").unwrap()[2];
    assert_eq!(owner.status, "in_progress");
    assert_eq!(owner.assigned_to.as_deref(), Some("first"));
    seed_spawn_lane("spawn-coordinator", "second", "lane:2:parser", false, None).unwrap();
    let replaced = crate::todo::load_todos("spawn-coordinator").unwrap();
    assert_eq!(replaced[2].assigned_to.as_deref(), Some("second"));
    late[0].status = "completed".into();
    crate::todo::save_todos("first", &late).unwrap();
    assert_eq!(
        crate::todo::load_todos("spawn-coordinator").unwrap(),
        replaced
    );
    assert_eq!(
        crate::todo::load_todos("second").unwrap()[0].status,
        "in_progress"
    );
    crate::todo::save_todos("second", &late).unwrap();
    assert_eq!(
        crate::todo::load_todos("spawn-coordinator").unwrap()[2].status,
        "completed"
    );
    if let Some(previous_home) = previous_home {
        crate::env::set_var("JCODE_HOME", previous_home);
    } else {
        crate::env::remove_var("JCODE_HOME");
    }
}

#[test]
fn lane_brief_lists_steps_with_details_and_rules() {
    let mut todos = vec![laned("p1", 1, "parser"), laned("p2", 1, "parser")];
    todos[1].details = Some("touch src/lexer.rs".into());
    let lane = crate::todo::stages::lane_todos_for_worker(&todos, "lane:1:parser");
    let brief = lane_brief(&lane, false, None);
    assert!(brief.starts_with("Use `todo`"), "{brief}");
    assert!(brief.contains("- [pending] task p1\n"), "{brief}");
    assert!(
        brief.ends_with("- [pending] task p2: touch src/lexer.rs"),
        "{brief}"
    );
}

#[test]
fn colliding_ids_never_touch_an_unrelated_todo() {
    let mut todos = vec![TodoItem {
        id: "1".into(),
        content: "write the release notes".into(),
        status: "pending".into(),
        ..Default::default()
    }];
    let item = PlanItem {
        id: "1".into(),
        content: "refactor the parser".into(),
        status: "done".into(),
        priority: "high".into(),
        subsystem: None,
        file_scope: vec![],
        blocked_by: vec![],
        assigned_to: Some("session_fox_1".into()),
    };
    assert!(!apply_plan(&mut todos, &[item]));
    assert_eq!(todos[0].status, "pending");
    assert!(todos[0].assigned_to.is_none());
}

#[test]
fn duplicate_text_prefers_matching_id() {
    let mut todos = vec![todo("a", "pending", None), todo("b", "pending", None)];
    todos[1].content = "task a".into();
    assert!(apply_assignment(&mut todos, "b", "task a", "session_ox_2"));
    assert!(todos[0].assigned_to.is_none());
    assert_eq!(todos[1].assigned_to.as_deref(), Some("session_ox_2"));
}

#[test]
fn edge_inputs_are_noops() {
    assert!(plan_items_from_todos(&[]).is_empty());
    assert!(plan_items_from_todos(&[todo("a", "completed", Some(1))]).is_empty());
    let mut empty: Vec<TodoItem> = vec![];
    assert!(!apply_plan(
        &mut empty,
        &plan_items_from_todos(&[todo("a", "pending", None)])
    ));
    let mut todos = vec![todo("a", "completed", None)];
    let mut items = plan_items_from_todos(&[todo("a", "pending", None)]);
    items[0].status = "running".into();
    items[0].assigned_to = Some("session_fox_1".into());
    apply_plan(&mut todos, &items);
    assert_eq!(todos[0].status, "completed");
}
