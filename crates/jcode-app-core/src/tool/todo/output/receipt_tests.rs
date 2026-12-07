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
    tool.execute(seed(), model(&id)).await.unwrap();
    tool.execute(update("receipt task 0", "in_progress"), model(&id))
        .await
        .unwrap();
    tool.execute(json!({
        "plan": {"user_intention": "Old plan"},
        "goals": [{"group": "default", "closed_feedback_loop": "usable", "feedback_loop": "Old check", "delivery_state": "change_made"}]
    }), model(&id)).await.unwrap();
    let input = json!({
        "plan": {"user_intention": "Preserve the saved plan"},
        "goals": [{"group": "default", "closed_feedback_loop": "strong", "feedback_loop": "Restore the goal card", "delivery_state": "change_made"}]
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

/// A write by another writer between two model writes reaches the model in
/// the next receipt, so its folded picture of the plan never goes stale.
#[tokio::test]
async fn receipt_reports_changes_by_other_writers_since_the_model_last_looked() {
    let _guard = crate::storage::lock_test_env();
    let directory = tempfile::TempDir::new().unwrap();
    let _home = HomeGuard(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", directory.path());
    let session = "receipt-other-writer";
    let tool = TodoTool::new();
    let first = tool.execute(seed(), model(session)).await.unwrap();
    assert!(first.output.starts_with('['), "{}", first.output);
    let own = tool
        .execute(update("receipt task 0", "in_progress"), model(session))
        .await
        .unwrap();
    assert_eq!(changed_names(&receipt(&own.output)), ["receipt task 0"]);

    // A lane worker or coordinator writes without a model turn.
    let other = context(session, crate::tool::ToolExecutionMode::Direct);
    tool.execute(update("receipt task 4", "completed"), other)
        .await
        .unwrap();

    let next = tool
        .execute(update("receipt task 1", "in_progress"), model(session))
        .await
        .unwrap();
    let next = receipt(&next.output);
    assert_eq!(
        changed_names(&next),
        ["receipt task 1", "receipt task 4"],
        "{next}"
    );
    let other_row = &next["changed"][1];
    assert_eq!(other_row["status"], "completed", "{next}");

    // Once shown, the other writer's change is not repeated.
    let after = tool
        .execute(update("receipt task 2", "in_progress"), model(session))
        .await
        .unwrap();
    assert_eq!(changed_names(&receipt(&after.output)), ["receipt task 2"]);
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

/// A model that reads only the newest result can still name its open items.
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
    let open = &receipt(&output.output)["open"];
    assert_eq!(open["in_progress"], json!(["receipt task 1"]), "{open}");
    let pending: Vec<_> = (2..10).map(|i| format!("receipt task {i}")).collect();
    assert_eq!(open["pending"], json!(pending), "{open}");
    assert!(open.get("completed").is_none(), "{open}");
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

/// Receipts for large plans name a fixed window of open items, work in
/// progress first, and count the rest instead of growing with the plan.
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
    let pending: Vec<_> = (0..9).map(|i| format!("large task {i}")).collect();
    assert_eq!(receipt["open"]["pending"], json!(pending), "{receipt}");
    assert_eq!(receipt["open_more"], 30, "{receipt}");
}
