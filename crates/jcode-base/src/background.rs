//! Background task execution manager
//!
//! Allows tools to run in the background and notify the agent when complete.
//! Uses file-based storage for crash resilience + event channel for real-time notifications.

use crate::bus::{
    BackgroundTaskCompleted, BackgroundTaskProgress, BackgroundTaskProgressEvent,
    BackgroundTaskStatus, Bus, BusEvent,
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::fs::{self, File};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, RwLock, watch};
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant as TokioInstant, MissedTickBehavior};

mod elapsed_review;
#[path = "background/index.rs"]
mod index;
mod model;
mod ownership;
mod preview;
#[cfg(test)]
mod preview_tests;
mod progress;
mod scoped;
#[path = "background/stall_watchdog.rs"]
mod stall_watchdog;
mod wait;

pub use model::{
    BackgroundCleanupResult, BackgroundTaskEventKind, BackgroundTaskEventRecord,
    BackgroundTaskInfo, BackgroundTaskWaitReason, BackgroundTaskWaitResult,
    RunningBackgroundProgress, TaskResult, TaskStatusFile, format_progress_display,
    format_progress_summary, render_progress_bar,
};
use model::{
    EXIT_MARKER_PREFIX, RunningTask, normalize_delivery, progress_equivalent,
    progress_event_record, progress_wait_reason, push_task_event, task_dir, terminal_event_record,
};

/// Stopping the owner of a receipt need not stop the underlying process.
pub enum CancelOutcome {
    NotRunning,
    Cancelled,
    StoppedWaiting,
}

// For in-process tasks the gateway owns a receipt, not the device shell.
fn is_hosted_bash(tool_name: &str, session_id: &str) -> bool {
    tool_name == "bash" && session_id.contains("::")
}

fn lost_bash_receipt(reason: &str) -> String {
    jcode_tool_types::UnknownToolOutcome::new(format!(
        "{reason} The command may still be running on the device. Do not rerun it."
    ))
    .to_string()
}

impl TaskStatusFile {
    // Publish the same snapshot we persisted, including any decision to
    // suppress a wake when the gateway lost the command receipt.
    fn publish_completion(&self, output_file: PathBuf, output_preview: String) {
        Bus::global().publish(BusEvent::BackgroundTaskCompleted(BackgroundTaskCompleted {
            task_id: self.task_id.clone(),
            tool_name: self.tool_name.clone(),
            display_name: self.display_name.clone(),
            session_id: self.session_id.clone(),
            status: self.status.clone(),
            exit_code: self.exit_code,
            output_preview,
            output_file,
            // Reconciled tasks may have no usable start time.
            duration_secs: self.duration_secs.unwrap_or(0.0),
            notify: self.notify,
            wake: self.wake,
        }));
    }
}

/// Manages background task execution
#[derive(Clone)]
pub struct BackgroundTaskManager {
    tasks: Arc<RwLock<HashMap<String, RunningTask>>>,
    /// Serializes status updates, including completion and delivery flag capture,
    /// so stale Running snapshots cannot replace terminal status.
    progress_updates: Arc<Mutex<()>>,
    reload_completions: Arc<Mutex<()>>,
    /// Live stall watchdogs by task id. Each entry is a spawned monitor that
    /// fires a [`BusEvent::BackgroundTaskStalled`] after its task produces no
    /// output bytes and no progress events for the configured window.
    stall_watchdogs: Arc<RwLock<HashMap<String, JoinHandle<()>>>>,
    status_index: Arc<std::sync::Mutex<index::StatusIndex>>,
    status_index_io: Arc<Mutex<()>>,
    status_changes: tokio::sync::broadcast::Sender<String>,
    #[cfg(test)]
    status_reads: Arc<std::sync::atomic::AtomicUsize>,
    output_dir: PathBuf,
}

impl BackgroundTaskManager {
    /// Create a manager rooted at a specific output directory.
    ///
    /// Primarily for tests; production code should use [`global`].
    pub fn with_output_dir(output_dir: PathBuf) -> Self {
        if let Err(error) = std::fs::create_dir_all(&output_dir) {
            crate::logging::warn(&format!(
                "Cannot create background task output directory {}: {error}",
                output_dir.display()
            ));
        }
        Self {
            tasks: Arc::new(RwLock::new(HashMap::new())),
            progress_updates: Arc::new(Mutex::new(())),
            reload_completions: Arc::default(),
            stall_watchdogs: Arc::new(RwLock::new(HashMap::new())),
            status_index: Arc::default(),
            status_index_io: Arc::default(),
            status_changes: tokio::sync::broadcast::channel(64).0,
            #[cfg(test)]
            status_reads: Arc::default(),
            output_dir,
        }
    }

    /// Create a new background task manager
    pub fn new() -> Self {
        Self::with_output_dir(task_dir())
    }

    /// Generate a short, unique task ID
    fn generate_task_id() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        const TASK_ID_ALPHABET: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .to_string();
        let rand_part: String = (0..4)
            .map(|_| {
                let idx = (rand::random::<u8>() as usize) % TASK_ID_ALPHABET.len();
                TASK_ID_ALPHABET[idx] as char
            })
            .collect();
        let suffix = &timestamp[timestamp.len().saturating_sub(6)..];
        format!("{suffix}{rand_part}")
    }

    pub fn output_path_for(&self, task_id: &str) -> PathBuf {
        self.output_dir.join(format!("{task_id}.output"))
    }

    pub fn status_path_for(&self, task_id: &str) -> PathBuf {
        self.output_dir.join(format!("{task_id}.status.json"))
    }

    fn publish_task_started_activity(
        task_id: &str,
        tool_name: &str,
        display_name: Option<&str>,
        session_id: &str,
        _notify: bool,
    ) {
        let label = crate::message::background_task_display_label(tool_name, display_name);
        let safe_label = label.replace('`', "'");
        Bus::global().publish(BusEvent::UiActivity(crate::bus::UiActivity::background(
            Some(session_id.to_string()),
            format!(
                "**Background task started** `{}` · `{}`\n\nJcode is running this in the background. Progress, checkpoints, and completion will appear here.",
                task_id, safe_label
            ),
            Some(format!("Background task started · {}", label)),
        )));
    }

    fn status_duration_secs(started_at: &str, completed_at: DateTime<Utc>) -> Option<f64> {
        DateTime::parse_from_rfc3339(started_at)
            .ok()
            .and_then(|started| (completed_at - started.with_timezone(&Utc)).to_std().ok())
            .map(|duration| duration.as_secs_f64())
    }

    fn parse_exit_code_from_output(output: &str) -> Option<i32> {
        output.lines().rev().find_map(|line| {
            let trimmed = line.trim();
            let suffix = trimmed.strip_prefix(EXIT_MARKER_PREFIX)?;
            let suffix = suffix.strip_suffix(" ---")?;
            suffix.trim().parse::<i32>().ok()
        })
    }

    async fn write_status_file(&self, path: &std::path::Path, status: &TaskStatusFile) {
        if let Err(error) = self.save_status_file(path, status).await {
            crate::logging::warn(&format!(
                "Could not save background task {}: {error:#}",
                status.task_id
            ));
        }
    }

    async fn finalize_detached_status_if_needed(
        &self,
        mut status: TaskStatusFile,
        status_path: &std::path::Path,
    ) -> TaskStatusFile {
        if status.status != BackgroundTaskStatus::Running || !status.detached {
            return status;
        }
        let _guard = self.progress_updates.lock().await;
        if let Some(current) = self.read_status_file(status_path).await {
            status = current;
        }
        self.finalize_detached_status_locked(status, status_path)
            .await
    }

    async fn finalize_detached_status_locked(
        &self,
        mut status: TaskStatusFile,
        status_path: &std::path::Path,
    ) -> TaskStatusFile {
        if status.status != BackgroundTaskStatus::Running || !status.detached {
            return status;
        }

        let Some(pid) = status.pid else {
            return status;
        };

        let reaped_exit = crate::platform::try_reap_child_process(pid).ok().flatten();

        if reaped_exit.is_none() && crate::platform::is_process_running(pid) {
            return status;
        }

        let output_path = self.output_path_for(&status.task_id);
        let output = self.output(&status.task_id).await.unwrap_or_default();
        let receipt_path = output_path.with_extension("exit");
        let receipt = fs::read_to_string(&receipt_path).await.ok();
        let reported_result = receipt
            .as_deref()
            .and_then(|text| serde_json::from_str::<TaskResult>(text).ok());
        let timeout_error = receipt
            .as_deref()
            .and_then(|text| text.strip_prefix("timeout:"));
        let exit_code = if let Some(result) = &reported_result {
            result.exit_code
        } else if timeout_error.is_some() {
            Some(124)
        } else {
            receipt
                .as_deref()
                .and_then(|text| text.trim().parse().ok())
                .or(reaped_exit)
                .or_else(|| Self::parse_exit_code_from_output(&output))
        };
        let completed_at = Utc::now();
        let duration_secs = Self::status_duration_secs(&status.started_at, completed_at);
        let final_status = reported_result
            .as_ref()
            .and_then(|result| result.status.clone())
            .filter(|status| *status != BackgroundTaskStatus::Running)
            .unwrap_or(if matches!(exit_code, Some(0)) {
                BackgroundTaskStatus::Completed
            } else {
                BackgroundTaskStatus::Failed
            });
        let final_error = if let Some(result) = reported_result {
            result.error
        } else if matches!(final_status, BackgroundTaskStatus::Failed) {
            Some(
                timeout_error
                    .map(str::to_owned)
                    .unwrap_or_else(|| match exit_code {
                        Some(127) if status.tool_name == "bash" => {
                            crate::message::SHELL_COMMAND_NOT_FOUND.into()
                        }
                        Some(code) => format!("Command exited with code {}", code),
                        None => "Detached command exited without a readable exit code".to_string(),
                    }),
            )
        } else {
            None
        };

        status.status = final_status.clone();
        status.exit_code = exit_code;
        status.error = final_error.clone();
        status.completed_at = Some(completed_at.to_rfc3339());
        status.duration_secs = duration_secs;
        status.pid = Some(pid);
        status.completion_delivered = Some(false);
        push_task_event(
            &mut status,
            terminal_event_record(final_status, exit_code, final_error.as_deref()),
        );

        if let Err(error) = self.save_status_file(status_path, &status).await {
            crate::logging::warn(&format!(
                "Could not save detached task {}: {error:#}",
                status.task_id
            ));
            return self.read_status_file(status_path).await.unwrap_or(status);
        }

        status.publish_completion(
            self.output_path_for(&status.task_id),
            status.completion_preview(output),
        );
        status
    }

    pub async fn detached_completion_delivered(&self, task_id: &str) -> Option<bool> {
        self.read_status_file(&self.status_path_for(task_id))
            .await?
            .completion_delivered
    }

    pub async fn mark_detached_completion_delivered(&self, task_id: &str) {
        let _guard = self.progress_updates.lock().await;
        let path = self.status_path_for(task_id);
        if let Some(mut status) = self.read_status_file(&path).await
            && status.completion_delivered == Some(false)
        {
            status.completion_delivered = Some(true);
            self.write_status_file(&path, &status).await;
        }
    }

    /// An owner can attach after the supervisor completed, including during
    /// exec. Re-submit only its unacknowledged completions to the normal bus.
    pub async fn replay_detached_completions_for(&self, session_id: &str) {
        for status in self.unacknowledged_completions(session_id).await {
            let output = self.output(&status.task_id).await.unwrap_or_default();
            status.publish_completion(
                self.output_path_for(&status.task_id),
                status.completion_preview(output),
            );
        }
    }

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
    fn status_is_reconcilable_orphan(status: &TaskStatusFile) -> bool {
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

    /// Finalize an orphaned non-detached `Running` status file as `Failed`.
    ///
    /// The owning process's task future died with the process (crash or
    /// exec-based server reload), so without this the file reads `Running`
    /// forever: `bg list`/`bg status` show a phantom task and `bg wait`
    /// blocks until its timeout.
    async fn finalize_orphaned_status_if_needed(
        &self,
        mut status: TaskStatusFile,
        status_path: &std::path::Path,
    ) -> TaskStatusFile {
        if !Self::status_is_reconcilable_orphan(&status) {
            return status;
        }
        if self.is_live_task(&status.task_id) {
            return status;
        }

        let completed_at = Utc::now();
        let duration_secs = Self::status_duration_secs(&status.started_at, completed_at);
        let error = if is_hosted_bash(&status.tool_name, &status.session_id) {
            status.wake = false;
            lost_bash_receipt("The gateway exited before receiving the command result.")
        } else {
            "Task orphaned: the owning server process exited (reloaded or crashed) before the task finished"
                .to_string()
        };
        status.status = BackgroundTaskStatus::Failed;
        status.exit_code = None;
        status.error = Some(error.clone());
        status.completed_at = Some(completed_at.to_rfc3339());
        status.duration_secs = duration_secs;
        push_task_event(
            &mut status,
            terminal_event_record(BackgroundTaskStatus::Failed, None, Some(&error)),
        );
        self.write_status_file(status_path, &status).await;

        let output_path = self.output_path_for(&status.task_id);
        let output = fs::read_to_string(&output_path).await.unwrap_or_default();
        status.publish_completion(output_path, status.completion_preview(output));

        status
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

    pub fn reserve_task_info(&self) -> BackgroundTaskInfo {
        let task_id = Self::generate_task_id();
        let output_file = self.output_path_for(&task_id);
        let status_file = self.status_path_for(&task_id);
        BackgroundTaskInfo {
            task_id,
            output_file,
            status_file,
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Detached task registration mirrors persisted status fields and existing call sites"
    )]
    pub async fn register_detached_task(
        &self,
        info: &BackgroundTaskInfo,
        tool_name: &str,
        display_name: Option<String>,
        session_id: &str,
        pid: u32,
        started_at: &str,
        notify: bool,
        wake: bool,
    ) -> Result<()> {
        let (notify, wake) = normalize_delivery(notify, wake);
        let status = TaskStatusFile {
            task_id: info.task_id.clone(),
            tool_name: tool_name.to_string(),
            display_name,
            session_id: session_id.to_string(),
            status: BackgroundTaskStatus::Running,
            exit_code: None,
            error: None,
            started_at: started_at.to_string(),
            completed_at: None,
            duration_secs: None,
            pid: Some(pid),
            // Detached processes outlive this server, so no in-process owner:
            // reconciliation must never clobber them.
            owner_pid: None,
            owner_instance: None,
            detached: true,
            completion_delivered: None,
            notify,
            wake,
            progress: None,
            event_history: Vec::new(),
            stall_wake_seconds: None,
            execution_timeout_ms: None,
        };
        self.save_status_file(&info.status_file, &status).await?;
        self.arm_elapsed_review(tool_name, &info.task_id);
        Self::publish_task_started_activity(
            &info.task_id,
            tool_name,
            status.display_name.as_deref(),
            session_id,
            notify,
        );
        Ok(())
    }

    pub async fn record_execution_timeout(&self, task_id: &str, timeout_ms: u64) -> Result<()> {
        let _guard = self.progress_updates.lock().await;
        let path = self.status_path_for(task_id);
        if let Some(mut status) = self.read_status_file(&path).await
            && status.status == BackgroundTaskStatus::Running
        {
            status.execution_timeout_ms = Some(timeout_ms);
            self.save_status_file(&path, &status).await?;
        }
        Ok(())
    }

    /// Find detached jobs with unconsumed completion/progress on daemon startup.
    /// Unlike `list`, this does not finalize a command that finished during exec.
    pub async fn detached_tasks_for_monitoring(&self) -> Vec<TaskStatusFile> {
        let mut tasks = Vec::new();
        for id in self.indexed_running(None, false).await {
            if let Some(status) = self.read_status_file(&self.status_path_for(&id)).await
                && status.detached
                && status.status == BackgroundTaskStatus::Running
            {
                tasks.push(status);
            }
        }
        tasks
    }

    /// Spawn a background task
    ///
    /// The `execute_fn` receives the output file path and should write output there.
    /// It returns a TaskResult with exit code and optional error.
    pub async fn spawn<F, Fut>(
        &self,
        tool_name: &str,
        session_id: &str,
        execute_fn: F,
    ) -> BackgroundTaskInfo
    where
        F: FnOnce(PathBuf) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<TaskResult>> + Send,
    {
        self.spawn_with_notify(tool_name, None, session_id, true, false, execute_fn)
            .await
    }

    /// Spawn a background task with explicit notify flag
    pub async fn spawn_with_notify<F, Fut>(
        &self,
        tool_name: &str,
        display_name: Option<String>,
        session_id: &str,
        notify: bool,
        wake: bool,
        execute_fn: F,
    ) -> BackgroundTaskInfo
    where
        F: FnOnce(PathBuf) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<TaskResult>> + Send,
    {
        let runtime_activity = crate::runtime_activity::global()
            .enter_session(session_id)
            .await;
        let (notify, wake) = normalize_delivery(notify, wake);
        let task_id = Self::new_task_id(session_id);
        let output_path = self.output_dir.join(format!("{}.output", task_id));
        let status_path = self.output_dir.join(format!("{}.status.json", task_id));
        let started_at_rfc3339 = chrono::Utc::now().to_rfc3339();

        let initial_status = TaskStatusFile {
            task_id: task_id.clone(),
            tool_name: tool_name.to_string(),
            display_name: display_name.clone(),
            session_id: session_id.to_string(),
            status: BackgroundTaskStatus::Running,
            exit_code: None,
            error: None,
            started_at: started_at_rfc3339.clone(),
            completed_at: None,
            duration_secs: None,
            pid: None,
            owner_pid: Some(std::process::id()),
            owner_instance: Some(model::process_instance_token().to_string()),
            detached: false,
            completion_delivered: None,
            notify,
            wake,
            progress: None,
            event_history: Vec::new(),
            stall_wake_seconds: None,
            execution_timeout_ms: None,
        };
        let output_path_clone = output_path.clone();
        let status_path_clone = status_path.clone();
        let task_id_clone = task_id.clone();
        let tool_name_owned = tool_name.to_string();
        let display_name_owned = display_name.clone();
        let session_id_owned = session_id.to_string();
        let started_at = Instant::now();
        let started_at_rfc3339_for_task = started_at_rfc3339.clone();
        let (delivery_flags_tx, delivery_flags_rx) = watch::channel((notify, wake));
        let manager = self.clone();
        let tasks_for_prune = Arc::clone(&self.tasks);
        let (published_tx, published_rx) = tokio::sync::oneshot::channel::<()>();

        let mut tasks = self.tasks.write().await;
        let terminal = model::TerminalClaim::default();
        let completion = terminal.clone();
        let handle = tokio::spawn(runtime_activity.scope(async move {
            manager
                .publish_started(&status_path_clone, &initial_status)
                .await;
            let _ = published_tx.send(());
            let result = execute_fn(output_path_clone.clone()).await;
            if !completion.take() {
                return result;
            }

            let duration_secs = started_at.elapsed().as_secs_f64();
            let (status, exit_code, error) = match &result {
                Ok(task_result) => {
                    let status = task_result.status.clone().unwrap_or_else(|| {
                        if task_result.error.is_some() {
                            BackgroundTaskStatus::Failed
                        } else {
                            BackgroundTaskStatus::Completed
                        }
                    });
                    (status, task_result.exit_code, task_result.error.clone())
                }
                Err(e) => (BackgroundTaskStatus::Failed, None, Some(e.to_string())),
            };

            let status_guard = manager.progress_updates.lock().await;
            let (notify_flag, wake_flag) = *delivery_flags_rx.borrow();
            let prior_status = manager.read_status_file(&status_path_clone).await;
            let prior_progress = prior_status
                .as_ref()
                .and_then(|status| status.progress.clone());
            let prior_event_history = prior_status
                .map(|status| status.event_history)
                .unwrap_or_default();

            let mut final_status = TaskStatusFile {
                task_id: task_id_clone.clone(),
                tool_name: tool_name_owned,
                display_name: display_name_owned,
                session_id: session_id_owned,
                status: status.clone(),
                exit_code,
                error: error.clone(),
                started_at: started_at_rfc3339_for_task,
                completed_at: Some(chrono::Utc::now().to_rfc3339()),
                duration_secs: Some(duration_secs),
                pid: None,
                owner_pid: Some(std::process::id()),
                owner_instance: Some(model::process_instance_token().to_string()),
                detached: false,
                completion_delivered: None,
                notify: notify_flag,
                wake: wake_flag,
                progress: prior_progress,
                event_history: prior_event_history,
                stall_wake_seconds: None,
                execution_timeout_ms: None,
            };
            push_task_event(
                &mut final_status,
                terminal_event_record(status, exit_code, error.as_deref()),
            );
            manager
                .write_status_file(&status_path_clone, &final_status)
                .await;

            // Drop this task from the live map now that its terminal status is
            // persisted. Order matters: pruning only after the status-file
            // write keeps "in the live map while the status file says Running"
            // equivalent to "a task future is actually executing", which the
            // run_plan duplicate-driver guard and self-dev build reconciliation
            // rely on. Registration holds the map lock until its entry has
            // been inserted, so even instant completion can remove it.
            drop(status_guard);
            tasks_for_prune.write().await.remove(&task_id_clone);

            let output = tokio::fs::read_to_string(&output_path_clone)
                .await
                .unwrap_or_default();
            final_status
                .publish_completion(output_path_clone, final_status.completion_preview(output));

            result
        }));

        let running_task = RunningTask {
            terminal,
            task_id: task_id.clone(),
            tool_name: tool_name.to_string(),
            display_name,
            session_id: session_id.to_string(),
            status_path: status_path.clone(),
            started_at,
            started_at_rfc3339,
            delivery_flags: delivery_flags_tx,
            handle,
        };

        tasks.insert(task_id.clone(), running_task);
        drop(tasks);
        Self::await_initial_publication(published_rx).await;

        BackgroundTaskInfo {
            task_id,
            output_file: output_path,
            status_file: status_path,
        }
    }

    /// Adopt an already-spawned task as a background task.
    /// Used when the user moves a currently-executing tool to background via Alt+B.
    /// The `handle` is an already-running tokio task; we just register it for tracking
    /// and wire up completion notifications.
    pub async fn adopt(
        &self,
        tool_name: &str,
        session_id: &str,
        handle: JoinHandle<Result<jcode_tool_types::ToolOutput>>,
    ) -> BackgroundTaskInfo {
        self.adopt_with_options(tool_name, None, session_id, true, false, handle)
            .await
    }

    /// Adopt an already-spawned task as a background task, with explicit display
    /// name and delivery flags. Used both for user-initiated handoff (Alt+B) and
    /// for promoting a foreground command that exceeded its timeout but is still
    /// running, so it keeps running and surfaces as a background-task card.
    pub async fn adopt_with_options(
        &self,
        tool_name: &str,
        display_name: Option<String>,
        session_id: &str,
        notify: bool,
        wake: bool,
        handle: JoinHandle<Result<jcode_tool_types::ToolOutput>>,
    ) -> BackgroundTaskInfo {
        let mut handle = model::AbortAdoptedTask(handle);
        // Reserve before the foreground caller can release its turn/tool guard.
        let runtime_activity = crate::runtime_activity::global()
            .enter_session(session_id)
            .await;
        let (notify, wake) = normalize_delivery(notify, wake);
        let task_id = Self::new_task_id(session_id);
        let output_path = self.output_dir.join(format!("{}.output", task_id));
        let status_path = self.output_dir.join(format!("{}.status.json", task_id));

        // Retain an output artifact before publishing the running task or
        // returning its ID. Adopted work buffers its output until completion,
        // when the wrapper below replaces this initially empty file. Create it
        // before spawning that wrapper so a fast completion cannot be truncated.
        let _ = std::fs::write(&output_path, "");

        let initial_status = TaskStatusFile {
            task_id: task_id.clone(),
            tool_name: tool_name.to_string(),
            display_name: display_name.clone(),
            session_id: session_id.to_string(),
            status: BackgroundTaskStatus::Running,
            exit_code: None,
            error: None,
            started_at: chrono::Utc::now().to_rfc3339(),
            completed_at: None,
            duration_secs: None,
            pid: None,
            owner_pid: Some(std::process::id()),
            owner_instance: Some(model::process_instance_token().to_string()),
            detached: false,
            completion_delivered: None,
            notify,
            wake,
            progress: None,
            event_history: Vec::new(),
            stall_wake_seconds: None,
            execution_timeout_ms: None,
        };
        let output_path_clone = output_path.clone();
        let status_path_clone = status_path.clone();
        let task_id_clone = task_id.clone();
        let tool_name_owned = tool_name.to_string();
        let session_id_owned = session_id.to_string();
        let started_at = Instant::now();
        let started_at_rfc3339 = initial_status.started_at.clone();
        let started_at_rfc3339_for_task = started_at_rfc3339.clone();
        let display_name_owned = initial_status.display_name.clone();
        let (delivery_flags_tx, delivery_flags_rx) = watch::channel((notify, wake));
        let manager = self.clone();
        let tasks_for_prune = Arc::clone(&self.tasks);
        let (published_tx, published_rx) = tokio::sync::oneshot::channel::<()>();
        let mut tasks = self.tasks.write().await;
        let terminal = model::TerminalClaim::default();
        let completion = terminal.clone();
        let wrapper_handle = tokio::spawn(runtime_activity.scope(async move {
            manager
                .publish_started(&status_path_clone, &initial_status)
                .await;
            let _ = published_tx.send(());
            let tool_result = (&mut handle.0).await.unwrap_or_else(|_| {
                Err(jcode_tool_types::UnknownToolOutcome::new(
                    "Background task stopped before returning a result.",
                )
                .into())
            });
            let duration_secs = started_at.elapsed().as_secs_f64();

            let (status, exit_code, error, output_text) = match tool_result {
                Ok(output) => {
                    let result = TaskResult::adopted(&tool_name_owned, &output);
                    (
                        result.status.unwrap_or(BackgroundTaskStatus::Failed),
                        result.exit_code,
                        result.error,
                        output.output,
                    )
                }
                Err(error) => {
                    let reason = match error.downcast_ref::<jcode_tool_types::UnknownToolOutcome>()
                    {
                        Some(unknown) => unknown.to_string(),
                        None => error.to_string(),
                    };
                    (
                        BackgroundTaskStatus::Failed,
                        None,
                        Some(reason.clone()),
                        reason,
                    )
                }
            };

            if !completion.take() {
                return Ok(TaskResult {
                    exit_code,
                    error,
                    status: Some(status),
                });
            }
            let write_output = async {
                let mut file = File::create(&output_path_clone).await?;
                file.write_all(output_text.as_bytes()).await?;
                file.flush().await
            };
            if let Err(error) = write_output.await {
                crate::logging::warn(&format!("Cannot persist adopted task output: {error}"));
            }

            let status_guard = manager.progress_updates.lock().await;
            let (notify_flag, wake_flag) = *delivery_flags_rx.borrow();
            let prior_status = manager.read_status_file(&status_path_clone).await;
            let prior_progress = prior_status
                .as_ref()
                .and_then(|status| status.progress.clone());
            let prior_event_history = prior_status
                .map(|status| status.event_history)
                .unwrap_or_default();

            let mut final_status = TaskStatusFile {
                task_id: task_id_clone.clone(),
                tool_name: tool_name_owned,
                display_name: display_name_owned,
                session_id: session_id_owned,
                status: status.clone(),
                exit_code,
                error: error.clone(),
                started_at: started_at_rfc3339_for_task,
                completed_at: Some(chrono::Utc::now().to_rfc3339()),
                duration_secs: Some(duration_secs),
                pid: None,
                owner_pid: Some(std::process::id()),
                owner_instance: Some(model::process_instance_token().to_string()),
                detached: false,
                completion_delivered: None,
                notify: notify_flag,
                wake: wake_flag,
                progress: prior_progress,
                event_history: prior_event_history,
                stall_wake_seconds: None,
                execution_timeout_ms: None,
            };
            if final_status.outcome_unknown() {
                final_status.wake = false;
            }
            push_task_event(
                &mut final_status,
                terminal_event_record(status.clone(), exit_code, error.as_deref()),
            );
            manager
                .write_status_file(&status_path_clone, &final_status)
                .await;

            // Prune the live-map entry only after the terminal status file is
            // persisted (and after registration below, so instant completions
            // cannot race the insert and leave a phantom entry).
            drop(status_guard);
            tasks_for_prune.write().await.remove(&task_id_clone);

            final_status.publish_completion(
                output_path_clone,
                final_status.completion_preview(output_text),
            );

            Ok(TaskResult {
                exit_code,
                error,
                status: Some(status),
            })
        }));

        let running_task = RunningTask {
            terminal,
            task_id: task_id.clone(),
            tool_name: tool_name.to_string(),
            display_name: None,
            session_id: session_id.to_string(),
            status_path: status_path.clone(),
            started_at,
            started_at_rfc3339,
            delivery_flags: delivery_flags_tx,
            handle: wrapper_handle,
        };

        tasks.insert(task_id.clone(), running_task);
        drop(tasks);
        Self::await_initial_publication(published_rx).await;

        BackgroundTaskInfo {
            task_id,
            output_file: output_path,
            status_file: status_path,
        }
    }

    async fn publish_started(&self, path: &std::path::Path, status: &TaskStatusFile) {
        self.write_status_file(path, status).await;
        Self::publish_task_started_activity(
            &status.task_id,
            &status.tool_name,
            status.display_name.as_deref(),
            &status.session_id,
            status.notify,
        );
        self.arm_elapsed_review(&status.tool_name, &status.task_id);
    }

    async fn await_initial_publication(published: tokio::sync::oneshot::Receiver<()>) {
        if let Err(error) = published.await {
            crate::logging::debug(&format!(
                "Background task ended before initial status publication: {error}"
            ));
        }
    }

    /// Runtime-owned futures cannot cross a serverless generation boundary.
    pub async fn has_live_session_tasks(&self, session_id: &str) -> bool {
        self.tasks
            .read()
            .await
            .values()
            .any(|task| task.session_id == session_id)
    }

    /// IDs only include the last six digits of epoch milliseconds and wrap
    /// every 1,000 seconds. Use the actual start instant for list and latest,
    /// including across offsets, with ID as a deterministic tiebreaker.
    fn newest_first(tasks: &mut [TaskStatusFile]) {
        tasks.sort_by_cached_key(|task| {
            std::cmp::Reverse((
                DateTime::parse_from_rfc3339(&task.started_at).ok(),
                task.task_id.clone(),
            ))
        });
    }

    /// Discover tasks written by other processes, then reconcile only running
    /// tasks. Terminal status bodies are not revisited by maintenance.
    pub async fn sweep(&self) -> usize {
        self.reconcile_indexed_running(None, true).await;
        self.task_count().await
    }

    /// Get status of a specific task
    pub async fn status(&self, task_id: &str) -> Option<TaskStatusFile> {
        let status_path = self.status_path_for(task_id);
        let status = self.read_status_file(&status_path).await?;
        let status = self
            .finalize_detached_status_if_needed(status, &status_path)
            .await;
        Some(
            self.finalize_orphaned_status_if_needed(status, &status_path)
                .await,
        )
    }

    /// Best-effort synchronous check for whether a task is still live in this process.
    pub fn is_live_task(&self, task_id: &str) -> bool {
        let Ok(tasks) = self.tasks.try_read() else {
            return false;
        };
        tasks.contains_key(task_id)
    }

    /// Subscribe before reading status to catch changes racing the initial read.
    pub fn subscribe_status_changes(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.status_changes.subscribe()
    }

    /// Live tasks publish after persisting completion or progress. Use disk
    /// as a slower safety net for these, but retain the one-second fallback
    /// for detached work and tasks owned by another process.
    pub fn wait_recheck_interval(&self, tasks: &[TaskStatusFile]) -> Duration {
        let local = tasks.iter().all(|task| {
            task.status != BackgroundTaskStatus::Running
                || (!task.detached && self.is_live_task(&task.task_id))
        });
        Duration::from_secs(if local { 5 } else { 1 })
    }

    /// Get full output of a task
    pub async fn output(&self, task_id: &str) -> Option<String> {
        let output_path = self.output_path_for(task_id);
        let output = fs::read(&output_path).await.ok()?;
        let text = String::from_utf8_lossy(&output);
        let status = self
            .read_status_summary(self.status_path_for(task_id))
            .await;
        if status.is_some_and(|status| status.detached && status.tool_name == "bash") {
            Some(
                text.split_inclusive('\n')
                    .filter(|line| {
                        !["JCODE_PROGRESS ", "JCODE_CHECKPOINT "]
                            .iter()
                            .any(|prefix| {
                                line.trim().strip_prefix(prefix).is_some_and(|rest| {
                                    serde_json::from_str::<serde_json::Value>(rest).is_ok()
                                })
                            })
                    })
                    .collect(),
            )
        } else {
            Some(text.into_owned())
        }
    }

    /// How often a stall watchdog samples output size and progress state.
    const STALL_POLL_INTERVAL: Duration = Duration::from_secs(5);
    /// Minimum accepted stall window, to keep watchdogs from spamming wakes.
    pub const MIN_STALL_WAKE_SECONDS: u64 = 30;

    /// Update delivery behavior for an existing background task.
    ///
    /// This supports retroactively enabling notify/wake after the task was already started.
    pub async fn update_delivery(
        &self,
        task_id: &str,
        notify: bool,
        wake: bool,
    ) -> Result<Option<TaskStatusFile>> {
        let _status_guard = self.progress_updates.lock().await;
        let (notify, wake) = normalize_delivery(notify, wake);
        let status_path = self.status_path_for(task_id);
        let Some(mut status) = self.read_status_file(&status_path).await else {
            return Ok(None);
        };
        let wake = wake && !status.outcome_unknown();
        status.notify = notify;
        status.wake = wake;
        let event_status = status.status.clone();
        let event_exit_code = status.exit_code;
        let event_progress = status.progress.clone();
        push_task_event(
            &mut status,
            BackgroundTaskEventRecord {
                kind: BackgroundTaskEventKind::DeliveryUpdated,
                timestamp: Utc::now().to_rfc3339(),
                message: Some(format!("notify={}, wake={}", notify, wake)),
                status: Some(event_status),
                exit_code: event_exit_code,
                progress: event_progress,
            },
        );
        self.write_status_file(&status_path, &status).await;

        if let Some(task) = self.tasks.read().await.get(task_id) {
            let _ = task.delivery_flags.send((notify, wake));
        }

        Ok(Some(status))
    }

    /// Stop tracking a running task. A true result is not proof that a
    /// remote shell stopped. Use cancel_outcome_with_grace for user feedback.
    pub async fn cancel(&self, task_id: &str) -> Result<bool> {
        self.cancel_with_grace(task_id, std::time::Duration::from_millis(400))
            .await
    }

    /// Cancel a running task, allowing detached processes a configurable grace period
    /// between TERM and KILL on Unix.
    pub async fn cancel_with_grace(
        &self,
        task_id: &str,
        graceful_timeout: std::time::Duration,
    ) -> Result<bool> {
        Ok(!matches!(
            self.cancel_outcome_with_grace(task_id, graceful_timeout)
                .await?,
            CancelOutcome::NotRunning
        ))
    }

    pub async fn cancel_outcome_with_grace(
        &self,
        task_id: &str,
        _graceful_timeout: std::time::Duration,
    ) -> Result<CancelOutcome> {
        let task = {
            let mut tasks = self.tasks.write().await;
            if let Some(task) = tasks.get(task_id)
                && !task.terminal.take()
            {
                return Ok(CancelOutcome::NotRunning);
            }
            tasks.remove(task_id)
        };
        if let Some(mut task) = task {
            task.handle.abort();
            let _ = (&mut task.handle).await;
            let _status_guard = self.progress_updates.lock().await;

            let (notify, _) = *task.delivery_flags.borrow();
            let remote_bash = is_hosted_bash(&task.tool_name, &task.session_id);
            let message = if remote_bash {
                lost_bash_receipt("Stopped waiting.")
            } else {
                "Cancelled by user".to_owned()
            };
            let mut final_status = TaskStatusFile {
                task_id: task.task_id,
                tool_name: task.tool_name,
                display_name: task.display_name,
                session_id: task.session_id,
                status: BackgroundTaskStatus::Failed,
                exit_code: None,
                error: Some(message.clone()),
                started_at: task.started_at_rfc3339,
                completed_at: Some(chrono::Utc::now().to_rfc3339()),
                duration_secs: Some(task.started_at.elapsed().as_secs_f64()),
                pid: None,
                owner_pid: Some(std::process::id()),
                owner_instance: Some(model::process_instance_token().to_string()),
                detached: false,
                completion_delivered: None,
                notify: remote_bash && notify,
                wake: false,
                progress: None,
                event_history: Vec::new(),
                stall_wake_seconds: None,
                execution_timeout_ms: None,
            };
            let event_status = final_status.status.clone();
            let event_exit_code = final_status.exit_code;
            let event_error = final_status.error.clone();
            push_task_event(
                &mut final_status,
                terminal_event_record(event_status, event_exit_code, event_error.as_deref()),
            );
            self.write_status_file(&task.status_path, &final_status)
                .await;
            let output_path = self.output_path_for(&final_status.task_id);
            final_status.publish_completion(output_path, message);

            Ok(if remote_bash {
                CancelOutcome::StoppedWaiting
            } else {
                CancelOutcome::Cancelled
            })
        } else {
            let _status_guard = self.progress_updates.lock().await;

            let status_path = self.status_path_for(task_id);
            let Some(mut status) = self.read_status_file(&status_path).await else {
                return Ok(CancelOutcome::NotRunning);
            };
            status = self
                .finalize_detached_status_locked(status, &status_path)
                .await;
            if status.status != BackgroundTaskStatus::Running || !status.detached {
                return Ok(CancelOutcome::NotRunning);
            }

            let Some(pid) = status.pid else {
                return Ok(CancelOutcome::NotRunning);
            };

            #[cfg(unix)]
            {
                let _ = crate::platform::signal_detached_process_group(pid, libc::SIGTERM);
                tokio::time::sleep(_graceful_timeout).await;
                // The leader can exit on TERM while a descendant ignores it.
                let _ = crate::platform::signal_detached_process_group(pid, libc::SIGKILL);
            }
            #[cfg(windows)]
            {
                let _ = crate::platform::signal_detached_process_group(pid, 0);
            }

            let completed_at = Utc::now();
            status.status = BackgroundTaskStatus::Failed;
            status.exit_code = None;
            status.error = Some("Cancelled by user".to_string());
            status.notify = false;
            status.wake = false;
            status.completed_at = Some(completed_at.to_rfc3339());
            status.duration_secs = Self::status_duration_secs(&status.started_at, completed_at);
            let event_status = status.status.clone();
            let event_exit_code = status.exit_code;
            let event_error = status.error.clone();
            push_task_event(
                &mut status,
                terminal_event_record(event_status, event_exit_code, event_error.as_deref()),
            );
            self.write_status_file(&status_path, &status).await;
            let output_path = self.output_path_for(&status.task_id);
            status.publish_completion(output_path, "Cancelled by user".to_string());
            Ok(CancelOutcome::Cancelled)
        }
    }

    /// Best-effort synchronous snapshot of currently running tasks.
    /// This avoids async calls in render paths.
    pub fn running_snapshot(&self) -> (usize, Vec<String>, Option<RunningBackgroundProgress>) {
        let Ok(tasks) = self.tasks.try_read() else {
            return (0, Vec::new(), None);
        };

        let mut rows: Vec<RunningBackgroundProgress> = Vec::new();
        let mut running: Vec<_> = tasks.values().collect();
        running.sort_unstable_by_key(|task| std::cmp::Reverse((task.started_at, &task.task_id)));
        for task in running {
            let status = self.running_status_snapshot(&task.task_id);
            let progress = status.as_ref().and_then(|status| status.progress.clone());
            let label = status
                .as_ref()
                .and_then(|status| status.display_name.clone())
                .or_else(|| task.display_name.clone())
                .unwrap_or_else(|| task.tool_name.clone());

            rows.push(RunningBackgroundProgress {
                task_id: task.task_id.clone(),
                tool_name: task.tool_name.clone(),
                label,
                detail: progress.map(|progress| format_progress_display(&progress, 10)),
            });
        }

        let latest = rows.iter().find(|row| row.detail.is_some()).cloned();

        (
            tasks.len(),
            rows.iter().map(|row| row.label.clone()).collect(),
            latest,
        )
    }
}

impl Default for BackgroundTaskManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Global singleton for background task manager
static BACKGROUND_MANAGER: std::sync::OnceLock<BackgroundTaskManager> = std::sync::OnceLock::new();

/// Get the global background task manager
pub fn global() -> &'static BackgroundTaskManager {
    BACKGROUND_MANAGER.get_or_init(BackgroundTaskManager::new)
}

#[cfg(test)]
mod completion_signal_tests;
#[cfg(test)]
mod tests;

#[path = "background/cleanup.rs"]
mod cleanup;

#[path = "background/reload.rs"]
mod reload;
