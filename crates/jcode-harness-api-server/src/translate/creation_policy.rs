use super::*;

impl BridgeState {
    pub(super) fn creation_ceiling(
        &self,
        req: &str,
        request: &Value,
    ) -> Result<Option<Vec<String>>, &'static str> {
        if req != "create_session" {
            return Ok(None);
        }
        let Ok(jcode_harness_api::ApiRequest::CreateSession {
            agent_started,
            read_only,
            tool_allowlist,
            followup_policy,
            ..
        }) = serde_json::from_value(request.clone())
        else {
            return Err("Invalid create_session options");
        };
        if agent_started {
            if self.session_id.is_some() || self.pending_attach_id.is_some() {
                return Err("Agent-started creation requires a fresh connection");
            }
            if !self.agent_started_session_supported {
                return Err("Daemon does not support agent-started sessions");
            }
        }
        if followup_policy.is_some() {
            if self.session_id.is_some() || self.pending_attach_id.is_some() {
                return Err("A follow-up policy requires a fresh connection at creation");
            }
            if !self.session_followup_policy_supported {
                return Err("Daemon does not support session_followup_policy");
            }
        }
        if !read_only && tool_allowlist.is_none() {
            return Ok(None);
        }
        if self.session_id.is_some() || self.pending_attach_id.is_some() {
            return Err("Restricted create_session requires a fresh connection");
        }
        if !self.session_tool_policy_supported {
            return Err("Daemon does not support session_tool_policy");
        }
        if !read_only {
            return Ok(tool_allowlist);
        }
        Ok(Some(
            ["read", "agentgrep"]
                .into_iter()
                .filter(|name| {
                    tool_allowlist
                        .as_ref()
                        .is_none_or(|list| list.iter().any(|s| s == name))
                })
                .map(str::to_owned)
                .collect(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_followup_policy_is_applied_at_create_and_requires_daemon_support() {
        let policy = json!({"todo_reminders": false, "auto_poke": true, "todo_gate_digest": false});
        let request = json!({"req": "create_session", "followup_policy": policy});
        let mut state = BridgeState::default();
        assert!(matches!(
            state.api_request_to_legacy(&request).as_slice(),
            [Outbound::Reply(_)]
        ));
        state.session_followup_policy_supported = true;
        let invalid =
            json!({"req": "create_session", "followup_policy": {"todo_reminders": false}});
        assert!(matches!(
            state.api_request_to_legacy(&invalid).as_slice(),
            [Outbound::Reply(_)]
        ));
        assert!(
            matches!(&state.api_request_to_legacy(&request)[0], Outbound::Legacy(frame)
            if frame["type"] == "subscribe" && frame["followup_policy"] == policy)
        );
    }

    #[test]
    fn restricted_creation_is_atomic_and_fails_closed() {
        for (options, expected) in [
            (json!({"read_only":true}), json!(["read", "agentgrep"])),
            (json!({"tool_allowlist":[]}), json!([])),
            (
                json!({"read_only":true,"tool_allowlist":["bash","read"]}),
                json!(["read"]),
            ),
        ] {
            let mut request = options;
            request["req"] = json!("create_session");
            let mut state = BridgeState::default();
            assert!(matches!(
                state.api_request_to_legacy(&request).as_slice(),
                [Outbound::Reply(_)]
            ));
            state.session_tool_policy_supported = true;
            let frames = state.api_request_to_legacy(&request);
            assert!(
                matches!(&frames[0], Outbound::Legacy(subscribe) if subscribe["tool_allowlist"]==expected)
            );
            assert!(matches!(
                state.api_request_to_legacy(&request).as_slice(),
                [Outbound::Reply(_)]
            ));
        }
    }
}
