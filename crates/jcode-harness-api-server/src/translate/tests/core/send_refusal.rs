use super::*;

#[test]
fn a_send_refused_mid_turn_answers_that_send_and_leaves_the_turn_running() {
    let mut state = state_with_session();
    let first = state.api_request_to_legacy(
        &json!({"id": 1, "req": "send_message", "session_id": "s1", "content": "one"}),
    );
    let first_id = legacy_out(&first)["id"].as_u64().unwrap();
    state.legacy_event_to_api(&json!({"type": "ack", "id": first_id}));
    let second = state.api_request_to_legacy(
        &json!({"id": 2, "req": "send_message", "session_id": "s1", "content": "two"}),
    );
    let second_id = legacy_out(&second)["id"].as_u64().unwrap();
    state.legacy_event_to_api(&json!({"type": "ack", "id": second_id}));
    let refused = state.legacy_event_to_api(&json!({
        "type": "error", "id": second_id, "message": "Already processing a message",
    }));
    let [frame] = refused.as_slice() else {
        panic!("expected one reply, got {refused:?}");
    };
    assert_eq!(frame.reply_to, Some(2));
    let value = serde_json::to_value(frame).unwrap();
    assert_eq!(value["ev"], "error");
    assert_eq!(value["code"], "invalid_request");
    // The first message's turn still ends as its own.
    let done = state.legacy_event_to_api(&json!({"type": "done", "id": first_id}));
    assert!(
        done.iter()
            .any(|frame| matches!(frame.event, ApiEvent::TurnDone { .. })),
        "{done:?}"
    );
}
