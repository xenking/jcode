use super::*;

#[test]
fn mobile_close_requires_an_idle_current_attachment_and_short_deadline() {
    let expires_at_ms = BridgeState::now_ms() + 5_000;
    let close = json!({"type":"mobile_session_close_requested", "session_id":"s1", "expires_at_ms":expires_at_ms});
    assert!(
        BridgeState::default()
            .legacy_event_to_api(&close)
            .is_empty()
    );
    let mut state = state_with_session();
    assert!(state.legacy_event_to_api(&close).is_empty());
    let client = "jcode-desktop-panel/test/mobile_session_close_v1";
    state.client_name = Some(format!("{client}/global-events"));
    assert!(state.legacy_event_to_api(&close).is_empty());
    let attached = || BridgeState {
        client_name: Some(client.into()),
        ..state_with_session()
    };
    let mut state = attached();
    assert_eq!(
        state.legacy_event_to_api(&close),
        [ServerFrame::event(ApiEvent::MobileSessionCloseRequested {
            session_id: "s1".into(),
            expires_at_ms,
        })]
    );
    assert!(!state.observed_turn_active);
    for (field, value) in [
        ("session_id", json!("s2")),
        ("session_id", Value::Null),
        ("expires_at_ms", json!(1)),
        ("expires_at_ms", json!(u64::MAX)),
        ("expires_at_ms", Value::Null),
    ] {
        let mut invalid = close.clone();
        invalid[field] = value;
        assert!(state.legacy_event_to_api(&invalid).is_empty());
    }
    state.api_request_to_legacy(&json!({"req":"attach_session", "session_id":"s2", "id":3}));
    assert!(state.legacy_event_to_api(&close).is_empty());
    let mut state = attached();
    state.api_request_to_legacy(
        &json!({"req":"send_message", "session_id":"s1", "id":4, "content":"hi"}),
    );
    assert!(state.legacy_event_to_api(&close).is_empty());
    let mut state = attached();
    state.legacy_event_to_api(&json!({"type":"peer_user_message", "content":"hi"}));
    assert!(state.legacy_event_to_api(&close).is_empty());

    let mut state = attached();
    state.owns_attachment = true;
    assert_eq!(state.legacy_event_to_api(&close).len(), 1);
    state.api_request_to_legacy(&json!({"req":"detach_session", "session_id":"s1", "id":5}));
    assert!(state.legacy_event_to_api(&close).is_empty());
    assert!(
        state.eof_cleanup().is_none(),
        "detach must not archive or cancel"
    );
}
