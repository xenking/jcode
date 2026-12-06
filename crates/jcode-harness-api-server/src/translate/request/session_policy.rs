use super::*;

impl BridgeState {
    pub(super) fn session_policy_request(
        &mut self,
        req: &str,
        api_id: u64,
        request: &Value,
    ) -> Vec<Outbound> {
        match req {
            "set_spawn_grant" => {
                let Some(target) = request["target_session_id"].as_str() else {
                    return Self::error_reply(
                        api_id,
                        ErrorCode::InvalidRequest,
                        "missing target session",
                    );
                };
                let Ok(grant) = serde_json::from_value::<jcode_session_types::SpawnGrantEdit>(
                    request["grant"].clone(),
                ) else {
                    return Self::error_reply(
                        api_id,
                        ErrorCode::InvalidRequest,
                        "invalid spawn grant",
                    );
                };
                let id = self.legacy_id();
                self.pending_simple.push((id, api_id, SimpleKind::OkOnDone));
                vec![Outbound::Legacy(json!({
                    "type": "set_spawn_grant", "id": id, "target_session_id": target, "grant": grant,
                }))]
            }
            "set_session_env" => {
                let valid = request
                    .get("env")
                    .and_then(Value::as_object)
                    .is_some_and(|env| env.values().all(Value::is_string));
                if !valid {
                    return Self::error_reply(
                        api_id,
                        ErrorCode::InvalidRequest,
                        "set_session_env requires an env object containing string values",
                    );
                }
                let id = self.legacy_id();
                self.pending_simple.push((id, api_id, SimpleKind::OkOnDone));
                vec![Outbound::Legacy(json!({
                    "type": "set_session_env", "id": id, "env": request["env"].clone()
                }))]
            }
            "set_session_saved" => {
                let id = self.legacy_id();
                self.pending_simple.push((id, api_id, SimpleKind::OkOnDone));
                let mut save = json!({
                    "type": "set_session_saved",
                    "id": id,
                    "saved": request["saved"].as_bool().unwrap_or(true),
                });
                if let Some(label) = request["label"].as_str() {
                    save["label"] = json!(label);
                }
                vec![Outbound::Legacy(save)]
            }
            _ => unreachable!("session policy requests are routed by name"),
        }
    }
}
