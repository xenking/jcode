//! Delta receipts as the model sees them across writers and tool surfaces.
use super::*;

struct HomeGuard(Option<std::ffi::OsString>);
impl Drop for HomeGuard {
    fn drop(&mut self) {
        match self.0.take() {
            Some(old) => crate::env::set_var("JCODE_HOME", old),
            None => crate::env::remove_var("JCODE_HOME"),
        }
    }
}

fn context(session: &str, mode: crate::tool::ToolExecutionMode) -> ToolContext {
    ToolContext {
        session_id: session.into(),
        message_id: "test".into(),
        tool_call_id: "test".into(),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: mode,
    }
}

fn model(session: &str) -> ToolContext {
    context(session, crate::tool::ToolExecutionMode::AgentTurn)
}

fn seed() -> Value {
    let items: Vec<_> = (0..10)
        .map(|index| {
            json!({"name": format!("receipt task {index}"), "status": "pending",
                "priority": "high", "description": format!("receipt detail {index}")})
        })
        .collect();
    json!({"add": items})
}

fn update(name: &str, status: &str) -> Value {
    json!({"update": [{"name": name, "status": status}]})
}

fn receipt(output: &str) -> Value {
    let body = output
        .strip_prefix("Todo delta:\n")
        .unwrap_or_else(|| panic!("expected a delta receipt: {output}"));
    serde_json::from_str(body.lines().next().unwrap()).unwrap()
}

fn changed_names(receipt: &Value) -> Vec<String> {
    receipt["changed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn todo_receipt_preserves_the_card_after_session_reload() {
    use crate::message::{ContentBlock, Role};
    use crate::session::{Session, render_messages};

    let _guard = crate::storage::lock_test_env();
    let directory = tempfile::TempDir::new().unwrap();
    let _home = HomeGuard(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", directory.path());
    let mut session = Session::create(None, None);
    let id = session.id().to_owned();
    let tool = TodoTool::new();
    let items: Vec<_> = (0..10)
        .map(|index| {
            json!({"name": format!("receipt task {index}"), "status": "pending",
                "priority": "high",
                "group": if index % 2 == 0 { "front" } else { "back" },
                "description": format!("receipt detail {index}")})
        })
        .collect();
    tool.execute(json!({"add": items}), model(&id))
        .await
        .unwrap();
    tool.execute(update("receipt task 0", "in_progress"), model(&id))
        .await
        .unwrap();
    tool.execute(json!({
        "plan": {"user_intention": "Old plan"},
        "goals": [
            {"group": "front", "closed_feedback_loop": "usable", "feedback_loop": "Old check", "delivery_state": "change_made"},
            {"group": "back", "closed_feedback_loop": "usable", "feedback_loop": "Keep the unchanged goal card", "delivery_state": "delivered"}
        ]
    }), model(&id)).await.unwrap();
    let input = json!({
        "plan": {"user_intention": "Preserve the saved plan"},
        "goals": [{"group": "front", "closed_feedback_loop": "strong", "feedback_loop": "Restore the goal card", "delivery_state": "change_made"}]
    });
    let delta = tool
        .execute(input.clone(), model(&id))
        .await
        .unwrap()
        .output;
    assert!(changed_names(&receipt(&delta)).is_empty());
    assert!(
        delta.contains("Plan updates:\n") && delta.contains("Goal updates:\n"),
        "{delta}"
    );
    // The receipt echoes only the goal group this call reassessed.
    assert!(!delta.contains("Keep the unchanged goal card"), "{delta}");
    assert!(delta.contains("Restore the goal card"), "{delta}");
    session.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "test".into(),
            name: "todo".into(),
            input,
            thought_signature: None,
        }],
    );
    session.add_tool_result(
        vec![ContentBlock::ToolResult {
            tool_use_id: "test".into(),
            content: delta.clone(),
            is_error: None,
        }],
        0,
        None,
        None,
        None,
    );
    session.save().unwrap();
    tool.execute(update("receipt task 0", "completed"), model(&id))
        .await
        .unwrap();

    let restored = Session::load(&id).unwrap();
    let rendered = render_messages(&restored);
    let card = &rendered
        .iter()
        .find(|row| row.role == "tool")
        .unwrap()
        .content;
    let mut rows = serde_json::Deserializer::from_str(card).into_iter::<Vec<TodoItem>>();
    let rows = rows.next().unwrap().unwrap();
    assert_eq!(rows.len(), 10);
    assert_eq!(rows[0].content, "receipt task 0");
    assert_eq!(rows[0].status, "in_progress");
    assert!(card.contains("Plan updates:\n") && card.contains("Preserve the saved plan"));
    assert!(card.contains("Goal updates:\n") && card.contains("Restore the goal card"));
    // The saved card is rebuilt from the snapshot, so a goal the receipt did
    // not echo still reaches it.
    assert!(
        card.contains("Keep the unchanged goal card"),
        "the card lost an unechoed goal: {card}"
    );
    assert!(restored.messages_for_provider_uncached().last().unwrap().content.iter().any(
        |block| matches!(block, ContentBlock::ToolResult { content, .. } if content == &delta)
    ));

    let original_dir = crate::session::tool_result_dir(&id).unwrap();
    let unrelated_digest = "0".repeat(64);
    std::fs::write(original_dir.join(&unrelated_digest), "unrelated result").unwrap();
    let (child_id, _) = crate::server::fork_session(&id, None).unwrap();
    std::fs::remove_dir_all(original_dir).unwrap();
    let child = Session::load(&child_id).unwrap();
    assert_eq!(
        render_messages(&child)
            .into_iter()
            .find(|row| row.role == "tool")
            .unwrap()
            .content,
        *card,
        "the child lost the inherited todo card and assessments"
    );
    let open = |handle: Value| {
        crate::tool::result_artifact::ReadResultTool.execute(
            json!({"handle": handle, "select": {"kind": "json", "pointer": "/todos", "limit": 1}}),
            model(&child_id),
        )
    };
    let result = open(receipt(&delta)["snapshot"].clone()).await.unwrap();
    assert_eq!(
        result.structured.unwrap()["items"][0]["status"],
        "in_progress"
    );
    assert!(
        open(json!(format!("result:{unrelated_digest}")))
            .await
            .is_err()
    );
}

/// A write by another writer between two model writes reaches the model as a
/// per-lane count, so its folded picture of the plan never goes stale without
/// paying for every row a worker lane touched.
#[tokio::test]
async fn receipt_collapses_other_writer_changes_per_lane() {
    let _guard = crate::storage::lock_test_env();
    let directory = tempfile::TempDir::new().unwrap();
    let _home = HomeGuard(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", directory.path());
    let session = "receipt-other-writer";
    let tool = TodoTool::new();
    let items: Vec<_> = (0..10)
        .map(|index| {
            json!({"name": format!("receipt task {index}"), "status": "pending",
                "priority": "high", "group": "alpha"})
        })
        .collect();
    tool.execute(json!({"add": items}), model(session))
        .await
        .unwrap();
    let own = tool
        .execute(update("receipt task 0", "in_progress"), model(session))
        .await
        .unwrap();
    assert_eq!(changed_names(&receipt(&own.output)), ["receipt task 0"]);

    // A lane worker writes without a model turn.
    let other = context(session, crate::tool::ToolExecutionMode::Direct);
    for name in ["receipt task 4", "receipt task 5"] {
        tool.execute(update(name, "completed"), other.clone())
            .await
            .unwrap();
    }

    let next = tool
        .execute(update("receipt task 1", "in_progress"), model(session))
        .await
        .unwrap();
    let next = receipt(&next.output);
    assert_eq!(changed_names(&next), ["receipt task 1"], "{next}");
    assert_eq!(next["other_lanes"], json!({"alpha": 2}), "{next}");
    assert!(
        next["changed"][0].get("group").is_none(),
        "an unchanged field came back: {next}"
    );

    // Once counted, the other writer's change is not repeated.
    let after = tool
        .execute(update("receipt task 2", "in_progress"), model(session))
        .await
        .unwrap();
    let after = receipt(&after.output);
    assert_eq!(changed_names(&after), ["receipt task 2"]);
    assert!(after.get("other_lanes").is_none(), "{after}");
}

#[tokio::test]
async fn receipt_updates_dependents_when_a_prerequisite_is_renamed() {
    let _guard = crate::storage::lock_test_env();
    let directory = tempfile::TempDir::new().unwrap();
    let _home = HomeGuard(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", directory.path());
    let session = "receipt-rename-dependency";
    let tool = TodoTool::new();
    let filler = seed()["add"].clone();
    let initial = tool.execute(json!({"phases": [
        {"phase": 1, "lanes": [
            {"lane": "base", "items": [{"name": "Build", "status": "pending", "priority": "high"}]},
            {"lane": "unrelated", "items": filler}
        ]},
        {"phase": 2, "lanes": [{"lane": "checks", "after": ["Build"], "items": [
            {"name": "Test", "status": "pending", "priority": "high"}
        ]}]}
    ]}), model(session)).await.unwrap();
    let mut rows = serde_json::Deserializer::from_str(&initial.output).into_iter::<Vec<Value>>();
    let rows = rows.next().unwrap().unwrap();
    let test = rows.iter().find(|row| row["name"] == "Test").unwrap();
    assert_eq!(test["lane_dependencies"], json!(["Build"]));

    let output = tool
        .execute(
            json!({"update": [{"name": "Build", "rename_to": "Compile"}]}),
            model(session),
        )
        .await
        .unwrap();
    let delta = receipt(&output.output);
    assert_eq!(delta["removed"], json!(["Build"]));
    assert_eq!(changed_names(&delta), ["Compile", "Test"], "{delta}");
    assert_eq!(delta["changed"][1]["lane_dependencies"], json!(["Compile"]));
}

/// A model that reads only the newest result can still name the open items it
/// touched. The plan reminder carries the rest of the open set.
#[tokio::test]
async fn receipt_lists_open_items_by_status() {
    let _guard = crate::storage::lock_test_env();
    let directory = tempfile::TempDir::new().unwrap();
    let _home = HomeGuard(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", directory.path());
    let session = "receipt-open-set";
    let tool = TodoTool::new();
    tool.execute(seed(), model(session)).await.unwrap();
    tool.execute(update("receipt task 0", "completed"), model(session))
        .await
        .unwrap();
    let output = tool
        .execute(update("receipt task 1", "in_progress"), model(session))
        .await
        .unwrap();
    let receipt = receipt(&output.output);
    let open = &receipt["open"];
    assert_eq!(open["in_progress"], json!(["receipt task 1"]), "{open}");
    assert!(open.get("pending").is_none(), "{open}");
    assert_eq!(receipt["open_more"], 8, "{receipt}");
}

/// Sessions without read_result never get a receipt that points at it.
#[tokio::test]
async fn sessions_without_read_result_keep_the_compact_echo() {
    let _guard = crate::storage::lock_test_env();
    let directory = tempfile::TempDir::new().unwrap();
    let _home = HomeGuard(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", directory.path());
    let session = "receipt-todo-only";
    crate::tool::set_session_tool_policy(
        session,
        Some(["todo".to_string()].into()),
        Default::default(),
    );
    let tool = TodoTool::new();
    tool.execute(seed(), model(session)).await.unwrap();
    let output = tool
        .execute(update("receipt task 3", "in_progress"), model(session))
        .await
        .unwrap()
        .output;
    crate::tool::clear_session_tool_policy(session);
    assert!(output.starts_with('['), "{output}");
    assert!(!output.contains("read_result"), "{output}");
    assert!(output.contains(output::TODO_COMPACT_GUIDANCE), "{output}");
    assert!(output.contains("receipt task 9"), "{output}");
}

/// Receipts for large plans name only this call's open rows and count the
/// rest, so their size does not follow the plan.
#[tokio::test]
async fn receipt_open_items_stay_bounded_on_large_plans() {
    let _guard = crate::storage::lock_test_env();
    let directory = tempfile::TempDir::new().unwrap();
    let _home = HomeGuard(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", directory.path());
    let session = "receipt-open-window";
    let tool = TodoTool::new();
    let items: Vec<_> = (0..40)
        .map(|index| {
            json!({"name": format!("large task {index}"), "status": "pending",
                "priority": "high", "description": format!("large detail {index}")})
        })
        .collect();
    tool.execute(json!({"add": items}), model(session))
        .await
        .unwrap();
    let output = tool
        .execute(update("large task 30", "in_progress"), model(session))
        .await
        .unwrap();
    let receipt = receipt(&output.output);
    assert_eq!(receipt["open"]["in_progress"], json!(["large task 30"]));
    assert!(receipt["open"].get("pending").is_none(), "{receipt}");
    assert_eq!(receipt["open_more"], 39, "{receipt}");
}

/// A receipt echoes only the goal groups this call reassessed or was given.
#[tokio::test]
async fn receipt_echoes_only_changed_goal_groups() {
    let _guard = crate::storage::lock_test_env();
    let directory = tempfile::TempDir::new().unwrap();
    let _home = HomeGuard(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", directory.path());
    let session = "receipt-goal-echo";
    let tool = TodoTool::new();
    tool.execute(
        json!({"add": [
            {"name": "receipt task 0", "status": "pending", "priority": "high", "group": "alpha"},
            {"name": "receipt task 1", "status": "pending", "priority": "high", "group": "beta"}
        ]}),
        model(session),
    )
    .await
    .unwrap();
    tool.execute(
        json!({"goals": [
            {"group": "alpha", "feedback_loop": "alpha check", "closed_feedback_loop": "usable", "delivery_state": "delivered"},
            {"group": "beta", "feedback_loop": "beta check", "closed_feedback_loop": "usable", "delivery_state": "delivered"}
        ]}),
        model(session),
    )
    .await
    .unwrap();

    // A status update touches no assessment.
    let touch = tool
        .execute(update("receipt task 0", "in_progress"), model(session))
        .await
        .unwrap();
    assert!(
        touch.output.contains("2 other goals unchanged"),
        "{}",
        touch.output
    );
    assert!(!touch.output.contains("alpha check"), "{}", touch.output);
    assert!(!touch.output.contains("beta check"), "{}", touch.output);
    let snapshot = receipt(&touch.output)["snapshot"].clone();
    let recovered = crate::tool::result_artifact::ReadResultTool
        .execute(
            json!({"handle": snapshot, "select": {"kind": "json", "pointer": "/goals", "limit": 10}}),
            model(session),
        )
        .await
        .unwrap();
    let recovered: Value = serde_json::from_str(&recovered.output).unwrap();
    assert_eq!(
        recovered["items"].as_array().unwrap().len(),
        2,
        "{recovered}"
    );

    // Reassessing one group echoes only that group.
    let reassess = tool
        .execute(
            json!({"goals": [{"group": "alpha", "feedback_loop": "alpha check again",
                "closed_feedback_loop": "strong", "delivery_state": "delivered"}]}),
            model(session),
        )
        .await
        .unwrap();
    assert!(
        reassess.output.contains("alpha check again"),
        "{}",
        reassess.output
    );
    assert!(
        !reassess.output.contains("beta check"),
        "{}",
        reassess.output
    );
    assert!(
        reassess.output.contains("1 other goal unchanged"),
        "{}",
        reassess.output
    );

    // Passing a group in without changing it still echoes it back.
    let passed = tool
        .execute(
            json!({"goals": [{"group": "beta", "feedback_loop": "beta check",
                "closed_feedback_loop": "usable", "delivery_state": "delivered"}]}),
            model(session),
        )
        .await
        .unwrap();
    assert!(passed.output.contains("beta check"), "{}", passed.output);
    assert!(
        !passed.output.contains("alpha check again"),
        "{}",
        passed.output
    );
}

/// A plan shaped like a long coordinator session: most rows closed, a handful
/// open, and nine goal groups assessed days ago.
fn long_session_fixture() -> (
    Vec<crate::todo::TodoItem>,
    Vec<crate::todo::TodoGoal>,
    crate::todo::TodoPlan,
) {
    use crate::todo::{
        Autonomy, ConfidenceState, DeliveryState, Difficulty, FeedbackLoopCoverage,
        FeedbackLoopRelevance, FeedbackLoopState, FeedbackLoopTraceability, IntentUnderstanding,
        IterationMaturity, TodoGoal, TodoItem, TodoPlan,
    };
    let lanes: Vec<String> = (0..9).map(|index| format!("lane-{index}")).collect();
    let mut todos = Vec::new();
    for index in 0..900 {
        let lane = &lanes[index % lanes.len()];
        let done = index < 870;
        let status = if done {
            "completed"
        } else if index < 880 {
            "in_progress"
        } else {
            "pending"
        };
        todos.push(TodoItem {
            id: format!("task-{index:04}"),
            content: format!("task {index:03}"),
            status: status.into(),
            priority: if done { "low" } else { "high" }.into(),
            group: Some(lane.clone()),
            confidence: Some(if done {
                ConfidenceState::Verified
            } else {
                ConfidenceState::Plausible
            }),
            confidence_history: vec![if done {
                ConfidenceState::Verified
            } else {
                ConfidenceState::Plausible
            }],
            ..Default::default()
        });
    }
    todos[876].waiting_on = vec!["bg-historical".into()];
    todos[876].waiting_reason = Some("a cleanup task that has since finished".into());
    let goals = lanes
        .iter()
        .enumerate()
        .map(|(index, lane)| TodoGoal {
            group: Some(lane.clone()),
            closed_feedback_loop: Some(if index < 6 {
                FeedbackLoopState::Closed
            } else {
                FeedbackLoopState::Strong
            }),
            closed_feedback_loop_history: vec![
                FeedbackLoopState::Usable,
                FeedbackLoopState::Closed,
            ],
            feedback_loop: Some(format!(
                "read the {lane} acceptance receipt and compare it with the recorded state"
            )),
            feedback_loop_relevance: Some(FeedbackLoopRelevance::AcceptanceAligned),
            feedback_loop_relevance_history: vec![FeedbackLoopRelevance::Representative],
            feedback_loop_coverage: Some(FeedbackLoopCoverage::EdgeAndIntegrationPaths),
            feedback_loop_coverage_history: vec![FeedbackLoopCoverage::MainPaths],
            feedback_loop_traceability: Some(FeedbackLoopTraceability::Complete),
            feedback_loop_traceability_history: vec![FeedbackLoopTraceability::Partial],
            delivery_state: Some(if index < 6 {
                DeliveryState::Delivered
            } else {
                DeliveryState::PartiallyDelivered
            }),
            delivery_state_history: vec![DeliveryState::Undelivered],
            difficulty: Some(Difficulty::Involved),
            autonomy: Some(Autonomy::NecessaryFollowthrough),
            iteration_maturity: Some(IterationMaturity::OutcomeReached),
            stopping_evidence: Some("acceptance smoke passed for the shipped revision".into()),
            ..Default::default()
        })
        .collect();
    let plan = TodoPlan {
        user_intention: Some("Ship the todo output diet with measured evidence".into()),
        understands_user_intent: Some(IntentUnderstanding::Clear),
        ..Default::default()
    };
    (todos, goals, plan)
}

/// Response and reminder bytes for the three writes a long session makes
/// constantly. Prints the table the PR reports; the assertions pin the diet.
#[tokio::test]
async fn todo_output_diet_bytes_on_a_long_session_plan() {
    let _guard = crate::storage::lock_test_env();
    let directory = tempfile::TempDir::new().unwrap();
    let _home = HomeGuard(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", directory.path());
    let session = "todo-output-diet";
    let (todos, goals, plan) = long_session_fixture();
    crate::todo::save_todos(session, &todos).unwrap();
    crate::todo::save_goals(session, &goals).unwrap();
    crate::todo::save_plan(session, &plan).unwrap();
    let tool = TodoTool::new();
    // The model reads the plan once; that read is its receipt baseline.
    let seeded = tool.execute(json!({}), model(session)).await.unwrap();

    // A lane worker finishes fourteen open rows without a model turn, the way
    // a swarm lane does between two coordinator calls.
    let other = context(session, crate::tool::ToolExecutionMode::Direct);
    for index in 880..894 {
        tool.execute(
            update(&format!("task {index:03}"), "completed"),
            other.clone(),
        )
        .await
        .unwrap();
    }

    let one_item = tool
        .execute(update("task 875", "completed"), model(session))
        .await
        .unwrap();
    let waiting = tool
        .execute(
            json!({"update": [{"name": "task 876", "waiting_on": []}]}),
            model(session),
        )
        .await
        .unwrap();
    let goals_only = tool
        .execute(
            json!({"goals": [{"group": "lane-3", "closed_feedback_loop": "closed",
                "feedback_loop": "read the lane-3 acceptance receipt again",
                "delivery_state": "delivered"}]}),
            model(session),
        )
        .await
        .unwrap();
    let reminder = crate::compaction::format_compaction_plan(session).unwrap();

    let one_receipt = receipt(&one_item.output);
    println!("[diet] model read echo: {} bytes", seeded.output.len());
    println!("[diet] one-item update: {} bytes", one_item.output.len());
    println!("[diet] waiting_on update: {} bytes", waiting.output.len());
    println!(
        "[diet] goals-only update: {} bytes",
        goals_only.output.len()
    );
    println!("[diet] plan reminder: {} bytes", reminder.len());
    println!("[diet] one-item delta: {one_receipt}");

    // The fourteen worker rows collapse to one count; only this call's row is
    // echoed.
    assert_eq!(changed_names(&one_receipt), ["task 875"], "{one_receipt}");
    assert_eq!(
        one_receipt["other_lanes"],
        json!({
            "lane-0": 2,
            "lane-1": 2,
            "lane-2": 2,
            "lane-3": 1,
            "lane-4": 1,
            "lane-5": 1,
            "lane-6": 1,
            "lane-7": 2,
            "lane-8": 2
        }),
        "{one_receipt}"
    );
    // Unchanged goal groups are absent, and one line counts them.
    assert!(
        one_item.output.contains("9 other goals unchanged"),
        "{}",
        one_item.output
    );
    assert!(!one_item.output.contains("lane-0 acceptance receipt"));
    assert!(waiting.output.contains("9 other goals unchanged"));
    assert!(
        goals_only
            .output
            .contains("read the lane-3 acceptance receipt again")
    );
    assert!(!goals_only.output.contains("lane-4 acceptance receipt"));
    assert!(goals_only.output.contains("8 other goals unchanged"));
    // The reminder lists open work and counts the closed rows.
    assert!(reminder.contains("task 876"), "{reminder}");
    assert!(!reminder.contains("task 000"), "{reminder}");
    assert!(
        reminder.contains("885 completed (not listed)"),
        "{reminder}"
    );
    assert!(reminder.len() <= 4 * 1024, "{} bytes", reminder.len());
    // The diet does not trade detail for bytes: the snapshot still has every
    // row and every assessment.
    let recovered = crate::tool::result_artifact::ReadResultTool
        .execute(
            json!({"handle": one_receipt["snapshot"], "select": {"kind": "json", "pointer": "/goals", "limit": 20}}),
            model(session),
        )
        .await
        .unwrap();
    let recovered: Value = serde_json::from_str(&recovered.output).unwrap();
    assert_eq!(
        recovered["items"].as_array().unwrap().len(),
        9,
        "{recovered}"
    );
}
