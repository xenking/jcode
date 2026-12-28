use super::{
    AwaitWaitState, ToolContext, is_await_dependency_id, is_terminal, require_wait_receipt,
    task_label, task_wait_reason,
};
use crate::background;
use crate::bus::{BackgroundTaskStatus, Bus, BusEvent};
use anyhow::Result;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::time::Instant;

async fn wait_for_task_change(
    events: &mut crate::bus::BusReceiver,
    tasks: &[background::TaskStatusFile],
    return_on_progress: bool,
    recheck_at: Instant,
) {
    let timer = tokio::time::sleep_until(recheck_at);
    tokio::pin!(timer);
    loop {
        let event = tokio::select! {
            biased;
            _ = &mut timer => return,
            event = events.recv() => event,
        };
        let (task_id, session_id) = match event {
            Ok(BusEvent::BackgroundTaskCompleted(event)) => (event.task_id, event.session_id),
            Ok(BusEvent::BackgroundTaskProgress(event)) if return_on_progress => {
                (event.task_id, event.session_id)
            }
            Ok(_) => continue,
            Err(broadcast::error::RecvError::Lagged(_)) => return,
            Err(broadcast::error::RecvError::Closed) => return timer.await,
        };
        if tasks
            .iter()
            .any(|task| task.task_id == task_id && task.session_id == session_id)
        {
            return;
        }
    }
}

type Snapshot = (
    Vec<background::TaskStatusFile>,
    Vec<AwaitWaitState>,
    Vec<String>,
);

async fn wait_snapshot(
    manager: &background::BackgroundTaskManager,
    ctx: &ToolContext,
    task_ids: &[String],
) -> Result<Snapshot> {
    let mut tasks = Vec::new();
    let mut dependencies = Vec::new();
    let mut unknown = Vec::new();
    for task_id in task_ids {
        // A durable `await-*` dependency has no process-backed status.
        // Dropping it would let `all` report a pending swarm wait as
        // finished because the list of status files came back empty.
        if is_await_dependency_id(task_id) {
            match AwaitWaitState::observe(task_id) {
                Some(state) => dependencies.push(state),
                None => unknown.push(task_id.clone()),
            }
            continue;
        }
        match manager.status(task_id).await {
            Some(task) => {
                require_wait_receipt(ctx, &task)?;
                tasks.push(task);
            }
            None => unknown.push(task_id.clone()),
        }
    }

    if (!tasks.is_empty() || !dependencies.is_empty())
        && let Some(id) = unknown.iter().find(|id| !is_await_dependency_id(id))
    {
        anyhow::bail!("Task not found: {id}");
    }
    Ok((tasks, dependencies, unknown))
}

#[derive(Debug)]
pub(super) struct WaitManyOutcome {
    pub(super) reason: String,
    pub(super) tasks: Vec<background::TaskStatusFile>,
    pub(super) dependencies: Vec<AwaitWaitState>,
    /// Ids that matched neither a task nor a durable dependency.
    pub(super) unknown: Vec<String>,
}

pub(super) async fn wait_many(
    manager: &background::BackgroundTaskManager,
    ctx: &ToolContext,
    task_ids: &[String],
    max_wait: Duration,
    return_on_progress: bool,
    mode: &str,
) -> Result<WaitManyOutcome> {
    let session_id = &ctx.session_id;
    let incoming = crate::incoming_message::watch(session_id);
    let deadline = Instant::now() + max_wait;
    let mut last_progress = std::collections::HashMap::new();
    let mut wait_guard = None;
    let mut events = Bus::global().subscribe();
    let mut task_changes = manager.subscribe_status_changes();
    let mut await_completions = crate::await_members_state::subscribe_await_completion();
    for task_id in task_ids {
        if let Some(task) = manager.status(task_id).await {
            last_progress.insert(task_id.clone(), task.progress.clone());
        }
    }

    loop {
        let (tasks, dependencies, unknown) = wait_snapshot(manager, ctx, task_ids).await?;
        let outcome = |reason: &str| WaitManyOutcome {
            reason: reason.to_string(),
            tasks: tasks.clone(),
            dependencies: dependencies.clone(),
            unknown: unknown.clone(),
        };
        if tasks.is_empty() && dependencies.is_empty() {
            return Ok(outcome("missing"));
        }
        if mode == "first_failure"
            && (tasks
                .iter()
                .any(|task| matches!(task.status, BackgroundTaskStatus::Failed))
                || dependencies
                    .iter()
                    .any(|dependency| dependency.status.is_failure()))
        {
            return Ok(outcome("first_failure"));
        }
        if mode != "any"
            && unknown.is_empty()
            && tasks.iter().all(|task| is_terminal(&task.status))
            && dependencies
                .iter()
                .all(|dependency| dependency.status.is_terminal())
        {
            return Ok(outcome("all_finished"));
        }
        if mode == "any"
            && (tasks.iter().any(|task| is_terminal(&task.status))
                || dependencies
                    .iter()
                    .any(|dependency| dependency.status.is_terminal()))
        {
            return Ok(outcome("any_finished"));
        }
        if return_on_progress {
            for task in &tasks {
                let previous = last_progress.get(&task.task_id).cloned().unwrap_or(None);
                if task.progress != previous {
                    return Ok(outcome("progress"));
                }
            }
        }

        if max_wait > Duration::ZERO && incoming.is_pending() {
            return Ok(outcome("user_message"));
        }
        if Instant::now() >= deadline {
            return Ok(outcome("timeout"));
        }
        for task in &tasks {
            last_progress.insert(task.task_id.clone(), task.progress.clone());
        }
        wait_guard.get_or_insert_with(|| {
            let running: Vec<_> = tasks
                .iter()
                .filter(|task| !is_terminal(&task.status))
                .collect();
            let running_dependencies: Vec<_> = dependencies
                .iter()
                .filter(|dependency| !dependency.status.is_terminal())
                .collect();
            let reason = match running.as_slice() {
                [task] if running_dependencies.is_empty() => task_wait_reason(task),
                _ => format!(
                    "Waiting for {} background tasks: {}",
                    running.len() + running_dependencies.len(),
                    running
                        .iter()
                        .map(|task| task_label(task))
                        .chain(
                            running_dependencies
                                .iter()
                                .map(|dependency| format!("swarm members ({})", dependency.id))
                        )
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
            crate::wait_registry::register_background(
                session_id,
                &reason,
                running.iter().map(|task| task.task_id.clone()).collect(),
            )
        });
        let fallback = if unknown.is_empty() && dependencies.is_empty() && !events.is_closed() {
            manager.wait_recheck_interval(&tasks)
        } else {
            Duration::from_secs(1)
        };
        let wake_at = deadline.min(Instant::now() + fallback);
        tokio::select! {
            _ = async {
                while matches!(task_changes.recv().await, Ok(id) if !task_ids.contains(&id)) {}
            } => {}
            _ = await_completions.changed(), if !dependencies.is_empty() => {}
            _ = incoming.arrived() => {}
            _ = wait_for_task_change(&mut events, &tasks, return_on_progress, wake_at) => {}
        }
    }
}

#[cfg(test)]
#[path = "bg_wait_tests.rs"]
mod tests;
