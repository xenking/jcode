//! `set_agent_name` and `send_agent_message`: a harness client names its
//! session as a swarm member and sends swarm DMs from it. Both ride the
//! attached connection, so the sender is always the attached session.

use super::*;

impl BridgeState {
    pub(super) fn translate_agent_message_request(
        &mut self,
        req: &str,
        api_id: u64,
        request: &Value,
    ) -> Vec<Outbound> {
        if !self.agent_messages_supported {
            return Self::error_reply(
                api_id,
                ErrorCode::UnknownRequest,
                "daemon does not advertise agent_messages_v1",
            );
        }
        let Some(from_session) = self.session_id.clone() else {
            return Self::error_reply(
                api_id,
                ErrorCode::UnknownSession,
                "agent messages need an attached session",
            );
        };
        let id = self.legacy_id();
        if req == "set_agent_name" {
            let Some(name) = request["name"].as_str() else {
                return Self::error_reply(api_id, ErrorCode::InvalidRequest, "name is required");
            };
            self.pending_simple.push((id, api_id, SimpleKind::OkOnDone));
            return vec![Outbound::Legacy(
                json!({"type": "set_session_name", "id": id, "name": name}),
            )];
        }
        let (Some(to_session), Some(message)) = (
            request["to_session"]
                .as_str()
                .filter(|to| !to.trim().is_empty()),
            request["message"]
                .as_str()
                .filter(|text| !text.trim().is_empty()),
        ) else {
            return Self::error_reply(
                api_id,
                ErrorCode::InvalidRequest,
                "to_session and message are required",
            );
        };
        let recipient_swarm = match request.get("recipient_swarm") {
            Some(Value::Bool(flag)) => *flag,
            None => false,
            Some(_) => {
                return Self::error_reply(
                    api_id,
                    ErrorCode::InvalidRequest,
                    "recipient_swarm must be a boolean",
                );
            }
        };
        if recipient_swarm && !self.agent_messages_recipient_swarm_supported {
            return Self::error_reply(
                api_id,
                ErrorCode::UnknownRequest,
                "daemon does not advertise agent_messages_recipient_swarm_v1",
            );
        }
        self.pending_simple
            .push((id, api_id, SimpleKind::AgentMessage { queued: false }));
        let mut legacy = json!({
            "type": "comm_message",
            "id": id,
            "from_session": from_session,
            "to_session": to_session,
            "message": message,
            "require_target": true,
        });
        if let Some(tldr) = request["tldr"].as_str() {
            legacy["tldr"] = json!(tldr);
        }
        if recipient_swarm {
            legacy["recipient_swarm"] = json!(true);
        }
        vec![Outbound::Legacy(legacy)]
    }

    /// A `swarm_message` receipt for a pending DM: remember whether jcode
    /// queued it instead of waking the recipient. True when it was ours.
    pub(super) fn note_agent_message_receipt(&mut self, event: &Value) -> bool {
        let id = event["id"].as_u64().unwrap_or(0);
        let Some((_, _, SimpleKind::AgentMessage { queued })) =
            self.pending_simple.iter_mut().find(|(pending, _, kind)| {
                *pending == id && matches!(kind, SimpleKind::AgentMessage { .. })
            })
        else {
            return false;
        };
        *queued = event["data"]["status"] == "queued_cold";
        true
    }

    /// `done` for a pending DM.
    pub(super) fn agent_message_done(&mut self, id: u64) -> Option<ServerFrame> {
        let index = self.pending_simple.iter().position(|(pending, _, kind)| {
            *pending == id && matches!(kind, SimpleKind::AgentMessage { .. })
        })?;
        let (_, api_id, kind) = self.pending_simple.remove(index);
        let SimpleKind::AgentMessage { queued } = kind else {
            return None;
        };
        Some(ServerFrame::reply(
            api_id,
            ApiEvent::AgentMessageSent {
                session_id: self.session_id.as_deref().unwrap_or("").to_owned(),
                queued,
            },
        ))
    }
}
