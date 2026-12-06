use super::*;

#[test]
fn owner_spawn_grant_edit_requires_attachment_and_targets_worker() {
    let request = json!({
        "id": 7, "req": "set_spawn_grant", "target_session_id": "worker",
        "grant": {"rights": {"depth": 1, "max_agents": 2}, "tool_calls": 40}
    });
    let output = state_with_session().api_request_to_legacy(&request);
    let [Outbound::Legacy(legacy)] = &output[..] else {
        panic!("expected attached grant editor request, got {output:?}");
    };
    assert_eq!(legacy["type"], "set_spawn_grant");
    assert_eq!(legacy["target_session_id"], "worker");
    assert_eq!(legacy["grant"], request["grant"]);
    let detached = BridgeState::default().api_request_to_legacy(&request);
    assert!(
        detached
            .iter()
            .all(|item| !matches!(item, Outbound::Legacy(_)))
    );
}

#[test]
fn swarm_status_preserves_isolation_and_directory_without_guessing_legacy_mode() {
    let mut state = state_with_session();
    let members = [
        (json!("shared"), json!("/project")),
        (json!("worktree"), json!("/worktrees/api")),
        (json!("read-only"), json!("/project")),
        (Value::Null, Value::Null),
    ];
    for (isolation, working_dir) in members {
        let runtime = if isolation.is_null() {
            json!({})
        } else {
            json!({ "isolation": isolation, "working_dir": working_dir })
        };
        let frames = state.legacy_event_to_api(&json!({
            "type": "swarm_status",
            "members": [{ "session_id": "worker", "status": "running", "runtime": runtime }]
        }));
        let event = serde_json::to_value(&frames[0].event).unwrap();
        let worker = &event["members"][0];
        assert_eq!(worker["isolation"], isolation);
        assert_eq!(worker["working_dir"], working_dir);
        if isolation.is_null() {
            assert!(worker.get("isolation").is_none());
            assert!(worker.get("working_dir").is_none());
        }
    }
}
