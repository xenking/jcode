use super::*;

fn agent_state() -> BridgeState {
    BridgeState {
        session_id: Some("s1".into()),
        agent_messages_supported: true,
        ..Default::default()
    }
}

fn reply_event(frames: &[ServerFrame], api_id: u64) -> serde_json::Value {
    let [frame] = frames else {
        panic!("expected one reply, got {frames:?}");
    };
    assert_eq!(frame.reply_to, Some(api_id));
    serde_json::to_value(frame).unwrap()
}

#[test]
fn an_agent_message_is_a_swarm_dm_from_the_attached_session() {
    let mut state = agent_state();
    let out = state.api_request_to_legacy(&json!({
        "id": 5, "req": "send_agent_message", "session_id": "s1",
        "to_session": "research-analyst@research", "message": "ping", "tldr": "p",
    }));
    let legacy = legacy_out(&out);
    assert_eq!(legacy["type"], "comm_message");
    assert_eq!(legacy["from_session"], "s1");
    assert_eq!(legacy["to_session"], "research-analyst@research");
    assert_eq!(legacy["message"], "ping");
    assert_eq!(legacy["tldr"], "p");
    assert_eq!(legacy["require_target"], true);
    let id = legacy["id"].as_u64().unwrap();
    let done = state.legacy_event_to_api(&json!({"type": "done", "id": id}));
    let event = reply_event(&done, 5);
    assert_eq!(event["ev"], "agent_message_sent");
    assert_eq!(event["queued"], false);
}

#[test]
fn recipient_swarm_dms_require_the_daemon_capability() {
    let mut state = agent_state();
    let request = json!({
        "id": 12, "req": "send_agent_message", "session_id": "s1",
        "to_session": "worker-id", "message": "reply", "recipient_swarm": true,
    });
    let refused = state.api_request_to_legacy(&request);
    assert!(matches!(&refused[..], [Outbound::Reply(_)]), "{refused:?}");

    state.agent_messages_recipient_swarm_supported = true;
    let out = state.api_request_to_legacy(&request);
    let legacy = legacy_out(&out);
    assert_eq!(legacy["type"], "comm_message");
    assert_eq!(legacy["from_session"], "s1");
    assert_eq!(legacy["to_session"], "worker-id");
    assert_eq!(legacy["recipient_swarm"], true);
    assert_eq!(legacy["require_target"], true);
}

#[test]
fn an_agent_message_is_answered_while_the_sender_runs_a_turn() {
    // A seat's agent runs `rig send` from its own turn, so its DM's terminal
    // arrives while that turn is scoped. Dropping it hangs the caller.
    let mut state = agent_state();
    state.legacy_event_to_api(&json!({
        "type":"turn_state", "session_id":state.session_id,
        "runtime_generation":"runtime", "latest_turn_id":0,
    }));
    assert!(state.turn_fence.scoped());
    let out = state.api_request_to_legacy(&json!({
        "id": 11, "req": "send_agent_message", "session_id": "s1",
        "to_session": "b", "message": "ping",
    }));
    let id = legacy_out(&out)["id"].as_u64().unwrap();
    state.legacy_event_to_api(&json!({
        "type": "runtime_command_result", "id": id, "command": "swarm_message",
        "data": {"status": "sent", "external_target": "b"}, "message": "",
    }));
    let event = reply_event(
        &state.legacy_event_to_api(&json!({"type": "done", "id": id})),
        11,
    );
    assert_eq!(event["ev"], "agent_message_sent");
}

#[test]
fn a_cold_queued_agent_message_says_it_was_not_delivered_now() {
    let mut state = agent_state();
    let out = state.api_request_to_legacy(&json!({
        "id": 6, "req": "send_agent_message", "session_id": "s1",
        "to_session": "b", "message": "ping",
    }));
    let id = legacy_out(&out)["id"].as_u64().unwrap();
    let receipt = state.legacy_event_to_api(&json!({
        "type": "runtime_command_result", "id": id, "command": "swarm_message",
        "data": {"status": "queued_cold", "recipients": ["b"]}, "message": "",
    }));
    assert!(receipt.is_empty());
    let event = reply_event(
        &state.legacy_event_to_api(&json!({"type": "done", "id": id})),
        6,
    );
    assert_eq!(event["queued"], true);
}

#[test]
fn a_refused_agent_message_is_an_error_reply() {
    let mut state = agent_state();
    let out = state.api_request_to_legacy(&json!({
        "id": 7, "req": "send_agent_message", "session_id": "s1",
        "to_session": "nobody", "message": "ping",
    }));
    let id = legacy_out(&out)["id"].as_u64().unwrap();
    let frames = state.legacy_event_to_api(&json!({
        "type": "error", "id": id, "message": "Unknown session 'nobody'",
    }));
    let event = reply_event(&frames, 7);
    assert_eq!(event["ev"], "error");
    assert_eq!(event["message"], "Unknown session 'nobody'");
}

#[test]
fn agent_names_map_to_the_daemon_and_need_the_capability() {
    let mut state = agent_state();
    let out = state.api_request_to_legacy(&json!({
        "id": 8, "req": "set_agent_name", "session_id": "s1", "name": "dev-qa@workshop",
    }));
    let legacy = legacy_out(&out);
    assert_eq!(legacy["type"], "set_session_name");
    assert_eq!(legacy["name"], "dev-qa@workshop");

    let mut old = state_with_session();
    let refused = old.api_request_to_legacy(&json!({
        "id": 9, "req": "send_agent_message", "session_id": "s1", "to_session": "b", "message": "x",
    }));
    assert!(matches!(&refused[..], [Outbound::Reply(_)]), "{refused:?}");
}

#[test]
fn an_agent_message_names_only_the_attached_sender() {
    let out = agent_state().api_request_to_legacy(&json!({
        "id": 10, "req": "send_agent_message", "session_id": "other",
        "to_session": "b", "message": "x",
    }));
    assert!(matches!(&out[..], [Outbound::Reply(_)]), "{out:?}");
}
