use super::*;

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
