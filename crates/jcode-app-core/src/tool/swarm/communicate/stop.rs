use super::{REQUEST_ID, Request, ServerEvent, ToolContext, ensure_success, send_request};

/// Result of stopping a batch of swarm sessions: which stops succeeded and
/// which failed (with reasons). Split from the human-readable formatting so
/// callers like the mid-run capacity recovery can count freed slots.
pub(super) struct WorkerCleanupOutcome {
    stopped: Vec<String>,
    pending: Vec<String>,
    failed: Vec<String>,
}

impl WorkerCleanupOutcome {
    pub(super) fn no_success(&self) -> bool {
        self.stopped.is_empty() && self.pending.is_empty()
    }

    pub(super) fn describe(&self) -> String {
        let mut output = String::new();
        if self.stopped.is_empty() {
            output.push_str("Stopped no swarm workers.");
        } else {
            output.push_str(&format!(
                "Stopped {} swarm worker(s): {}",
                self.stopped.len(),
                self.stopped.join(", ")
            ));
        }
        if !self.pending.is_empty() {
            output.push_str(&format!("\nStop pending: {}", self.pending.join(", ")));
        }
        if !self.failed.is_empty() {
            output.push_str(&format!(
                "\nFailed to stop {} worker(s): {}",
                self.failed.len(),
                self.failed.join(", ")
            ));
        }
        output
    }
}

pub(super) async fn stop_swarm_sessions(
    ctx: &ToolContext,
    candidates: Vec<String>,
    force: bool,
) -> WorkerCleanupOutcome {
    let mut stopped = Vec::new();
    let mut pending = Vec::new();
    let mut failed = Vec::new();
    for target in candidates {
        let request = Request::CommStop {
            id: REQUEST_ID,
            session_id: ctx.session_id.clone(),
            target_session: target.clone(),
            force: Some(force),
        };
        match send_request(request).await {
            Ok(ServerEvent::RosterStopQueued { host, .. }) => {
                pending.push(format!("{target} on {host}"))
            }
            Ok(response) => match ensure_success(&response) {
                Ok(()) => stopped.push(target),
                Err(error) => failed.push(format!("{} ({})", target, error)),
            },
            Err(error) => failed.push(format!("{} ({})", target, error)),
        }
    }
    WorkerCleanupOutcome {
        stopped,
        pending,
        failed,
    }
}
