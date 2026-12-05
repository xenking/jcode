use super::*;

/// State of one durable `await-*` dependency inside a multi-target wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AwaitWaitStatus {
    Running,
    Resolved,
    Expired,
}

impl AwaitWaitStatus {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Resolved => "completed",
            Self::Expired => "expired",
        }
    }

    pub(super) fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }

    /// An expired wait will never resolve, so `first_failure` stops on it.
    pub(super) fn is_failure(self) -> bool {
        matches!(self, Self::Expired)
    }
}

/// One durable dependency observed during a multi-target wait.
#[derive(Clone, Debug)]
pub(super) struct AwaitWaitState {
    pub(super) id: String,
    pub(super) status: AwaitWaitStatus,
    pub(super) summary: Option<String>,
}

impl AwaitWaitState {
    /// Read the durable state without requiring a live process. A record that
    /// is gone (expired, superseded, or never written) is unknown, not finished.
    pub(super) fn observe(id: &str) -> Option<Self> {
        let dependency = crate::todo::await_dependency::load(&crate::storage::runtime_dir(), id)?;
        let summary = dependency.outcome_summary();
        let status = match (summary.is_some(), dependency.is_running()) {
            (true, _) => AwaitWaitStatus::Resolved,
            (false, true) => AwaitWaitStatus::Running,
            (false, false) => AwaitWaitStatus::Expired,
        };
        Some(Self {
            id: id.to_string(),
            status,
            summary,
        })
    }
}

/// Result of a wait over more than one target, process-backed or durable.
#[derive(Debug)]
struct WaitManyOutcome {
    reason: String,
    tasks: Vec<background::TaskStatusFile>,
    dependencies: Vec<AwaitWaitState>,
    /// Ids that matched neither a task nor a durable dependency.
    unknown: Vec<String>,
}

pub(super) async fn wait_on_await_dependency(
    ctx: &ToolContext,
    id: &str,
    wait_duration: Duration,
) -> Result<ToolOutput> {
    let deadline = Instant::now() + wait_duration;
    let incoming = crate::incoming_message::watch(&ctx.session_id);
    let mut completions = crate::await_members_state::subscribe_await_completion();
    let _wait_guard = crate::wait_registry::register(&ctx.session_id, "Waiting for swarm members");
    let metadata = |reason: &str| {
        json!({
            "task_id": id,
            "wait_reason": reason,
            "timed_out": reason == "timeout",
        })
    };
    loop {
        let dependency = load_await_dependency(id)?;
        if let Some(summary) = dependency.outcome_summary() {
            return Ok(
                ToolOutput::new(format!("Await dependency {id} resolved.\n{summary}"))
                    .with_title(format!("bg wait {id}"))
                    .with_metadata(metadata("completed")),
            );
        }
        if !dependency.is_running() {
            return Ok(
                ToolOutput::new(format!("Await dependency {id} expired before resolving."))
                    .with_title(format!("bg wait {id}"))
                    .with_metadata(metadata("expired")),
            );
        }
        if incoming.is_pending() {
            return Ok(ToolOutput::new(format!(
                "{USER_MESSAGE_NOTE}\n\nAwait dependency {id} is still running."
            ))
            .with_title(format!("bg wait {id}"))
            .with_metadata(metadata("user_message")));
        }
        if Instant::now() >= deadline {
            return Ok(ToolOutput::new(format!(
                "Await dependency {id} is still running after the wait window."
            ))
            .with_title(format!("bg wait {id}"))
            .with_metadata(metadata("timeout")));
        }
        // A different process may commit the file after a daemon replacement.
        let recheck = deadline.min(Instant::now() + Duration::from_millis(250));
        tokio::select! {
            _ = completions.changed() => {}
            _ = incoming.arrived() => {}
            _ = tokio::time::sleep_until(recheck.into()) => {}
        }
    }
}
