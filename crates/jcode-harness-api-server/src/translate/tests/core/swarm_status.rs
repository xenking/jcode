use super::*;

#[test]
fn worker_budget_only_forwards_for_the_confirmed_attachment() {
    let mut state = state_with_session();
    state.runtime_commands_supported = true;
    let request = |target: &str| {
        json!({
            "id": 20, "req": "runtime_command", "session_id": target,
            "command": "worker_budget", "args": ["extend", "tool_calls=2"]
        })
    };
    let output = state.api_request_to_legacy(&request("s1"));
    assert_eq!(legacy_out(&output)["command"], "worker_budget");
    assert_eq!(legacy_out(&output)["args"], request("s1")["args"]);

    let rejected = |state: &mut BridgeState, target| {
        assert!(matches!(
            only_reply_event(state.api_request_to_legacy(&request(target))),
            ApiEvent::Error {
                code: ErrorCode::UnknownSession,
                ..
            }
        ));
    };
    rejected(&mut state, "another-worker");
    state.pending_attach_id = Some((21, 22, Some("another-worker".into())));
    rejected(&mut state, "s1");
    state.session_id = None;
    rejected(&mut state, "another-worker");
    state.pending_attach_id = None;
    rejected(&mut state, "s1");
}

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
