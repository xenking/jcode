use super::*;

impl BridgeState {
    pub(super) fn runtime_command_request(
        &mut self,
        request: &Value,
        api_id: u64,
    ) -> Vec<Outbound> {
        if !self.runtime_commands_supported {
            return Self::error_reply(
                api_id,
                ErrorCode::UnknownRequest,
                "The connected daemon does not support structured commands. Updating Desktop alone does not replace a running daemon. When active work has finished, update Jcode on the runtime host, then run `jcode server reload` for a state-preserving upgrade and reconnect Desktop. Do not stop or kill the daemon while sessions are active.",
            );
        }
        let parsed = serde_json::from_value::<jcode_harness_api::ApiRequest>(request.clone());
        let Ok(jcode_harness_api::ApiRequest::RuntimeCommand {
            command,
            args,
            session_id,
        }) = parsed
        else {
            return Self::error_reply(
                api_id,
                ErrorCode::InvalidRequest,
                "Invalid runtime command request",
            );
        };
        if session_id.is_empty() {
            return Self::error_reply(
                api_id,
                ErrorCode::InvalidRequest,
                "session_id must not be empty",
            );
        }
        if command == jcode_harness_api::RuntimeCommand::WorkerBudget
            && (self.session_id.as_deref() != Some(session_id.as_str())
                || self.pending_attach_id.is_some())
        {
            return Self::error_reply(
                api_id,
                ErrorCode::UnknownSession,
                "worker_budget requires a confirmed attachment to the requested session",
            );
        }
        if command == jcode_harness_api::RuntimeCommand::FollowupPolicy
            && !self.session_followup_policy_supported
        {
            return Self::error_reply(
                api_id,
                ErrorCode::UnknownRequest,
                "Daemon does not support session_followup_policy",
            );
        }
        let kind = if command == jcode_harness_api::RuntimeCommand::PersistentBudget {
            if !self.persistent_budget_supported {
                return Self::error_reply(
                    api_id,
                    ErrorCode::UnknownRequest,
                    "Persistent budget is not supported by this daemon",
                );
            }
            if !self.confirmed_attachment(&session_id) {
                return Self::error_reply(
                    api_id,
                    ErrorCode::UnknownSession,
                    "Persistent budget requires the attached session",
                );
            }
            SimpleKind::PersistentBudget(session_id)
        } else if command == jcode_harness_api::RuntimeCommand::StoredResult {
            if !self.stored_result_attached(&session_id) {
                return Self::error_reply(
                    api_id,
                    if self.stored_result_supported {
                        ErrorCode::UnknownSession
                    } else {
                        ErrorCode::UnknownRequest
                    },
                    "Stored results require a confirmed local session",
                );
            }
            let [call, handle] = args.as_slice() else {
                return Self::error_reply(
                    api_id,
                    ErrorCode::InvalidRequest,
                    "Expected a call ID and result handle",
                );
            };
            if call.is_empty()
                || call.len() > 512
                || !handle
                    .strip_prefix("result:")
                    .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Self::error_reply(
                    api_id,
                    ErrorCode::InvalidRequest,
                    "Invalid result reference",
                );
            }
            SimpleKind::StoredResult {
                session: session_id,
                call: call.clone(),
                handle: handle.clone(),
            }
        } else {
            SimpleKind::RuntimeCommand
        };
        let id = self.legacy_id();
        self.pending_simple.push((id, api_id, kind));
        vec![Outbound::Legacy(
            json!({"type": "runtime_command", "id": id, "command": command, "args": args}),
        )]
    }
}
