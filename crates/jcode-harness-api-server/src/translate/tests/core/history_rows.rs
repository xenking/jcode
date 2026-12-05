use super::*;

#[test]
fn history_tool_reports_a_failed_result() {
    let row = |failed: bool| {
        let row = json!({"role":"tool", "is_error": failed,
            "tool_data":{"id":"call", "name":"memory", "input":{}}});
        serde_json::to_value(BridgeState::history_tool(&row).unwrap()).unwrap()
    };
    assert_eq!(row(true)["is_error"], true);
    assert!(row(false).get("is_error").is_none());
}
