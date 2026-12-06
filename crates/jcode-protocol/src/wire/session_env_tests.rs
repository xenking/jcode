use super::*;

#[test]
fn spawn_grant_edit_uses_its_own_wire_discriminator() {
    let json = serde_json::json!({
        "type": "set_spawn_grant", "id": 41, "target_session_id": "worker",
        "grant": {"rights": {"max_agents": 2, "depth": 1}, "tool_calls": 10}
    });
    let decoded: Request = serde_json::from_value(json.clone()).unwrap();
    assert!(matches!(&decoded, Request::SetSpawnGrant { id: 41, .. }));
    assert_eq!(serde_json::to_value(decoded).unwrap(), json);
}

#[test]
fn session_environment_roundtrips_without_debug_secrets() {
    let request = Request::SetSessionEnv {
        id: 42,
        env: [("TOKEN".into(), "private-secret".into())].into(),
    };
    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["type"], "set_session_env");
    assert_eq!(json["env"]["TOKEN"], "private-secret");
    let decoded: Request = serde_json::from_value(json).unwrap();
    assert_eq!(decoded.id(), 42);
    assert!(!format!("{decoded:?}").contains("private-secret"));
    assert!(!format!("{decoded:?}").contains("TOKEN"));
}
