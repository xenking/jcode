/// Result of stopping a batch of swarm sessions: which stops succeeded and
/// which failed (with reasons). Split from the human-readable formatting so
/// callers like the mid-run capacity recovery can count freed slots.
pub(super) struct WorkerCleanupOutcome {
    stopped: Vec<String>,
    pending: Vec<String>,
    failed: Vec<String>,
}

impl WorkerCleanupOutcome {
    pub(super) fn new(stopped: Vec<String>, pending: Vec<String>, failed: Vec<String>) -> Self {
        Self {
            stopped,
            pending,
            failed,
        }
    }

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
