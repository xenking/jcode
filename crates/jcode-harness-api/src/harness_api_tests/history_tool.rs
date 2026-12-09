//! Wire shape of the tool identity a stored history row carries.

use crate::*;

#[test]
fn codemode_live_and_history_metadata_round_trip_without_touching_output() {
    let legacy = serde_json::json!({
        "ev": "tool_done", "session_id": "s", "call_id": "parent", "name": "codemode",
        "output": "wrapper result"
    });
    let event: ApiEvent = serde_json::from_value(legacy.clone()).unwrap();
    assert!(matches!(event, ApiEvent::ToolDone { codemode: None, .. }));
    assert_eq!(serde_json::to_value(&event).unwrap(), legacy);

    let mut live = legacy;
    let report_body = "Hello 🧪\n\ncalls:\nuser text\n";
    live["output"] = serde_json::json!(format!("{report_body}\ncalls:\n  #1 swarm ok\n"));
    live["report_body_bytes"] = serde_json::json!(report_body.len());
    live["codemode_status"] = serde_json::json!("error");
    live["codemode_calls_omitted"] = serde_json::json!(2);
    live["codemode_calls"] = serde_json::json!([
        {"tool":"swarm", "action":"message", "actor":"fox", "target":"fish", "direction":"outbound", "status":"success", "duration_ms":4, "preview":"Hello"},
        {"tool":"read", "status":"error", "duration_ms":7, "diagnostic":"Resource not found"},
        {"tool":"grep", "status":"interrupted", "duration_ms":8}
    ]);
    let event: ApiEvent = serde_json::from_value(live.clone()).unwrap();
    assert_eq!(serde_json::to_value(&event).unwrap(), live);
    let ApiEvent::ToolDone {
        codemode: Some(codemode),
        ..
    } = event
    else {
        panic!("missing ledger")
    };
    let history_tool = HistoryTool {
        id: "parent".into(),
        name: "codemode".into(),
        input: serde_json::Value::Null,
        duration_ms: None,
        is_error: false,
        codemode: Some(codemode),
        ask: None,
        ask_receipt: false,
    };
    let history = serde_json::to_value(&history_tool).unwrap();
    assert_eq!(history["codemode_calls"], live["codemode_calls"]);
    assert_eq!(history["report_body_bytes"], report_body.len());
    let legacy_tool: HistoryTool = serde_json::from_value(serde_json::json!({
        "id": "parent", "name": "codemode", "codemode_status": "success",
        "codemode_calls": [{"tool": "read", "status": "success", "duration_ms": 4}]
    }))
    .unwrap();
    let legacy_summary = legacy_tool.codemode.unwrap();
    assert!(legacy_summary.report_body_bytes.is_none());
    assert!(legacy_summary.calls[0].preview.is_none());
    assert!(legacy_summary.calls[0].diagnostic.is_none());
    assert_eq!(
        serde_json::from_value::<HistoryTool>(history).unwrap(),
        history_tool
    );
}

#[test]
fn a_failed_history_tool_says_so_and_older_rows_read_as_succeeded() {
    let failed: HistoryTool = serde_json::from_value(serde_json::json!({
        "id": "call", "name": "memory", "is_error": true
    }))
    .unwrap();
    assert!(failed.is_error);
    assert_eq!(serde_json::to_value(&failed).unwrap()["is_error"], true);
    let older: HistoryTool =
        serde_json::from_value(serde_json::json!({"id": "call", "name": "memory"})).unwrap();
    assert!(!older.is_error);
    assert!(
        serde_json::to_value(&older)
            .unwrap()
            .get("is_error")
            .is_none()
    );
}
