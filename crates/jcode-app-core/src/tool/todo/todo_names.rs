//! Model-facing names are resolved at the tool boundary. Storage and swarm keep IDs.
use super::*;

/// Keep the existing leniency for providers that stringify tool arguments.
/// Item fields where an explicit null is a documented "clear" instruction.
const NULL_CLEARS: &[&str] = &[
    "lane_dependencies",
    "lane_after",
    "lane_speed",
    "lane_profile",
    "requires_user_auth",
    "waiting_on",
];

pub(super) fn normalize_containers(input: &mut Value) {
    *input = normalize_todo_input(std::mem::take(input));
    // A stringified `phases` (including the literal "null") is the same
    // provider quirk `normalize_todo_input` already absorbs for `todos`.
    if let Some(phases) = input.get_mut("phases")
        && let Value::String(raw) = phases
    {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            *phases = Value::Null;
        } else if let Ok(parsed @ (Value::Array(_) | Value::Null)) =
            serde_json::from_str::<Value>(trimmed)
        {
            *phases = parsed;
        }
    }
    for key in ["update", "add", "remove", "cancel"] {
        let Some(value) = input.get_mut(key) else {
            continue;
        };
        if let Value::String(raw) = value {
            if raw.trim().is_empty() {
                *value = Value::Null;
            } else if let Ok(parsed) = serde_json::from_str::<Value>(raw.trim()) {
                *value = parsed;
            }
        }
        if value.is_object() {
            *value = Value::Array(vec![std::mem::take(value)]);
        }
        if key != "remove"
            && let Some(items) = value.as_array_mut()
        {
            for item in items {
                if let Value::String(raw) = item
                    && let Ok(parsed @ Value::Object(_)) = serde_json::from_str::<Value>(raw.trim())
                {
                    *item = parsed;
                }
                // Strict-schema providers send every optional field as null.
                // Null means "omitted" except where it documents a clear.
                if let Some(fields) = item.as_object_mut() {
                    fields.retain(|key, value| {
                        !value.is_null() || NULL_CLEARS.contains(&key.as_str())
                    });
                }
            }
        }
    }
}

fn task_name(todo: &Value) -> Option<&str> {
    todo.get("content").and_then(Value::as_str)
}

fn task_lane(todo: &Value) -> Option<&str> {
    todo.get("group")
        .or_else(|| todo.get("lane"))
        .and_then(Value::as_str)
}

fn task_phase(todo: &Value) -> Option<u64> {
    todo.get("stage")
        .or_else(|| todo.get("phase"))
        .or_else(|| todo.get("wave"))
        .and_then(Value::as_u64)
}

fn lane_label(todo: &Value) -> String {
    let lane = task_lane(todo).unwrap_or("(no lane)");
    match task_phase(todo) {
        Some(phase) => format!("lane {lane:?} (phase {phase})"),
        None => format!("lane {lane:?}"),
    }
}

fn matching_name<'a>(todos: &'a [Value], name: &'a str) -> impl Iterator<Item = &'a Value> {
    todos
        .iter()
        .filter(move |todo| task_name(todo) == Some(name))
}

fn find_target<'a>(
    todos: &'a [Value],
    name: &str,
    lane: Option<&str>,
    phase: Option<u64>,
) -> Result<Option<&'a Value>> {
    let mut matches = todos.iter().filter(|todo| {
        task_name(todo) == Some(name)
            && lane.is_none_or(|lane| task_lane(todo) == Some(lane))
            && phase.is_none_or(|phase| task_phase(todo) == Some(phase))
    });
    let first = matches.next();
    if let (Some(todo), Some(other)) = (first, matches.next()) {
        bail!(
            "ambiguous todo name {name:?} in {} and {}; select by lane (and phase if needed) with update/rename_to or cancel",
            lane_label(todo),
            lane_label(other),
        );
    }
    Ok(first)
}

pub(super) fn resolve_target<'a>(
    todos: &'a [Value],
    name: &str,
    lane: Option<&str>,
    phase: Option<u64>,
) -> Result<&'a Value> {
    find_target(todos, name, lane, phase)?.ok_or_else(|| {
        let place = match (lane, phase) {
            (Some(lane), Some(phase)) => format!(" in lane {lane:?} (phase {phase})"),
            (Some(lane), None) => format!(" in lane {lane:?}"),
            (None, Some(phase)) => format!(" in phase {phase}"),
            (None, None) => String::new(),
        };
        anyhow::anyhow!("unknown todo name {name:?}{place}. Call `todo` without edits, then copy the exact name and, if needed, lane and phase shown. For new work, use `add` instead.")
    })
}

pub(super) fn task_id(todo: &Value) -> Result<&str> {
    todo.get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("stored todo {:?} has no internal ID", task_name(todo)))
}

fn resolve_name<'a>(todos: &'a [Value], name: &str) -> Result<&'a str> {
    let name = if matching_name(todos, name).next().is_some() {
        name
    } else {
        name.trim()
    };
    task_id(resolve_target(todos, name, None, None)?)
}

fn normalize_item(
    item: &mut Value,
    previous: &[Value],
    lane: Option<&str>,
    phase: Option<u64>,
) -> Result<bool> {
    let Some(fields) = item.as_object_mut() else {
        return Ok(false);
    };
    let Some(name) = fields.remove("name") else {
        return Ok(false);
    };
    let name = name
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow::anyhow!("todo name must be a nonempty string"))?;
    if fields.contains_key("id") || fields.contains_key("content") || fields.contains_key("details")
    {
        bail!("use name/description without id/content/details for named todos");
    }
    let mut matches = matching_name(previous, name);
    let mut existing = matches.next();
    if matches.next().is_some() {
        existing = find_target(previous, name, lane, phase)?;
    }
    let id = existing.map(task_id).transpose()?.map_or_else(
        || format!("todo_{}", uuid::Uuid::new_v4().simple()),
        str::to_owned,
    );
    fields.insert("id".into(), json!(id));
    fields.insert("content".into(), json!(name));
    if let Some(description) = fields.remove("description") {
        fields.insert("details".into(), description);
    }
    Ok(true)
}

fn resolve_dependencies(value: &mut Value, catalog: &[Value]) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    let names = value
        .as_array_mut()
        .ok_or_else(|| anyhow::anyhow!("todo prerequisites must be an array of names"))?;
    for name in names {
        let id = resolve_name(
            catalog,
            name.as_str()
                .ok_or_else(|| anyhow::anyhow!("todo prerequisite must be a name string"))?,
        )?;
        *name = json!(id);
    }
    Ok(())
}

/// Accept legacy calls unchanged, but never expose legacy keys in the schema.
/// Name-based references are resolved before the existing atomic patch pipeline.
pub(super) fn normalize_public_input(input: &mut Value, previous: &[Value]) -> Result<()> {
    normalize_containers(input);
    // Public dependency names differ from the persisted legacy representation.
    fn rename_field(value: &mut Value, public: &str, internal: &str) -> Result<()> {
        if let Some(fields) = value.as_object_mut() {
            if fields.contains_key(public) && fields.contains_key(internal) {
                bail!("use {public}, not both {public} and {internal}");
            }
            if let Some(dependencies) = fields.remove(public) {
                fields.insert(internal.into(), dependencies);
            }
        }
        Ok(())
    }
    if let Some(phases) = input.get_mut("phases").and_then(Value::as_array_mut) {
        for phase in phases {
            if let Some(lanes) = phase.get_mut("lanes").and_then(Value::as_array_mut) {
                for lane in lanes {
                    rename_field(lane, "dependencies", "after")?;
                }
            }
        }
    }
    for key in ["todos", "add", "update"] {
        if let Some(items) = input.get_mut(key).and_then(Value::as_array_mut) {
            for item in items {
                rename_field(item, "lane_dependencies", "lane_after")?;
            }
        }
    }
    let mut catalog = previous.to_vec();
    let mut named = false;
    let mut replacement = Vec::new();
    if let Some(phases) = input.get_mut("phases").and_then(Value::as_array_mut) {
        for phase in phases {
            let number = phase.get("phase").and_then(Value::as_u64);
            if let Some(lanes) = phase.get_mut("lanes").and_then(Value::as_array_mut) {
                for lane in lanes {
                    let name = lane
                        .get("lane")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .map(str::to_owned);
                    if let Some(items) = lane.get_mut("items").and_then(Value::as_array_mut) {
                        for item in items {
                            named |= normalize_item(item, previous, name.as_deref(), number)?;
                            replacement.push(item.clone());
                        }
                    }
                }
            }
        }
        catalog = replacement;
    } else if let Some(items) = input.get_mut("todos").and_then(Value::as_array_mut) {
        for item in items.iter_mut() {
            let lane = task_lane(item).map(str::to_owned);
            let phase = task_phase(item);
            named |= normalize_item(item, previous, lane.as_deref(), phase)?;
        }
        catalog = items.clone();
    }
    if let Some(adds) = input.get_mut("add").and_then(Value::as_array_mut) {
        for item in adds {
            named |= normalize_item(item, &[], None, None)?;
            catalog.push(item.clone());
        }
    }
    if let Some(updates) = input.get("update").and_then(Value::as_array) {
        named |= updates.iter().any(|item| item.get("name").is_some());
    }
    // remove has no item object, so distinguish the public form from legacy IDs.
    if let Some(removes) = input.get("remove").and_then(Value::as_array) {
        named |= removes.iter().filter_map(Value::as_str).any(|name| {
            previous.iter().any(|todo| task_name(todo) == Some(name))
                || !previous
                    .iter()
                    .any(|todo| todo.get("id").and_then(Value::as_str) == Some(name))
        });
    }
    if !named {
        return Ok(());
    }
    if let Some(phases) = input.get_mut("phases").and_then(Value::as_array_mut) {
        for phase in phases {
            if let Some(lanes) = phase.get_mut("lanes").and_then(Value::as_array_mut) {
                for lane in lanes {
                    if let Some(after) = lane.get_mut("after") {
                        resolve_dependencies(after, &catalog)?;
                    }
                }
            }
        }
    }
    for key in ["todos", "add"] {
        if let Some(items) = input.get_mut(key).and_then(Value::as_array_mut) {
            for item in items {
                if let Some(after) = item.get_mut("lane_after") {
                    resolve_dependencies(after, &catalog)?;
                }
                if key == "add"
                    && let Some(after) = item.get_mut("after").filter(|value| !value.is_null())
                {
                    *after = json!(resolve_name(
                        &catalog,
                        after
                            .as_str()
                            .ok_or_else(|| anyhow::anyhow!("after must be a todo name"))?
                    )?);
                }
            }
        }
    }
    // All references use names at the beginning of the call, plus additions.
    // Renaming a prerequisite never changes its stored dependency identity.
    if let Some(updates) = input.get_mut("update").and_then(Value::as_array_mut) {
        for update in updates {
            let Some(fields) = update.as_object_mut() else {
                continue;
            };
            if let Some(name) = fields.remove("name") {
                if fields.contains_key("id")
                    || fields.contains_key("content")
                    || fields.contains_key("details")
                {
                    bail!("named updates must not include id/content/details");
                }
                let name = name
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("update name must be a string"))?;
                let id = if matching_name(previous, name).nth(1).is_some() {
                    validate_membership(fields)?;
                    let lane = fields.get("lane").and_then(Value::as_str);
                    let phase = fields.get("phase").and_then(Value::as_u64);
                    let id = task_id(resolve_target(previous, name, lane, phase)?)?;
                    fields.remove("lane");
                    fields.remove("phase");
                    id
                } else {
                    resolve_name(previous, name)?
                };
                fields.insert("id".into(), json!(id));
                if let Some(description) = fields.remove("description") {
                    fields.insert("details".into(), description);
                }
                if let Some(rename) = fields.remove("rename_to").filter(|value| !value.is_null()) {
                    let rename = rename
                        .as_str()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .ok_or_else(|| anyhow::anyhow!("rename_to must be a nonempty name"))?;
                    fields.insert("content".into(), json!(rename));
                }
                if let Some(after) = fields.get_mut("lane_after") {
                    resolve_dependencies(after, &catalog)?;
                }
            }
        }
    }
    if let Some(removes) = input.get_mut("remove").and_then(Value::as_array_mut) {
        for name in removes {
            *name = json!(resolve_name(
                previous,
                name.as_str()
                    .ok_or_else(|| anyhow::anyhow!("remove entries must be todo names"))?
            )?);
        }
    }
    Ok(())
}

pub(super) fn reject_new_duplicates(previous: &[Value], next: &[Value]) -> Result<()> {
    fn name_at_address(todo: &Value) -> (Option<&str>, Option<&str>, Option<u64>) {
        (task_name(todo), task_lane(todo), task_phase(todo))
    }
    let original: HashMap<_, _> = previous
        .iter()
        .filter_map(|todo| todo["id"].as_str().map(|id| (id, name_at_address(todo))))
        .collect();
    let mut names = HashMap::new();
    for todo in next {
        let Some(name) = task_name(todo) else {
            continue;
        };
        let id = todo["id"].as_str();
        let remained = id
            .and_then(|id| original.get(id))
            .is_some_and(|entry| *entry == name_at_address(todo));
        if let Some((first, first_remained)) = names.insert(name, (todo, remained))
            && !(first_remained && remained && first["id"].as_str() != id)
        {
            bail!(
                "duplicate todo name {name:?} in {} and {}. Use a unique name for new work. To edit the existing todo, send `update: [{{\"name\":{name:?},\"status\":\"in_progress\"}}]` instead of `add`; include `lane` and `phase` if the name already occurs twice.",
                lane_label(first),
                lane_label(todo),
            );
        }
    }
    Ok(())
}

pub(super) fn public_todos(todos: &[TodoItem]) -> Result<Vec<Value>> {
    let mut items = todos
        .iter()
        .map(serde_json::to_value)
        .collect::<serde_json::Result<Vec<_>>>()?;
    for item in &mut items {
        let fields = item
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("Serialized todo must be an object"))?;
        fields.remove("id");
        if let Some(name) = fields.remove("content") {
            fields.insert("name".into(), name);
        }
        if let Some(description) = fields.remove("details") {
            fields.insert("description".into(), description);
        }
        if let Some(after) = fields.get_mut("lane_after").and_then(Value::as_array_mut) {
            for id in after {
                if let Some(todo) = todos
                    .iter()
                    .find(|todo| Some(todo.id.as_str()) == id.as_str())
                {
                    *id = json!(todo.content);
                }
            }
        }
        if let Some(dependencies) = fields.remove("lane_after") {
            fields.insert("lane_dependencies".into(), dependencies);
        }
    }
    Ok(items)
}
