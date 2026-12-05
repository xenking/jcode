use super::*;

pub(crate) const TODO_COMPACT_GUIDANCE: &str =
    "(Descriptions and history omitted; call todo with no changes to read them.)";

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
