use super::*;

#[test]
fn embedded_handoff_requires_live_targeted_subscribe_only() {
    for (require_live, request, expected_target, expected_live) in [
        (
            true,
            json!({"id": 1, "req": "attach_session", "session_id": "target"}),
            Some("target"),
            Some(true),
        ),
        (
            false,
            json!({"id": 1, "req": "attach_session", "session_id": "target"}),
            Some("target"),
            None,
        ),
        (true, json!({"id": 1, "req": "create_session"}), None, None),
    ] {
        let mut state = BridgeState {
            require_live,
            ..BridgeState::default()
        };
        let frames = state.api_request_to_legacy(&request);
        let Outbound::Legacy(subscribe) = &frames[0] else {
            panic!("expected subscribe: {frames:?}");
        };
        assert_eq!(subscribe["type"], "subscribe");
        assert_eq!(subscribe["target_session_id"].as_str(), expected_target);
        assert_eq!(subscribe["require_live"].as_bool(), expected_live);
    }
}

#[test]
fn mcp_ready_from_empty_config_follows_correlated_attach() {
    let mut state = BridgeState {
        pending_attach_id: Some((101, 7, None)),
        ..Default::default()
    };
    let sid = "mcp-attach-fixture";
    let ready = json!({"type":"mcp_ready","session_id":sid,"tool_count":0,"failed_servers":[]});
    assert!(state.legacy_event_to_api(&ready).is_empty());
    let frames = state.legacy_event_to_api(
        &json!({"type":"state","id":101,"session_id":sid,"is_processing":false}),
    );
    assert!(matches!(&frames[0].event, ApiEvent::Attached { .. }));
    assert!(
        matches!(&frames[1].event, ApiEvent::McpReady { session_id, tool_count: 0, failed_servers } if session_id == sid && failed_servers.is_empty())
    );
}

#[test]
fn mcp_ready_preserves_source_session_and_reports_partial_failure() {
    let mut state = BridgeState {
        session_id: Some("current".into()),
        ..Default::default()
    };
    assert!(
        state
            .legacy_event_to_api(&json!({"type":"mcp_status","servers":["fast:1"]}))
            .is_empty()
    );
    let frames = state.legacy_event_to_api(&json!({"type":"mcp_ready","session_id":"original","tool_count":1,"failed_servers":["slow"]}));
    assert!(
        matches!(frames.as_slice(), [ServerFrame {event: ApiEvent::McpReady {session_id, tool_count: 1, failed_servers}, ..}] if session_id == "original" && failed_servers == &["slow"])
    );
}
