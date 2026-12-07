use super::names;
use crate::todo::{TodoGoal, TodoGoalChange, TodoItem, TodoPlan, is_incomplete_todo};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Open items named in a receipt, in progress first, then in plan order. The
/// rest are counted.
const OPEN_ITEMS_SHOWN: usize = 10;
/// Lane label for changes a writer made without one.
const UNGROUPED: &str = "(no lane)";

pub(super) struct Snapshot<'a> {
    pub rows: &'a [TodoItem],
    pub plan: &'a TodoPlan,
    pub goals: &'a [TodoGoal],
}

impl<'a> Snapshot<'a> {
    pub(super) fn new(rows: &'a [TodoItem], plan: &'a TodoPlan, goals: &'a [TodoGoal]) -> Self {
        Self { rows, plan, goals }
    }
}

/// Everything a receipt diffs against.
pub(super) struct Receipt<'a> {
    pub session: &'a str,
    /// The plan the model last read, and the baseline for this delta.
    pub seen: &'a [TodoItem],
    /// The store when this call started. A row this differs on is this call's
    /// own change; a row that differs from `seen` only is another writer's.
    pub before: &'a [TodoItem],
    pub seen_plan: &'a TodoPlan,
    /// Goal groups this call changed or the model passed in. Every other group
    /// stays in the snapshot instead of being resent.
    pub goal_groups: &'a HashSet<Option<String>>,
    pub after: Snapshot<'a>,
    pub full: &'a str,
}

pub(super) fn render(input: Receipt<'_>) -> Result<Option<String>> {
    let Receipt {
        session,
        seen,
        before,
        seen_plan,
        goal_groups,
        after,
        full,
    } = input;
    let seen_public = public_map(seen)?;
    let before_public = public_map(before)?;
    let after_public = names::public_todos(after.rows)?;
    let after_map: HashMap<&str, &Value> = after
        .rows
        .iter()
        .map(|row| row.id.as_str())
        .zip(&after_public)
        .collect();
    // Only this call's rows are echoed. A field that did not change since the
    // call started is not resent.
    let mut changed = Vec::new();
    let mut own: HashSet<&str> = HashSet::new();
    for (row, public) in after.rows.iter().zip(&after_public) {
        let at_call = before_public.get(row.id.as_str());
        if at_call.is_some_and(|at_call| at_call == public) {
            continue;
        }
        own.insert(row.id.as_str());
        changed.push(compact_change(at_call, public));
    }
    // Renaming a row removes its old public identity. A stable storage id is
    // not a name the model can use on the next todo call.
    let mut removed = Vec::new();
    for row in before {
        let Some(public) = before_public.get(row.id.as_str()) else {
            continue;
        };
        // A row another writer added and this call dropped was never named to
        // the model, so it is not a removal from the model's picture.
        if !seen_public.contains_key(row.id.as_str()) {
            continue;
        }
        match after_map.get(row.id.as_str()).copied() {
            None => removed.push(name_of(public)),
            Some(new) if new.get("name") != public.get("name") => removed.push(name_of(public)),
            _ => {}
        }
    }
    // Another writer's changes reach the model as a per-lane count. The rows
    // themselves stay one read_result away, and echoing all of them is what
    // made a long session's receipts grow with its plan.
    let mut other_lanes: BTreeMap<&str, usize> = BTreeMap::new();
    let touched = |id: &str| {
        own.contains(id) || (before_public.contains_key(id) && !after_map.contains_key(id))
    };
    let mut ids: HashSet<&str> = seen_public.keys().copied().collect();
    ids.extend(before_public.keys().copied());
    for id in ids {
        let at_view = seen_public.get(id);
        let at_call = before_public.get(id);
        // A row this call changed, renamed or deleted is this call's change,
        // not another writer's, even when its old identity is gone.
        if at_view == at_call || touched(id) {
            continue;
        }
        let lane = after_map
            .get(id)
            .copied()
            .or(at_call)
            .or(at_view)
            .and_then(|public| public.get("group"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|group| !group.is_empty())
            .unwrap_or(UNGROUPED);
        *other_lanes.entry(lane).or_default() += 1;
    }
    let old_order = seen
        .iter()
        .filter(|row| after_map.contains_key(row.id.as_str()))
        .map(|row| &row.id);
    let new_order = after
        .rows
        .iter()
        .filter(|row| seen_public.contains_key(row.id.as_str()))
        .map(|row| &row.id);
    let mut fields =
        json!({"changed":changed,"removed":removed,"plan_changed":seen_plan != after.plan});
    if !other_lanes.is_empty() {
        fields["other_lanes"] = json!(other_lanes);
    }
    if !old_order.eq(new_order) {
        fields["order_changed"] = json!(true);
    }
    // The plan reminder carries open items. A receipt names only the open items
    // this call touched, so its size does not follow the plan.
    let mut open_rows: Vec<&TodoItem> = after
        .rows
        .iter()
        .filter(|row| own.contains(row.id.as_str()) && is_incomplete_todo(row))
        .collect();
    // Work in progress comes first, then the rest in plan order.
    open_rows
        .sort_by_key(|row| crate::todo::canonical_todo_status(&row.status) != Some("in_progress"));
    let open_total = after
        .rows
        .iter()
        .filter(|row| is_incomplete_todo(row))
        .count();
    let mut open = serde_json::Map::new();
    let shown = open_rows.len().min(OPEN_ITEMS_SHOWN);
    for row in &open_rows[..shown] {
        let names = open.entry(row.status.clone()).or_insert_with(|| json!([]));
        if let Some(names) = names.as_array_mut() {
            names.push(json!(row.content));
        }
    }
    fields["open"] = Value::Object(open);
    if open_total > shown {
        fields["open_more"] = json!(open_total - shown);
    }
    // Keep plan and goal updates and diagnostics. Only the row array, the
    // unchanged goals and the repeated plan are replaced by the receipt and
    // the full snapshot handle.
    let mut array = serde_json::Deserializer::from_str(full).into_iter::<Vec<Value>>();
    array.next().context("todo output is missing rows")??;
    let mut tail = &full[array.byte_offset()..];
    if let Some(plan) = tail.strip_prefix("\n\nPlan:\n") {
        let mut section = serde_json::Deserializer::from_str(plan).into_iter::<Value>();
        section.next().context("todo output is missing plan")??;
        tail = &plan[section.byte_offset()..];
    }
    let tail = tail.replace(&format!("\n\n{}", super::output::TODO_COMPACT_GUIDANCE), "");
    let tail = trim_goals(&tail, goal_groups)?;
    let receipt =
        |body: &Value| format!("Todo delta:\n{body}\nUse read_result to open the snapshot.{tail}");
    // A handle is fixed-width. Skip the artifact write for small
    // updates whose ordinary echo is already shorter than the receipt.
    fields["snapshot"] = json!(format!("result:{}", "0".repeat(64)));
    if receipt(&fields).len() >= full.len() {
        return Ok(None);
    }
    let snapshot = json!({"todos":after_public,"plan":after.plan,"goals":after.goals});
    let descriptor = crate::tool::result_artifact::save(session, &snapshot.to_string(), None)?;
    fields["snapshot"] = descriptor["handle"].clone();
    Ok(Some(receipt(&fields)))
}

/// Goal groups a receipt may echo: those this call reassessed, plus those the
/// model passed in. Every other assessment was already sent or is unchanged.
pub(super) fn goal_echo(
    changes: &[TodoGoalChange],
    incoming: Option<&[TodoGoal]>,
) -> HashSet<Option<String>> {
    let mut groups = HashSet::new();
    for change in changes {
        if let Some(after) = change.after.as_ref() {
            groups.insert(super::todo_telemetry::goal_group_key(
                after.group.as_deref(),
            ));
        }
    }
    for goal in incoming.unwrap_or_default() {
        groups.insert(super::todo_telemetry::goal_group_key(goal.group.as_deref()));
    }
    groups
}

fn public_map(rows: &[TodoItem]) -> Result<HashMap<&str, Value>> {
    Ok(rows
        .iter()
        .map(|row| row.id.as_str())
        .zip(names::public_todos(rows)?)
        .collect())
}

fn name_of(public: &Value) -> Value {
    public.get("name").cloned().unwrap_or(Value::Null)
}

/// A changed row carries its identity, its status, and only the fields whose
/// value changed since the call started.
fn compact_change(before: Option<&Value>, after: &Value) -> Value {
    let Some(after_fields) = after.as_object() else {
        return after.clone();
    };
    let before_fields = before.and_then(Value::as_object);
    let mut out = serde_json::Map::new();
    for (field, value) in after_fields {
        if super::output::COMPACT_ECHO_DROPPED_TODO_FIELDS.contains(&field.as_str()) {
            continue;
        }
        let differs = before_fields
            .and_then(|fields| fields.get(field))
            .is_none_or(|old| old != value);
        if matches!(field.as_str(), "name" | "status") || differs {
            out.insert(field.clone(), value.clone());
        }
    }
    Value::Object(out)
}

/// Replace the full goal array with the groups this call changed or the model
/// passed in, then count the rest once. Unchanged groups stay in the snapshot.
fn trim_goals(tail: &str, groups: &HashSet<Option<String>>) -> Result<String> {
    let Some(start) = tail.find("\n\nGoals:\n") else {
        return Ok(tail.to_string());
    };
    let body_start = start + "\n\nGoals:\n".len();
    let body = &tail[body_start..];
    let mut stream = serde_json::Deserializer::from_str(body).into_iter::<Vec<Value>>();
    let items = match stream.next() {
        Some(Ok(items)) => items,
        _ => return Ok(tail.to_string()),
    };
    let end = body_start + stream.byte_offset();
    let kept: Vec<&Value> = items
        .iter()
        .filter(|item| groups.contains(&goal_key(item)))
        .collect();
    let unchanged = items.len() - kept.len();
    let mut out = String::with_capacity(tail.len());
    out.push_str(&tail[..start]);
    if !kept.is_empty() {
        out.push_str("\n\nGoals:\n");
        out.push_str(&json_lines(&kept)?);
    }
    out.push_str(&tail[end..]);
    if unchanged > 0 {
        let plural = if unchanged == 1 { "" } else { "s" };
        out.push_str(&format!("\n\n{unchanged} other goal{plural} unchanged"));
    }
    Ok(out)
}

fn goal_key(goal: &Value) -> Option<String> {
    goal.get("group")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|group| !group.is_empty())
        .map(str::to_string)
}

/// One JSON object per line, the same shape the compact echo uses.
fn json_lines(items: &[&Value]) -> Result<String> {
    if items.is_empty() {
        return Ok("[]".to_string());
    }
    let lines = items
        .iter()
        .map(serde_json::to_string)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(format!("[\n{}\n]", lines.join(",\n")))
}
