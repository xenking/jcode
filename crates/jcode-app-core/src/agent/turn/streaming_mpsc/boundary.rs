use super::*;

impl Agent {
    pub(super) async fn yield_after_streamed_tools(&mut self) -> bool {
        // The gateway sends a receipt here instead of committing a partial answer.
        !self.is_graceful_shutdown() && crate::serverless_runtime::yield_after_tools(self).await
    }

    pub(super) async fn wait_at_rollout_boundary(
        &mut self,
        unstarted: &[ToolCall],
    ) -> Result<bool> {
        let activity = crate::turn_activity::global();
        let session = self.session.id().to_owned();
        while let Some(drain) = activity.boundary_request(&session) {
            let pending = super::reload_resume::pending_tool_uses(&self.session);
            if !pending
                .iter()
                .map(|tool| &tool.id)
                .eq(unstarted.iter().map(|tool| &tool.id))
            {
                return Ok(!self.is_graceful_shutdown());
            }
            self.persist_session_now()?;
            if let Some(_parked) = activity.park_boundary(
                &session,
                drain,
                unstarted.iter().map(|tool| tool.id.clone()).collect(),
            ) {
                tokio::select! {
                    biased;
                    _ = self.graceful_shutdown.notified() => return Ok(false),
                    () = activity.boundary_released(&session, drain) => (),
                }
            }
        }
        Ok(!self.is_graceful_shutdown())
    }

    #[cfg(test)]
    pub(in crate::agent) async fn run_turn_streaming_mpsc(
        &mut self,
        raw_event_tx: mpsc::UnboundedSender<ServerEvent>,
    ) -> Result<()> {
        let lease = self.claim_server_turn()?;
        self.run_reserved_turn_streaming_mpsc(&lease, raw_event_tx)
            .await
    }
}
