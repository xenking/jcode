use super::*;

pub(crate) const TODO_COMPACT_GUIDANCE: &str =
    "(Descriptions and history omitted; call todo with no changes to read them.)";

pub(super) fn model_view_path(session_id: &str) -> Option<std::path::PathBuf> {
    use crate::todo::store::{TodoFile, is_safe_session_id, todo_file_path};
    if !is_safe_session_id(session_id) {
        return None;
    }
    let home = crate::storage::jcode_dir();
    match home {
        Ok(home) => Some(todo_file_path(&home, session_id, TodoFile::ModelView)),
        Err(error) => {
            crate::logging::warn(&format!("Could not locate todo model view: {error:#}"));
            None
        }
    }
}

pub(crate) fn invalidate_model_view(session_id: &str) -> Result<()> {
    use crate::todo::store::{TodoFile, is_safe_session_id, todo_file_path};

    anyhow::ensure!(
        is_safe_session_id(session_id),
        "invalid todo model view session id"
    );
    let home = crate::storage::jcode_dir()?;
    match std::fs::remove_file(todo_file_path(&home, session_id, TodoFile::ModelView)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// The plan as the model last saw it in a todo result. Delta receipts diff
/// against this, not against the store before the call, so changes made by
/// other writers (lane sync, coordinator assignments) since that result still
/// reach the model.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct ModelView {
    pub todos: Vec<TodoItem>,
    pub plan: TodoPlan,
}

/// `None` until the model has seen a todo result in this session. An
/// unreadable file counts as unseen, which costs one full echo.
pub(super) fn load_model_view(path: &std::path::Path) -> Option<ModelView> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            crate::logging::warn(&format!("Could not read todo model view: {error}"));
            return None;
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(view) => Some(view),
        Err(error) => {
            crate::logging::warn(&format!("Ignoring unreadable todo model view: {error}"));
            None
        }
    }
}

pub(super) fn remember_model_view(path: &std::path::Path, todos: &[TodoItem], plan: &TodoPlan) {
    let view = ModelView {
        todos: todos.to_vec(),
        plan: plan.clone(),
    };
    if let Err(error) = crate::storage::write_json_cache(path, &view) {
        crate::logging::warn(&format!("Could not save todo model view: {error:#}"));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TodoEcho {
    Full,
    Compact,
}

/// Fields a compact echo drops from each serialized todo, plan and goal.
pub(super) const COMPACT_ECHO_DROPPED_TODO_FIELDS: &[&str] = &["description", "confidence_history"];

fn strip_history_fields(value: &mut Value) {
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|key, _| !key.ends_with("_history"));
    }
}

/// One JSON object per line: valid JSON for the card parser, without the
/// indentation that pretty printing spends on every field.
fn json_lines(items: &[Value]) -> Result<String> {
    if items.is_empty() {
        return Ok("[]".to_string());
    }
    let lines = items
        .iter()
        .map(serde_json::to_string)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(format!("[\n{}\n]", lines.join(",\n")))
}

fn render_todos(todos: &[TodoItem], echo: TodoEcho) -> Result<(String, bool)> {
    let mut items = names::public_todos(todos)?;
    let mut omitted_descriptions = false;
    if echo == TodoEcho::Compact {
        for item in &mut items {
            if let Some(fields) = item.as_object_mut() {
                omitted_descriptions |= fields.contains_key("description");
                for field in COMPACT_ECHO_DROPPED_TODO_FIELDS {
                    fields.remove(*field);
                }
            }
        }
    }
    Ok((json_lines(&items)?, omitted_descriptions))
}

fn render_section<T: serde::Serialize>(value: &T, echo: TodoEcho) -> Result<String> {
    let mut value = serde_json::to_value(value)?;
    match echo {
        TodoEcho::Full => Ok(serde_json::to_string_pretty(&value)?),
        TodoEcho::Compact => {
            if let Some(items) = value.as_array_mut() {
                items.iter_mut().for_each(strip_history_fields);
                json_lines(items)
            } else {
                strip_history_fields(&mut value);
                Ok(serde_json::to_string(&value)?)
            }
        }
    }
}

pub(super) fn build_todo_output(
    todos: &[TodoItem],
    plan: &TodoPlan,
    goals: &[TodoGoal],
    plan_change: Option<TodoPlanChange>,
    goal_changes: Option<Vec<TodoGoalChange>>,
    continuations: impl IntoIterator<Item = String>,
    echo: TodoEcho,
) -> Result<ToolOutput> {
    let remaining = todos
        .iter()
        .filter(|todo| todo.status != "completed")
        .count();
    let (mut text, omitted_descriptions) = render_todos(todos, echo)?;
    if *plan != TodoPlan::default() {
        text.push_str("\n\nPlan:\n");
        text.push_str(&render_section(plan, echo)?);
    }
    if !goals.is_empty() {
        text.push_str("\n\nGoals:\n");
        text.push_str(&render_section(&goals, echo)?);
    }
    if let Some(plan_change) = plan_change.as_ref() {
        text.push_str("\n\nPlan updates:\n");
        text.push_str(&render_section(plan_change, echo)?);
    }
    if let Some(goal_changes) = goal_changes.as_ref().filter(|changes| !changes.is_empty()) {
        text.push_str("\n\nGoal updates:\n");
        text.push_str(&render_section(goal_changes, echo)?);
    }
    if omitted_descriptions {
        text.push_str("\n\n");
        text.push_str(TODO_COMPACT_GUIDANCE);
    }
    for continuation in continuations {
        text.push_str("\n\n");
        text.push_str(&continuation);
    }
    let mut metadata = json!({"todos": todos, "plan": plan, "goals": goals});
    if let Some(plan_change) = plan_change {
        metadata["plan_update"] = serde_json::to_value(plan_change)?;
    }
    if let Some(goal_changes) = goal_changes.filter(|changes| !changes.is_empty()) {
        metadata["goal_updates"] = serde_json::to_value(goal_changes)?;
    }
    Ok(ToolOutput::new(text)
        .with_title(format!("{} todos", remaining))
        .with_metadata(metadata))
}
