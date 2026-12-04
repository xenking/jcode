use super::*;

impl RemoteConnection {
    /// Execute a daemon-owned command without submitting a conversation turn.
    pub async fn runtime_command(&mut self, command: &str, args: Vec<String>) -> Result<u64> {
        let id = self.next_request_id;
        self.next_request_id += 1;
        self.send_request(Request::RuntimeCommand {
            id,
            command: command.to_string(),
            args,
        })
        .await?;
        self.pending_runtime_commands.insert(id);
        Ok(id)
    }

    /// Runtime failures share the Error wire variant with chat failures. Keep
    /// request ownership so the client can render them without ending a turn.
    pub(super) fn finish_runtime_command(&mut self, id: u64) -> bool {
        self.pending_runtime_commands.remove(&id)
    }

    pub(crate) async fn cancel_rollout(&mut self, rollout_id: String) -> Result<()> {
        let id = self.next_request_id;
        self.next_request_id += 1;
        self.pending_runtime_commands.insert(id);
        self.send_request(Request::CancelRollout { id, rollout_id })
            .await
    }
}
