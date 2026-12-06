use super::names;
use crate::todo::{TodoGoal, TodoItem, TodoPlan};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::HashMap;

/// Open items named in a receipt, in progress first, then in plan order. The
/// rest are counted.
const OPEN_ITEMS_SHOWN: usize = 10;

pub(super) struct Snapshot<'a> {
    pub rows: &'a [TodoItem],
    pub plan: &'a TodoPlan,
    pub goals: &'a [TodoGoal],
}

pub(super) fn render(
    session: &str,
    previous: &[TodoItem],
    old_plan: &TodoPlan,
    after: Snapshot<'_>,
    full: &str,
) -> Result<Option<String>> {
    let old_map: HashMap<_, _> = previous
        .iter()
        .map(|row| row.id.as_str())
        .zip(names::public_todos(previous)?)
        .collect();
    let new_map: HashMap<_, _> = after
        .rows
        .iter()
        .map(|row| (row.id.as_str(), row))
        .collect();
    let public = names::public_todos(after.rows)?;
    let mut changed = Vec::new();
    for (row, public) in after.rows.iter().zip(&public) {
        if old_map.get(row.id.as_str()) != Some(public) {
            let mut public = public.clone();
            for field in super::output::COMPACT_ECHO_DROPPED_TODO_FIELDS {
                if let Some(object) = public.as_object_mut() {
                    object.remove(*field);
                }
            }
            changed.push(public);
        }
    }
    // Renaming a row removes its old public identity. A stable storage id is
    // not a name the model can use on the next todo call.
    let removed: Vec<_> = previous
        .iter()
        .filter_map(|old| {
            let unchanged_name = new_map
                .get(old.id.as_str())
                .is_some_and(|new| new.content == old.content);
            (!unchanged_name).then_some(&old.content)
        })
        .collect();
    let old_order = previous
        .iter()
        .filter(|row| new_map.contains_key(row.id.as_str()))
        .map(|row| &row.id);
    let new_order = after
        .rows
        .iter()
        .filter(|row| old_map.contains_key(row.id.as_str()))
        .map(|row| &row.id);
    let mut fields =
        json!({"changed":changed,"removed":removed,"plan_changed":old_plan != after.plan});
    if !old_order.eq(new_order) {
        fields["order_changed"] = json!(true);
    }
    // The next open items let a model that reads only the newest result pick
    // its next step without folding earlier receipts or opening the snapshot.
    // A fixed window keeps receipts for large plans from growing with the plan.
    let mut incomplete: Vec<_> = after
        .rows
        .iter()
        .filter(|row| crate::todo::is_incomplete_todo(row))
        .collect();
    // Work in progress comes first, then the rest in plan order.
    incomplete
        .sort_by_key(|row| crate::todo::canonical_todo_status(&row.status) != Some("in_progress"));
    let mut open = serde_json::Map::new();
    for row in incomplete.iter().take(OPEN_ITEMS_SHOWN) {
        let names = open.entry(row.status.clone()).or_insert_with(|| json!([]));
        if let Some(names) = names.as_array_mut() {
            names.push(json!(row.content));
        }
    }
    fields["open"] = Value::Object(open);
    if incomplete.len() > OPEN_ITEMS_SHOWN {
        fields["open_more"] = json!(incomplete.len() - OPEN_ITEMS_SHOWN);
    }
    // Keep all goal progress updates and diagnostics. Only the row array and
    // repeated plan are replaced by the receipt and full snapshot handle.
    let mut array = serde_json::Deserializer::from_str(full).into_iter::<Vec<Value>>();
    array.next().context("todo output is missing rows")??;
    let mut tail = &full[array.byte_offset()..];
    if let Some(plan) = tail.strip_prefix("\n\nPlan:\n") {
        let mut section = serde_json::Deserializer::from_str(plan).into_iter::<Value>();
        section.next().context("todo output is missing plan")??;
        tail = &plan[section.byte_offset()..];
    }
    let tail = tail.replace(&format!("\n\n{}", super::output::TODO_COMPACT_GUIDANCE), "");
    let receipt =
        |body: &Value| format!("Todo delta:\n{body}\nUse read_result to open the snapshot.{tail}");
    // A handle is fixed-width. Skip the artifact write for small
    // updates whose ordinary echo is already shorter than the receipt.
    fields["snapshot"] = json!(format!("result:{}", "0".repeat(64)));
    if receipt(&fields).len() >= full.len() {
        return Ok(None);
    }
    let snapshot = json!({"todos":public,"plan":after.plan,"goals":after.goals});
    let descriptor = crate::tool::result_artifact::save(session, &snapshot.to_string(), None)?;
    fields["snapshot"] = descriptor["handle"].clone();
    Ok(Some(receipt(&fields)))
}
