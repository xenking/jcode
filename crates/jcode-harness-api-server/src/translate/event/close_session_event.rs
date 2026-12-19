use super::*;

impl BridgeState {
    pub(super) fn translate_session_closed_event(&mut self, event: &Value) -> Vec<ServerFrame> {
        let id = event["id"].as_u64().unwrap_or(0);
        let Some(api_id) = self.take_simple(id, SimpleKind::SessionClosed) else {
            return vec![];
        };
        let session_id = event["session_id"].as_str().unwrap_or("").to_string();
        let dropped_queued_prompts = event["dropped_queued_prompts"]
            .as_u64()
            .unwrap_or(0)
            .min(u32::MAX as u64) as u32;
        if self.session_id.as_deref() == Some(session_id.as_str()) {
            self.release_closed_attachment();
        }
        vec![ServerFrame::reply(
            api_id,
            ApiEvent::SessionClosed {
                session_id,
                dropped_queued_prompts,
            },
        )]
    }

    pub(super) fn close_session_error_reply(
        &mut self,
        id: u64,
        event: &Value,
    ) -> Option<ServerFrame> {
        let api_id = self.take_simple(id, SimpleKind::SessionClosed)?;
        Some(ServerFrame::reply(
            api_id,
            ApiEvent::Error {
                code: ErrorCode::UnknownSession,
                message: event["message"].as_str().unwrap_or("").to_string(),
            },
        ))
    }

    fn release_closed_attachment(&mut self) {
        self.owns_attachment = false;
        self.session_id = None;
        self.turn_fence = Default::default();
        self.observed_turn_active = false;
        self.activity_version += 1;
        self.turn_stop_reason = None;
        self.turn_usage = Default::default();
        self.observed_turn_active = false;
        self.text_message_id = None;
        self.text_attempt.clear();
        self.pending_message_id = None;
        self.pending_soft_interrupt_ids.clear();
    }
}
