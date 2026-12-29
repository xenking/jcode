use super::*;
use crate::tool::ToolOutput;
use tokio::task::JoinHandle;

const MAX_PARALLEL_READS: usize = 4;
type Handle = (JoinHandle<Result<ToolOutput>>, Instant);
type Receipt = tokio::sync::oneshot::Receiver<(i64, std::time::Duration)>;

pub(super) struct ToolClock {
    wall_ms: i64,
    started: Instant,
    parallel: Option<Receipt>,
}

impl ToolClock {
    pub fn start() -> Self {
        Self {
            wall_ms: chrono::Utc::now().timestamp_millis(),
            started: Instant::now(),
            parallel: None,
        }
    }

    pub fn finish(self) -> (Option<i64>, std::time::Duration) {
        match self.parallel {
            None => (Some(self.wall_ms), self.started.elapsed()),
            Some(mut receipt) => match receipt.try_recv() {
                Ok((start, elapsed)) => (Some(start), elapsed),
                Err(_) => (None, self.started.elapsed()),
            },
        }
    }
}

#[derive(Default)]
pub(super) struct ParallelReads(HashMap<String, (Handle, Receipt)>);

impl ParallelReads {
    pub fn take(&mut self, id: &str, clock: &mut ToolClock) -> Option<Handle> {
        let (handle, receipt) = self.0.remove(id)?;
        clock.parallel = Some(receipt);
        Some(handle)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for ParallelReads {
    fn drop(&mut self) {
        for (handle, _) in self.0.values() {
            handle.0.abort();
        }
    }
}

impl Agent {
    pub(super) async fn start_parallel_reads(
        &self,
        calls: &[ToolCall],
        sdk_results: &HashMap<String, (String, bool)>,
        message_id: &str,
    ) -> ParallelReads {
        let mut eligible = Vec::new();
        let mut seen = HashSet::new();
        for call in calls.iter().take(MAX_PARALLEL_READS) {
            if call.validation_error().is_some()
                || sdk_results.contains_key(&call.id)
                || self.validate_tool_allowed(&call.name).is_err()
                || !seen.insert(&call.id)
            {
                break;
            }
            let ctx = ToolContext {
                session_id: self.session.id().to_owned(),
                message_id: message_id.to_string(),
                tool_call_id: call.id.clone(),
                working_dir: self.working_dir().map(PathBuf::from),
                stdin_request_tx: self.stdin_request_tx.clone(),
                graceful_shutdown_signal: Some(self.graceful_shutdown.clone()),
                execution_mode: ToolExecutionMode::AgentTurn,
            };
            if !self
                .registry
                .effect(&call.name, &call.input, &ctx)
                .await
                .parallel_safe()
            {
                break;
            }
            eligible.push((call, ctx));
        }
        if eligible.len() < 2
            || crate::turn_activity::global()
                .boundary_request(self.session.id())
                .is_some()
        {
            return ParallelReads::default();
        }
        let mut pending = ParallelReads::default();
        for (call, ctx) in eligible {
            let registry = self.registry.clone();
            let name = call.name.clone();
            let input = call.input.clone();
            let (timing, receipt) = tokio::sync::oneshot::channel();
            let started = Instant::now();
            let Some(handle) =
                crate::runtime_activity::spawn_session(self.session.id(), async move {
                    let start = chrono::Utc::now().timestamp_millis();
                    let clock = Instant::now();
                    let result = registry.execute_parallel_read(&name, input, ctx).await;
                    if timing.send((start, clock.elapsed())).is_err() {
                        crate::logging::debug("Parallel read timing receiver disconnected");
                    }
                    result
                })
            else {
                return ParallelReads::default();
            };
            pending
                .0
                .insert(call.id.clone(), ((handle, started), receipt));
        }
        pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_trace_delayed_join_uses_only_the_workers_own_interval() {
        let (send, read) = tokio::sync::oneshot::channel();
        let measured = (1_000, std::time::Duration::from_millis(35));
        send.send(measured).unwrap();
        let mut join = ToolClock::start();
        join.parallel = Some(read);
        assert_eq!(join.finish(), (Some(measured.0), measured.1));

        let (_unfinished, read) = tokio::sync::oneshot::channel();
        let mut interrupted = ToolClock::start();
        interrupted.parallel = Some(read);
        assert!(interrupted.finish().0.is_none());
        assert!(ToolClock::start().finish().0.is_some());
    }
}
