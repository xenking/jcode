use super::*;

impl BridgeState {
    pub(super) fn translate_runtime_command_result(&mut self, event: &Value) -> Vec<ServerFrame> {
        if self.note_agent_message_receipt(event) {
            return vec![];
        }
        let id = event["id"].as_u64().unwrap_or(0);
        let Some(index) = self.pending_simple.iter().position(|(pending, _, kind)| {
            *pending == id
                && matches!(
                    kind,
                    SimpleKind::RuntimeCommand
                        | SimpleKind::StoredResult { .. }
                        | SimpleKind::PersistentBudget(_)
                )
        }) else {
            return vec![];
        };
        let (_, api_id, kind) = self.pending_simple.remove(index);
        let Ok(command) = serde_json::from_value(event["command"].clone()) else {
            return vec![ServerFrame::reply(
                api_id,
                ApiEvent::Error {
                    code: ErrorCode::Internal,
                    message: "Invalid runtime command response".into(),
                },
            )];
        };
        let stored = command == jcode_harness_api::RuntimeCommand::StoredResult;
        let budget = command == jcode_harness_api::RuntimeCommand::PersistentBudget;
        let matches_request = match kind {
            SimpleKind::PersistentBudget(session) => budget && self.confirmed_attachment(&session),
            SimpleKind::StoredResult {
                session,
                call,
                handle,
            } => {
                let data = &event["data"];
                stored
                    && self.stored_result_attached(&session)
                    && data["session_id"] == session
                    && data["call_id"] == call
                    && data["handle"] == handle
            }
            _ => !stored && !budget,
        };
        if !matches_request {
            return vec![ServerFrame::reply(
                api_id,
                ApiEvent::Error {
                    code: ErrorCode::UnknownSession,
                    message: if budget {
                        "Persistent budget attachment changed"
                    } else {
                        "Stored result attachment changed"
                    }
                    .into(),
                },
            )];
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_budget_requires_support_and_rechecks_the_attachment() {
        let request = json!({"id":41,"req":"runtime_command","command":"persistent_budget","session_id":"s1","args":["90"]});
        let mut bridge = BridgeState {
            runtime_commands_supported: true,
            session_id: Some("s1".into()),
            ..Default::default()
        };
        let refused = |state: &mut BridgeState| {
            assert!(matches!(
                &state.api_request_to_legacy(&request)[..],
                [Outbound::Reply(ServerFrame {
                    event: ApiEvent::Error { .. },
                    ..
                })]
            ));
            assert!(state.pending_simple.is_empty());
        };
        refused(&mut bridge);
        bridge.persistent_budget_supported = true;
        bridge.session_id = Some("other".into());
        refused(&mut bridge);
        bridge.session_id = Some("s1".into());
        bridge.pending_attach_id = Some((7, 8, Some("other".into())));
        refused(&mut bridge);
        bridge.pending_attach_id = None;
        for scenario in ["ok", "busy", "switched"] {
            let [Outbound::Legacy(wire)] = &bridge.api_request_to_legacy(&request)[..] else {
                panic!("expected an attached budget request")
            };
            assert_eq!(wire["args"], request["args"]);
            let mut response = json!({"id":wire["id"], "type":"runtime_command_result","command":"persistent_budget","data":{"minutes":90}});
            if scenario == "switched" {
                bridge.session_id = Some("other".into());
            } else if scenario == "busy" {
                response = json!({"id":wire["id"],"type":"error","message":"Session is busy"});
            }
            bridge.observed_turn_active = true;
            let frames = bridge.legacy_event_to_api(&response);
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].reply_to, Some(41));
            assert!(bridge.observed_turn_active);
            assert!(bridge.pending_simple.is_empty());
            if scenario == "ok" {
                assert!(
                    matches!(&frames[0].event, ApiEvent::RuntimeCommandResult {data,..} if data["minutes"] == 90)
                );
            } else {
                assert!(matches!(&frames[0].event, ApiEvent::Error { .. }));
            }
        }
    }

    #[test]
    fn stored_result_requires_confirmed_local_access_and_drops_stale_replies() {
        let handle = format!("result:{}", "c".repeat(64));
        let request = json!({"id":42,"req":"runtime_command","command":"stored_result","session_id":"s1","args":["original",handle]});
        let mut bridge = BridgeState {
            runtime_commands_supported: true,
            session_id: Some("s1".into()),
            ..Default::default()
        };
        let refused = |state: &mut BridgeState, req: &Value| {
            assert!(matches!(
                &state.api_request_to_legacy(req)[..],
                [Outbound::Reply(ServerFrame {
                    event: ApiEvent::Error { .. },
                    ..
                })]
            ));
            assert!(state.pending_simple.is_empty());
        };
        refused(&mut bridge, &request);
        bridge.stored_result_supported = true;
        bridge.pending_attach_id = Some((7, 8, Some("s1".into())));
        refused(&mut bridge, &request);
        bridge.pending_attach_id = None;
        let mut wrong = request.clone();
        wrong["session_id"] = json!("other");
        refused(&mut bridge, &wrong);
        wrong = request.clone();
        wrong["args"] = json!(["call", "result:../other"]);
        refused(&mut bridge, &wrong);
        for fault in [
            "call_id",
            "handle",
            "session_id",
            "switch",
            "pending",
            "detach",
            "denied",
            "none",
        ] {
            let [Outbound::Legacy(wire)] = &bridge.api_request_to_legacy(&request)[..] else {
                panic!("expected one native request")
            };
            assert_eq!(wire["type"], "runtime_command");
            assert_eq!(wire["args"], request["args"]);
            let mut reply = json!({"type":"runtime_command_result","command":"stored_result","id":wire["id"],"data":{"call_id":"original","session_id":"s1","handle":handle,"bytes":6,"text":"hidden"}});
            match fault {
                "none" => {}
                "switch" => bridge.session_id = Some("changed".into()),
                "pending" => bridge.pending_attach_id = Some((11, 12, Some("s1".into()))),
                "detach" => bridge.pending_simple.push((121, 122, SimpleKind::Detach)),
                "denied" => reply = json!({"type":"error","id":wire["id"],"message":"unavailable"}),
                field => reply["data"][field] = json!("wrong"),
            }
            bridge.observed_turn_active = true;
            let frames = bridge.legacy_event_to_api(&reply);
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].reply_to, Some(42));
            assert!(bridge.observed_turn_active);
            if fault == "detach" {
                assert_eq!(
                    bridge.pending_simple.pop(),
                    Some((121, 122, SimpleKind::Detach))
                );
            }
            assert!(bridge.pending_simple.is_empty());
            if fault == "none" {
                assert!(
                    matches!(&frames[0].event,ApiEvent::RuntimeCommandResult{data,..} if data["text"]=="hidden")
                );
            } else {
                assert!(matches!(&frames[0].event, ApiEvent::Error { .. }));
                assert!(!serde_json::to_string(&frames).unwrap().contains("hidden"));
            }
            assert!(bridge.legacy_event_to_api(&json!({"id":wire["id"],"type":"runtime_command_result","command":"stored_result","data":reply["data"]})).is_empty());
            bridge.session_id = Some("s1".into());
            bridge.pending_attach_id = None;
        }
    }
}
