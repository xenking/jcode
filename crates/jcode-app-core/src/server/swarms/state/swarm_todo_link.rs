//! Link the coordinator's session todos to the swarm plan.
//!
//! The todo list is the single source of truth for what the coordinator is
//! doing. Two directions:
//!
//! * Todos -> plan: [`plan_items_from_todos`] turns each lane of open todos
//!   into one plan item (`lane:<stage>:<group>`), so one agent owns a lane.
//!   Stages become default dependencies. Optional lane prerequisites name
//!   individual todo IDs, without requiring model-written plan `blocked_by` ids.
//! * Assignment: [`link_assignment`] tags the lane's todos with the worker and
//!   seeds the worker's own todo list with the lane. From then on every save
//!   on either side mirrors into the other (see `todo::link_worker_lane`).
//! * Plan -> todos: [`sync_plan`] completes a lane's todos when its plan item
//!   completes.
//!
//! Hand-written plan items (not `lane:` ids) still match todos by id, then by
//! trimmed case-insensitive content.

use crate::plan::PlanItem;
use crate::todo::TodoItem;

/// Bounded handoff snapshot from the worker's canonical, lane-synced todos.
/// Include incomplete tasks even when the worker's runtime status is ready.
pub(super) fn completion_lane_plan(todos: &[TodoItem]) -> Option<String> {
    if todos.is_empty() {
        return None;
    }
    let refs: Vec<_> = todos.iter().collect();
    let mut lines = Vec::new();
    for stage in crate::todo::stages::stage_layout(&refs) {
        for lane in stage.lanes {
            if lines.len() >= 48 {
                lines.push("… additional lanes omitted (see plan_status)".to_string());
                return Some(lines.join("\n"));
            }
            let completed = lane
                .items
                .iter()
                .filter(|&&i| todos[i].status == "completed")
                .count();
            let phase = stage
                .number
                .map(|n| format!("Phase {n} · "))
                .unwrap_or_default();
            lines.push(format!(
                "{phase}{}: {completed}/{} completed",
                jcode_swarm_core::truncate_detail(lane.group.as_deref().unwrap_or("Tasks"), 80),
                lane.items.len()
            ));
            for &index in lane.items.iter().take(12) {
                let todo = &todos[index];
                lines.push(format!(
                    "- [{}] {}",
                    todo.status,
                    jcode_swarm_core::truncate_detail(
                        &todo.content.replace(['\n', '\r'], " "),
                        180
                    )
                ));
            }
            if lane.items.len() > 12 {
                lines.push(format!(
                    "- … {} more tasks (see plan_status)",
                    lane.items.len() - 12
                ));
            }
        }
    }
    Some(lines.join("\n"))
}

fn is_open(todo: &TodoItem) -> bool {
    !matches!(todo.status.as_str(), "completed" | "cancelled")
}

use crate::todo::stages::{LANE_ID_PREFIX, lane_id};

fn is_lane_task(task_id: &str) -> bool {
    task_id.starts_with(LANE_ID_PREFIX)
}

pub(super) fn check_lane_completion(worker: &str, task_id: &str) -> anyhow::Result<()> {
    if !is_lane_task(task_id) {
        return Ok(());
    }
    let todos = crate::todo::load_todos(worker).map_err(|error| {
        anyhow::anyhow!("Cannot verify assigned lane {task_id} for {worker}: {error:#}")
    })?;
    if let Some(todo) = todos
        .iter()
        .find(|todo| is_open(todo) && lane_id(todo) == task_id)
    {
        anyhow::bail!(
            "Worker ended its turn with an open lane todo: {}",
            todo.content
        );
    }
    Ok(())
}

/// Convert open todos into swarm plan items: one item per lane.
///
/// Layout comes from [`crate::todo::stages::stage_layout`]: stages run in
/// order, and inside a stage each group is a lane. A whole lane is one plan
/// item, so one agent owns it end to end and keeps its context; that agent's
/// own todo list is the lane. Every lane waits for every lane of the previous
/// stage unless it declares `lane_after` item prerequisites. Explicit
/// prerequisites replace the phase barrier, and their lane edges disappear
/// as soon as the specific items complete, not when their whole lanes finish.
/// Completed and cancelled todos are skipped; a lane with nothing open is
/// skipped and never blocks.
pub(crate) fn plan_items_from_todos(todos: &[TodoItem]) -> Vec<PlanItem> {
    let mut first_in_lane = std::collections::HashMap::new();
    let mut by_id = std::collections::HashMap::new();
    let mut open = Vec::new();
    for todo in todos {
        first_in_lane.entry(lane_id(todo)).or_insert(todo);
        by_id.entry(todo.id.as_str()).or_insert(todo);
        if is_open(todo) {
            open.push(todo);
        }
    }
    let mut items = Vec::new();
    let mut previous_stage: Vec<String> = Vec::new();
    for stage in crate::todo::stages::stage_layout(&open) {
        let mut this_stage = Vec::new();
        for lane in &stage.lanes {
            let lane_todos: Vec<&TodoItem> = lane.items.iter().map(|&i| open[i]).collect();
            let first = lane_todos[0];
            let id = lane_id(first);
            let prerequisites = first_in_lane[&id].lane_after.as_ref();
            let blocked_by = match prerequisites {
                None => previous_stage.clone(),
                Some(dependencies) => {
                    let mut blockers = Vec::new();
                    for dependency in dependencies {
                        let source = by_id.get(dependency.as_str()).copied();
                        if source.is_some_and(|todo| todo.status == "completed") {
                            continue;
                        }
                        let blocker = source
                            .filter(|todo| is_open(todo))
                            .map(lane_id)
                            .unwrap_or_else(|| format!("todo:{dependency}"));
                        if !blockers.contains(&blocker) {
                            blockers.push(blocker);
                        }
                    }
                    blockers
                }
            };
            let content = match &lane.group {
                Some(group) => format!(
                    "{group}: {}",
                    lane_todos
                        .iter()
                        .map(|todo| todo.content.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                None => first.content.clone(),
            };
            items.push(PlanItem {
                content,
                status: "queued".to_string(),
                priority: first.priority.clone(),
                id: id.clone(),
                subsystem: lane.group.clone(),
                file_scope: Vec::new(),
                blocked_by,
                assigned_to: None,
            });
            this_stage.push(id);
        }
        previous_stage = this_stage;
    }
    items
}

/// The coordinator's open todos that make up plan lane `task_id`, in order.
fn lane_todos_mut<'a>(todos: &'a mut [TodoItem], task_id: &str) -> Vec<&'a mut TodoItem> {
    todos
        .iter_mut()
        .filter(|todo| is_open(todo) && lane_id(todo) == task_id)
        .collect()
}

fn normalize(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn find_todo<'a>(
    todos: &'a mut [TodoItem],
    task_id: &str,
    content: &str,
) -> Option<&'a mut TodoItem> {
    // Content must always match: ids alone are not trustworthy because hand
    // written plans and todo lists both tend to use "1", "2", ... and an id
    // collision would silently complete an unrelated todo. The id only breaks
    // ties between todos with identical text.
    let wanted = normalize(content);
    if wanted.is_empty() {
        return None;
    }
    let index = todos
        .iter()
        .position(|todo| todo.id == task_id && normalize(&todo.content) == wanted)
        .or_else(|| {
            todos
                .iter()
                .position(|todo| normalize(&todo.content) == wanted)
        })?;
    todos.get_mut(index)
}

/// Pure update used by [`link_assignment`]. Returns true when `todos` changed.
pub(crate) fn apply_assignment(
    todos: &mut [TodoItem],
    task_id: &str,
    content: &str,
    worker_session: &str,
) -> bool {
    if is_lane_task(task_id) {
        let mut changed = false;
        for todo in lane_todos_mut(todos, task_id) {
            if todo.assigned_to.as_deref() != Some(worker_session) {
                todo.assigned_to = Some(worker_session.to_string());
                changed = true;
            }
        }
        return changed;
    }
    let Some(todo) = find_todo(todos, task_id, content) else {
        return false;
    };
    if !is_open(todo) {
        return false;
    }
    let mut changed = false;
    if todo.assigned_to.as_deref() != Some(worker_session) {
        todo.assigned_to = Some(worker_session.to_string());
        changed = true;
    }
    if todo.status == "pending" {
        todo.status = "in_progress".to_string();
        changed = true;
    }
    changed
}

/// Pure update used by [`sync_task_status`]. Only a successful plan
/// completion completes the todo; failures keep it open (the failed worker
/// stays visible on the row via its ✗ mark) so the coordinator decides.
pub(crate) fn apply_task_status(
    todos: &mut [TodoItem],
    task_id: &str,
    content: &str,
    plan_status: &str,
) -> bool {
    if is_lane_task(task_id) {
        if !crate::plan::is_completed_status(plan_status) {
            return false;
        }
        let mut changed = false;
        for todo in lane_todos_mut(todos, task_id) {
            todo.status = "completed".to_string();
            changed = true;
        }
        return changed;
    }
    let Some(todo) = find_todo(todos, task_id, content) else {
        return false;
    };
    if crate::plan::is_completed_status(plan_status) && todo.status != "completed" {
        todo.status = "completed".to_string();
        return true;
    }
    false
}

/// Extra context for a worker's assignment message.
///
/// For a lane, the worker's own todo list has just been set to the lane, so
/// the brief lists those todos with their details and the editing rules. For
/// a hand-written plan item, it is that todo's `details`.
pub(crate) fn assignment_brief(
    coordinator_session: &str,
    task_id: &str,
    content: &str,
) -> Option<String> {
    let mut todos = match crate::todo::load_todos(coordinator_session) {
        Ok(todos) => todos,
        Err(error) => {
            crate::logging::warn(&format!(
                "Cannot build worker assignment from coordinator {coordinator_session} todos: {error:#}"
            ));
            return None;
        }
    };
    if !is_lane_task(task_id) {
        return details_for(&mut todos, task_id, content);
    }
    let lane = crate::todo::stages::lane_todos_for_worker(&todos, task_id);
    if !lane.iter().any(is_open) {
        return None;
    }
    Some(lane_brief(&lane, false, None))
}

fn lane_brief(
    lane: &[TodoItem],
    independent_plan: bool,
    already_in_prompt: Option<&str>,
) -> String {
    let mut brief =
        String::from("Use `todo` to track this lane in order: status, details, and steps. ");
    brief.push_str(if independent_plan {
        "Use separate lanes for child work. Only this lane syncs upstream.\n"
    } else {
        "Message the coordinator for work outside this lane.\n"
    });
    for todo in lane {
        brief.push_str(&format!("- [{}] {}", todo.status, todo.content));
        if let Some(details) = todo
            .details
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .filter(|details| Some(*details) != already_in_prompt)
        {
            brief.push_str(&format!(": {details}"));
        }
        brief.push('\n');
    }
    brief.trim_end().to_string()
}

/// Persist a worker's linked lane before it can begin inference. Unlike the
/// best-effort assignment hook, spawn must surface persistence failures.
pub(crate) fn seed_spawn_lane_message(
    coordinator_session: &str,
    worker_session: &str,
    lane_id: &str,
    independent_plan: bool,
    initial_message: Option<&str>,
) -> anyhow::Result<String> {
    let brief = seed_spawn_lane(
        coordinator_session,
        worker_session,
        lane_id,
        independent_plan,
        initial_message,
    )?;
    Ok(spawn_lane_message(initial_message, &brief))
}

pub(crate) fn seed_spawn_lane(
    coordinator_session: &str,
    worker_session: &str,
    task_id: &str,
    independent_plan: bool,
    already_in_prompt: Option<&str>,
) -> anyhow::Result<String> {
    anyhow::ensure!(is_lane_task(task_id), "Invalid todo lane id: {task_id}");
    let write = crate::todo::TodoWrite::lock(coordinator_session)?;
    let mut todos = write.load()?;
    anyhow::ensure!(
        todos.iter().any(|t| is_open(t) && lane_id(t) == task_id),
        "Todo lane {task_id} has no open tasks"
    );
    // Publish the assignment only after the worker has a usable plan. On
    // failure the original worker (if any) must remain the lane's owner.
    let seeded = write.link_worker_assignment(worker_session, task_id, independent_plan)?;
    anyhow::ensure!(!seeded.is_empty(), "Todo lane {task_id} has no open tasks");
    apply_assignment(&mut todos, task_id, "", worker_session);
    write.save_lane(&todos, task_id)?;
    Ok(lane_brief(&seeded, independent_plan, already_in_prompt))
}

pub(super) fn spawn_lane_speed(
    coordinator_session: &str,
    lane_id: &str,
) -> anyhow::Result<Option<jcode_message_types::SpeedMode>> {
    let mut speed = None;
    for item in crate::todo::load_todos(coordinator_session)? {
        if crate::todo::stages::lane_id(&item) == lane_id
            && let Some(next) = item.lane_speed
        {
            anyhow::ensure!(
                speed.is_none_or(|speed| speed == next),
                "Todo lane {lane_id} has conflicting speed overrides"
            );
            speed = Some(next);
        }
    }
    Ok(speed)
}

/// The agent profile a todo lane asks its worker to run with.
pub(super) fn spawn_lane_profile(
    coordinator_session: &str,
    lane_id: &str,
) -> anyhow::Result<Option<String>> {
    let mut profile: Option<String> = None;
    for item in crate::todo::load_todos(coordinator_session)? {
        if crate::todo::stages::lane_id(&item) == lane_id
            && let Some(next) = item.lane_profile.filter(|name| !name.trim().is_empty())
        {
            anyhow::ensure!(
                profile.as_ref().is_none_or(|current| *current == next),
                "Todo lane {lane_id} has conflicting profile overrides"
            );
            profile = Some(next);
        }
    }
    Ok(profile)
}

pub(crate) fn open_spawn_lane_owner(
    coordinator_session: &str,
    lane_id: &str,
) -> anyhow::Result<Option<String>> {
    Ok(crate::todo::load_todos(coordinator_session)?
        .into_iter()
        .find(|todo| {
            crate::todo::stages::lane_id(todo) == lane_id
                && todo.assigned_to.as_deref().is_some_and(|worker| {
                    // `@self` (or the coordinator's own id) marks work the
                    // coordinator claimed itself. It is not a worker session:
                    // treating it as one made every spawn into such a lane fail
                    // with ENOENT while loading a session named `@self`. The
                    // spawn hands the lane to the new worker instead.
                    !is_coordinator_owner(worker, coordinator_session)
                        && (is_open(todo) || crate::turn_activity::session_is_stopped(worker))
                })
        })
        .and_then(|todo| todo.assigned_to))
}

fn is_coordinator_owner(owner: &str, coordinator_session: &str) -> bool {
    let owner = owner.trim();
    owner.is_empty() || owner == "@self" || owner == coordinator_session
}

pub(super) async fn validated_startup_message(
    coordinator: &str,
    lane_id: Option<&str>,
    prompt: Option<&str>,
) -> anyhow::Result<Option<String>> {
    let message = match lane_id {
        Some(lane_id) => {
            let brief = assignment_brief(coordinator, lane_id, "")
                .ok_or_else(|| anyhow::anyhow!("Todo lane {lane_id} has no open tasks"))?;
            Some(spawn_lane_message(prompt, &brief))
        }
        None => prompt.map(str::to_owned),
    };
    if let Some(message) = &message {
        crate::session::image_catalog::validate_forwarding(coordinator, message).await?;
    }
    Ok(message)
}

pub(crate) fn spawn_lane_message(initial_message: Option<&str>, brief: &str) -> String {
    match initial_message.filter(|message| !message.trim().is_empty()) {
        Some(message) => {
            let brief = if crate::session::image_catalog::contains_markers(message) {
                let description = crate::session::image_catalog::describe_markers(message);
                brief.replacen(message, &description, 1)
            } else {
                brief.to_owned()
            };
            format!("{message}\n\nAuthoritative assigned todo lane:\n{brief}")
        }
        None => format!("{}\n\n{brief}", jcode_session_types::AUTO_LANE_START),
    }
}

fn details_for(todos: &mut [TodoItem], task_id: &str, content: &str) -> Option<String> {
    find_todo(todos, task_id, content)?
        .details
        .as_deref()
        .map(str::trim)
        .filter(|details| !details.is_empty())
        .map(str::to_string)
}

fn update_todos(
    session_id: &str,
    link: Option<(&str, &str)>,
    update: impl FnOnce(&mut Vec<TodoItem>) -> bool,
) {
    let result = (|| -> anyhow::Result<()> {
        let write = crate::todo::TodoWrite::lock(session_id)?;
        let mut todos = write.load()?;
        if let Some((worker, lane)) = link {
            write.link_worker(worker, lane)?;
        }
        if !todos.is_empty() && update(&mut todos) {
            write.save(&todos)?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        crate::logging::warn(&format!(
            "swarm todo link: failed to update todos for {session_id}: {error}"
        ));
    }
}

/// Record that `worker_session` took plan task `task_id` on the coordinator's
/// matching todo. Silently does nothing when no todo matches.
pub(crate) fn link_assignment(
    coordinator_session: &str,
    task_id: &str,
    content: &str,
    worker_session: &str,
) {
    let link = is_lane_task(task_id).then_some((worker_session, task_id));
    update_todos(coordinator_session, link, |todos| {
        apply_assignment(todos, task_id, content, worker_session)
    });
}

/// Pure whole-plan reconcile: complete todos whose plan item is done and
/// record any worker assignment that has not landed yet. Idempotent.
pub(crate) fn apply_plan(todos: &mut [TodoItem], items: &[PlanItem]) -> bool {
    let mut changed = false;
    for item in items {
        if let Some(worker) = item.assigned_to.as_deref() {
            let already = if is_lane_task(&item.id) {
                lane_todos_mut(todos, &item.id)
                    .iter()
                    .all(|todo| todo.assigned_to.as_deref() == Some(worker))
            } else {
                find_todo(todos, &item.id, &item.content)
                    .is_some_and(|todo| todo.assigned_to.as_deref() == Some(worker))
            };
            if !already {
                changed |= apply_assignment(todos, &item.id, &item.content, worker);
            }
        }
        changed |= apply_task_status(todos, &item.id, &item.content, &item.status);
    }
    changed
}

/// Reconcile the coordinator's todos with the current plan. Called after
/// every plan broadcast so every completion path (turn end, `report`,
/// manual status changes) reaches the todo list without per-path hooks.
pub(crate) fn sync_plan(coordinator_session: &str, items: &[PlanItem]) {
    if items.is_empty() {
        return;
    }
    update_todos(coordinator_session, None, |todos| apply_plan(todos, items));
}

/// Re-derive a lane plan from the coordinator's todos, keeping the status and
/// owner of lanes already in `existing`. `None` when `existing` is not a lane
/// plan (hand-written plans stay authoritative) or nothing changed.
pub(crate) fn resync_lane_plan(todos: &[TodoItem], existing: &[PlanItem]) -> Option<Vec<PlanItem>> {
    if existing.is_empty() || !existing.iter().all(|item| is_lane_task(&item.id)) {
        return None;
    }
    let mut items = plan_items_from_todos(todos);
    for item in &mut items {
        if let Some(previous) = existing.iter().find(|previous| previous.id == item.id) {
            item.status = previous.status.clone();
            item.assigned_to = previous.assigned_to.clone();
        }
    }
    for previous in existing {
        if !items.iter().any(|item| item.id == previous.id)
            && crate::plan::is_completed_status(&previous.status)
        {
            items.push(previous.clone());
        }
    }
    (items.as_slice() != existing).then_some(items)
}

/// Keep a running lane plan mirroring the coordinator's todo list on every
/// todo save, so lanes added or reshaped mid-run are picked up without a
/// relaunch. Returns the swarm id when the plan changed.
pub(crate) async fn resync_plan_after_todo_save(
    session_id: &str,
    todos: &[TodoItem],
    swarm_members: &std::sync::Arc<
        tokio::sync::RwLock<std::collections::HashMap<String, super::SwarmMember>>,
    >,
    swarm_plans: &std::sync::Arc<
        tokio::sync::RwLock<std::collections::HashMap<String, super::VersionedPlan>>,
    >,
    swarm_coordinators: &std::sync::Arc<
        tokio::sync::RwLock<std::collections::HashMap<String, String>>,
    >,
) -> Option<String> {
    let swarm_id = swarm_members
        .read()
        .await
        .get(session_id)
        .and_then(|member| member.swarm_id.clone())?;
    if swarm_coordinators
        .read()
        .await
        .get(&swarm_id)
        .map(String::as_str)
        != Some(session_id)
    {
        return None;
    }
    let mut plans = swarm_plans.write().await;
    // Worker-owned lanes are dispatched without a launch call, so the first
    // save that has one seeds the lane plan that status views read.
    let wants_plan = todos.iter().any(crate::todo::stages::lane_requests_worker);
    if wants_plan
        && plans
            .get(&swarm_id)
            .is_none_or(|plan| plan.items.is_empty())
    {
        let items = plan_items_from_todos(todos);
        if !items.is_empty() {
            let plan = plans
                .entry(swarm_id.clone())
                .or_insert_with(super::VersionedPlan::new);
            plan.replace_items(items);
            plan.participants.insert(session_id.to_string());
            plan.version += 1;
            return Some(swarm_id);
        }
    }
    let plan = plans.get_mut(&swarm_id)?;
    let items = resync_lane_plan(todos, &plan.items)?;
    plan.replace_items(items);
    plan.version += 1;
    Some(swarm_id)
}

#[cfg(test)]
#[path = "swarm_todo_link_tests.rs"]
mod tests;
