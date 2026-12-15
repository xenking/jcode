use super::*;

#[test]
fn peer_message_is_scoped_to_its_session() {
    let event = ApiEvent::PeerUserMessage {
        session_id: "session-a".into(),
        content: "hello".into(),
    };
    assert_eq!(event_session(&event), Some("session-a"));
}

#[test]
fn persistent_fallback_is_scoped_to_its_session() {
    let event = ApiEvent::PersistentTurn {
        session_id: "session-b".into(),
        state: jcode_harness_api::PersistentTurnState::FellBackToMax,
    };
    assert_eq!(event_session(&event), Some("session-b"));
}

#[test]
fn request_usage_is_scoped_to_its_session() {
    let event = ApiEvent::RequestUsage {
        session_id: "session-b".into(),
        request_id: "request-1".into(),
        provider: "anthropic".into(),
        model: "model".into(),
        input: Some(1),
        output: Some(2),
        cache_read_input: Some(0),
        cache_creation_input: None,
    };
    assert_eq!(event_session(&event), Some("session-b"));
}
