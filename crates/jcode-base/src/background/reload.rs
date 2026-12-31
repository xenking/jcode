use super::*;

#[cfg(test)]
#[path = "reload/tests.rs"]
mod tests;

/// How long a reload waits for in-flight in-process background tasks to finish
/// before aborting them.
const RELOAD_TASK_GRACE: Duration = Duration::from_secs(10);

impl BackgroundTaskManager {
    /// True when a non-detached `Running` status file provably belongs to a
    /// process image that no longer exists, so no future can ever finalize it.
    ///
    /// Rules, deliberately conservative because the task dir is shared by
    /// every jcode process on the machine:
    /// - Terminal, detached, or pid-bearing files are never orphans here
    ///   (detached reconciliation is `finalize_detached_status_if_needed`).
    /// - Files owned by this exact process image are never orphans: the
    ///   initial status file is written before the task lands in the live
    ///   map, so "Running + not in map + my instance" can simply mean the
    ///   task is still bootstrapping.
    /// - Files owned by this PID but a different instance token are orphans:
    ///   an exec-based reload replaced the process image, so the owning
    ///   future is gone even though the PID matches.
    /// - Files owned by another PID are orphans only once that process is
    ///   dead.
    /// - Files without owner metadata (written by older builds) are left
    ///   alone; only the explicit startup sweep in
    ///   [`Self::reconcile_orphaned_tasks`] handles those.
    pub(super) fn status_is_reconcilable_orphan(status: &TaskStatusFile) -> bool {
        if status.status != BackgroundTaskStatus::Running || status.detached || status.pid.is_some()
        {
            return false;
        }
        let Some(owner_pid) = status.owner_pid else {
            return false;
        };
        if status.owner_instance.as_deref() == Some(model::process_instance_token()) {
            return false;
        }
        if owner_pid == std::process::id() {
            return true;
        }
        !crate::platform::is_process_running(owner_pid)
    }

    /// Startup/reload sweep: mark orphaned non-detached `Running` status
    /// files as `Failed` with a "server reloaded" note.
    ///
    /// Only owner-tagged files are considered, using the liveness rules of
    /// [`Self::status_is_reconcilable_orphan`]. Files without owner metadata
    /// (written by older builds, or by processes that legitimately still run
    /// them) are left untouched: the task dir is shared machine-wide, so
    /// without owner metadata there is no safe way to distinguish a phantom
    /// from another live process's task. Returns how many files were
    /// reconciled.
    pub async fn reconcile_orphaned_tasks(&self) -> usize {
        let mut reconciled = 0;
        for id in self.indexed_running(None, false).await {
            let path = self.status_path_for(&id);
            let Some(status) = self.read_status_file(&path).await else {
                continue;
            };
            if Self::status_is_reconcilable_orphan(&status)
                && self
                    .finalize_orphaned_status_if_needed(status, &path)
                    .await
                    .status
                    != BackgroundTaskStatus::Running
            {
                reconciled += 1;
            }
        }
        reconciled
    }

    /// Abort every live in-process task before an exec-based server reload.
    ///
    /// `exec` replaces the process image without running destructors, so
    /// without this the spawned task futures simply vanish: their
    /// `kill_on_drop` children (e.g. cargo builds) are never killed and keep
    /// running orphaned, and their status files stay `Running` until the next
    /// process's reconcile sweep happens to notice. Aborting the handles here
    /// drops the futures (killing children) and persisting a terminal
    /// `Interrupted` status makes the interruption deterministic and immediately
    /// visible to `bg wait`/`bg status` and self-dev queue reconciliation.
    ///
    /// Returns the number of tasks finalized.
    pub async fn abort_live_tasks_for_reload(&self) -> usize {
        self.abort_live_tasks_for_reload_with_grace(RELOAD_TASK_GRACE)
            .await
    }

    /// Like [`Self::abort_live_tasks_for_reload`], but first gives live
    /// in-process tasks up to `grace` to finish on their own. A reload is
    /// server-wide, so without this one session's reload killed other
    /// sessions' short in-flight work (codemode calls, swarm sends, quick
    /// auto-backgrounded tools) mid side effect. Self-dev build/test tasks
    /// are not waited for: the reload is usually triggered by one of them.
    pub async fn abort_live_tasks_for_reload_with_grace(&self, grace: Duration) -> usize {
        let drained = self.drain_live_tasks_for_reload(grace).await;
        let tasks: Vec<RunningTask> = {
            let mut map = self.tasks.write().await;
            map.drain().map(|(_, task)| task).collect()
        };
        let mut finalized = 0;
        let mut pending_completions = Vec::new();

        for task in tasks {
            let interrupted = task.terminal.take();
            if interrupted {
                task.handle.abort();
            }
            match tokio::time::timeout(Duration::from_secs(2), task.handle).await {
                Ok(Ok(Ok(_))) => {}
                Ok(Ok(Err(error))) => crate::logging::warn(&format!(
                    "Background task returned an error during reload: {error:#}"
                )),
                Ok(Err(error)) if error.is_cancelled() => {}
                Ok(Err(error)) => {
                    crate::logging::warn(&format!("Background task failed during reload: {error}"))
                }
                Err(error) => crate::logging::warn(&format!(
                    "Background task did not stop before reload: {error}"
                )),
            }

            if !interrupted {
                continue;
            }
            let (notify_flag, wake_flag) = *task.delivery_flags.borrow();
            let prior_status = self.read_status_file(&task.status_path).await;
            // If the task won the race and finished naturally, keep its real
            // terminal status instead of stamping it as interrupted.
            if prior_status
                .as_ref()
                .is_some_and(|status| status.status != BackgroundTaskStatus::Running)
            {
                continue;
            }
            let remote_bash = is_hosted_bash(&task.tool_name, &task.session_id);
            let wake_flag = wake_flag && !remote_bash;
            let error = if remote_bash {
                lost_bash_receipt("The gateway reloaded before receiving the command result.")
            } else {
                "Interrupted by server reload: the owning server process was replaced before the task finished".to_string()
            };
            let mut final_status = TaskStatusFile {
                task_id: task.task_id,
                tool_name: task.tool_name,
                display_name: prior_status
                    .as_ref()
                    .and_then(|status| status.display_name.clone())
                    .or(task.display_name),
                session_id: task.session_id,
                status: BackgroundTaskStatus::Interrupted,
                exit_code: None,
                error: Some(error.clone()),
                started_at: task.started_at_rfc3339,
                completed_at: Some(chrono::Utc::now().to_rfc3339()),
                duration_secs: Some(task.started_at.elapsed().as_secs_f64()),
                pid: None,
                owner_pid: Some(std::process::id()),
                owner_instance: Some(model::process_instance_token().to_string()),
                detached: false,
                completion_delivered: None,
                notify: notify_flag,
                wake: wake_flag,
                progress: prior_status
                    .as_ref()
                    .and_then(|status| status.progress.clone()),
                event_history: match prior_status {
                    Some(status) => status.event_history,
                    None => Vec::new(),
                },
                stall_wake_seconds: None,
                execution_timeout_ms: None,
            };
            push_task_event(
                &mut final_status,
                terminal_event_record(BackgroundTaskStatus::Interrupted, None, Some(&error)),
            );
            self.write_status_file(&task.status_path, &final_status)
                .await;
            if notify_flag || wake_flag {
                pending_completions.push(BackgroundTaskCompleted {
                    task_id: final_status.task_id.clone(),
                    tool_name: final_status.tool_name.clone(),
                    display_name: final_status.display_name.clone(),
                    session_id: final_status.session_id.clone(),
                    status: BackgroundTaskStatus::Interrupted,
                    exit_code: None,
                    output_preview: error.clone(),
                    output_file: self
                        .output_dir
                        .join(format!("{}.output", final_status.task_id)),
                    duration_secs: final_status.duration_secs.unwrap_or(0.0),
                    notify: notify_flag,
                    wake: wake_flag,
                });
            }
            finalized += 1;
        }

        pending_completions.extend(drained);
        if !pending_completions.is_empty() {
            let _guard = self.reload_completions.lock().await;
            let pending_path = self.output_dir.join("reload-pending-completions.json");
            let persist = async {
                let mut existing = read_pending_completions(&pending_path).await?;
                existing.extend(pending_completions);
                crate::storage::write_json(&pending_path, &existing)
            }
            .await;
            if let Err(error) = persist {
                crate::logging::warn(&format!("Cannot persist reload completions: {error:#}"));
            }
        }

        finalized
    }

    /// The only safe handoff for an opaque future with unknown side effects
    /// is to let it finish on this process image. Durable process jobs are
    /// not registered in `tasks` and never block an exec.
    pub async fn drain_opaque_tasks_for_reload(&self) {
        let started = Instant::now();
        let mut interval = Duration::from_secs(10);
        let mut next_report = interval;
        loop {
            let blocking: Vec<String> = {
                let tasks = self.tasks.read().await;
                if tasks.is_empty() {
                    return;
                }
                tasks
                    .values()
                    .map(|task| format!("{} ({})", task.task_id, task.tool_name))
                    .collect()
            };
            // A reload that never happens must be explainable from the log:
            // name what it is waiting for instead of stalling silently.
            if started.elapsed() >= next_report {
                crate::logging::warn(&format!(
                    "Server: reload has waited {}s for {} in-process background task(s) to finish: {}",
                    started.elapsed().as_secs(),
                    blocking.len(),
                    blocking.join(", ")
                ));
                interval = (interval * 2).min(Duration::from_secs(300));
                next_report = started.elapsed() + interval;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Wait (bounded) for live non-selfdev tasks to finish naturally. Returns
    /// completions for tasks that finished during the grace window and asked
    /// for notify/wake, so they are redelivered after reload instead of being
    /// lost with the shut-down sessions.
    async fn drain_live_tasks_for_reload(&self, grace: Duration) -> Vec<BackgroundTaskCompleted> {
        type Snapshot = (
            String,
            String,
            Option<String>,
            String,
            PathBuf,
            (bool, bool),
        );
        let snapshot: Vec<Snapshot> = {
            let map = self.tasks.read().await;
            map.values()
                .filter(|task| !task.tool_name.starts_with("selfdev"))
                .map(|task| {
                    (
                        task.task_id.clone(),
                        task.tool_name.clone(),
                        task.display_name.clone(),
                        task.session_id.clone(),
                        task.status_path.clone(),
                        *task.delivery_flags.borrow(),
                    )
                })
                .collect()
        };
        if snapshot.is_empty() || grace.is_zero() {
            return Vec::new();
        }
        let deadline = tokio::time::Instant::now() + grace;
        loop {
            let still_running = {
                let map = self.tasks.read().await;
                snapshot.iter().any(|(id, ..)| map.contains_key(id))
            };
            if !still_running || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let mut completions = Vec::new();
        for (task_id, tool_name, display_name, session_id, status_path, (notify, wake)) in snapshot
        {
            if !(notify || wake) || self.tasks.read().await.contains_key(&task_id) {
                continue;
            }
            let Some(status) = self.read_status_file(&status_path).await else {
                continue;
            };
            if status.status == BackgroundTaskStatus::Running {
                continue;
            }
            // The snapshot predates the receipt loss and can still request a wake.
            let wake =
                wake && !(is_hosted_bash(&tool_name, &session_id) && status.outcome_unknown());
            let output_file = self.output_dir.join(format!("{task_id}.output"));
            let output = match tokio::fs::read_to_string(&output_file).await {
                Ok(output) => output,
                Err(error) => {
                    crate::logging::debug(&format!(
                        "Reloaded task output unavailable: {}",
                        error.kind()
                    ));
                    String::new()
                }
            };
            let output_preview = status.completion_preview(output);
            completions.push(BackgroundTaskCompleted {
                task_id,
                tool_name,
                display_name: status.display_name.or(display_name),
                session_id,
                status: status.status,
                exit_code: status.exit_code,
                output_preview,
                output_file,
                duration_secs: status.duration_secs.unwrap_or(0.0),
                notify,
                wake,
            });
        }
        completions
    }

    /// Drain any reload-interrupted background task completions persisted for
    /// `session_id` before `exec` replaced the previous server process.
    pub async fn take_reload_pending_completions(
        &self,
        session_id: &str,
    ) -> Vec<BackgroundTaskCompleted> {
        let _guard = self.reload_completions.lock().await;
        let pending_path = self.output_dir.join("reload-pending-completions.json");
        let entries = match read_pending_completions(&pending_path).await {
            Ok(entries) => entries,
            Err(error) => {
                crate::logging::warn(&format!("Cannot load reload completions: {error:#}"));
                return Vec::new();
            }
        };
        let (matched, remaining): (Vec<_>, Vec<_>) = entries
            .into_iter()
            .partition(|entry| entry.session_id == session_id);
        if matched.is_empty() {
            return Vec::new();
        }
        let update = if remaining.is_empty() {
            tokio::fs::remove_file(&pending_path)
                .await
                .map_err(anyhow::Error::from)
        } else {
            crate::storage::write_json(&pending_path, &remaining)
        };
        if let Err(error) = update {
            crate::logging::warn(&format!("Cannot drain reload completions: {error:#}"));
            return Vec::new();
        }
        matched
    }
}

async fn read_pending_completions(path: &std::path::Path) -> Result<Vec<BackgroundTaskCompleted>> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}
