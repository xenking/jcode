use super::*;

impl BridgeState {
    pub(super) fn translate_runtime_command_result(&mut self, event: &Value) -> Vec<ServerFrame> {
        if self.note_agent_message_receipt(event) {
            return vec![];
        }
        let Some(api_id) = self.take_simple(
            event["id"].as_u64().unwrap_or(0),
            SimpleKind::RuntimeCommand,
        ) else {
            return vec![];
        };
        let Ok(command) = serde_json::from_value(event["command"].clone()) else {
            return vec![ServerFrame::reply(
                api_id,
                ApiEvent::Error {
                    code: ErrorCode::Internal,
                    message: "Invalid runtime command response".into(),
                },
            )];
        };
        vec![ServerFrame::reply(
            api_id,
            ApiEvent::RuntimeCommandResult {
                session_id: self.session_id.clone().unwrap_or_default(),
                command,
                data: event["data"].clone(),
                message: event["message"].as_str().unwrap_or("").into(),
            },
        )]
    }
}
