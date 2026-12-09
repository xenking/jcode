use super::*;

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
