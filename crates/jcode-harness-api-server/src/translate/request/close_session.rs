use super::*;

impl BridgeState {
    pub(super) fn translate_close_session(
        &mut self,
        api_id: u64,
        request: &Value,
    ) -> Vec<Outbound> {
        if !self.session_close_supported {
            return Self::error_reply(
                api_id,
                ErrorCode::UnknownRequest,
                "daemon does not advertise session_close",
            );
        }
        let Some(session_id) = request["session_id"].as_str().filter(|id| !id.is_empty()) else {
            return Self::error_reply(
                api_id,
                ErrorCode::InvalidRequest,
                "session_id must not be empty",
            );
        };
        let id = self.legacy_id();
        self.pending_simple
            .push((id, api_id, SimpleKind::SessionClosed));
        vec![Outbound::Legacy(
            json!({"type": "close_session", "id": id, "session_id": session_id}),
        )]
    }
}
