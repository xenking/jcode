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

#[test]
fn codemode_bridge_keeps_ordered_receipts_separate_from_the_wrapper_result() {
    let mut state = state_with_session();
    let calls = json!([
        { "tool": "swarm", "action": "message", "actor": "fox", "target": "fish", "direction": "outbound", "status": "success", "duration_ms": 20, "preview": "Check" },
        { "tool": "lookup", "status": "error", "duration_ms": 3, "diagnostic": "Resource not found" }
    ]);
    let body = "Note 🧪\n\ncalls:\ninside the body\n";
    let wrapper = format!("{body}\ncalls:\n  #1 swarm ok\n");
    let frames = state.legacy_event_to_api(&json!({
        "type":"tool_done", "id":"wrapper", "name":"codemode", "output":wrapper,
        "codemode_status":"error", "codemode_calls": calls, "report_body_bytes": body.len()
    }));
    let value = serde_json::to_value(&frames[0].event).unwrap();
    assert_eq!(value["call_id"], "wrapper");
    assert_eq!(value["output"], wrapper);
    assert_eq!(value["codemode_calls"], calls);
    assert_eq!(value["report_body_bytes"], body.len());
    assert_eq!(value["codemode_status"], "error");
    assert!(value.get("error").is_none());

    let row = json!({"role":"tool", "tool_data":{"id":"wrapper", "name":"codemode"},
        "codemode_status":"error", "codemode_calls": calls, "report_body_bytes": body.len()});
    let history_tool = BridgeState::history_tool(&row).unwrap();
    let history = serde_json::to_value(history_tool).unwrap();
    assert_eq!(history["codemode_calls"], calls);
    assert_eq!(history["report_body_bytes"], body.len());
}

#[test]
fn running_codemode_receipts_reach_the_client_with_their_parent_call() {
    let mut state = state_with_session();
    let calls = json!([
        { "tool": "bash", "status": "success", "duration_ms": 20, "intent": "Fast step",
          "subject": {"key": "command", "value": "echo fast"}, "started_at_ms": 1_796_490_000_000_i64 },
        { "tool": "bash", "status": "running", "duration_ms": 3, "intent": "Slow step" }
    ]);
    let frames = state.legacy_event_to_api(&json!({
        "type":"tool_receipts", "id":"wrapper", "codemode_status":"success", "codemode_calls": calls
    }));
    let value = serde_json::to_value(&frames[0].event).unwrap();
    assert_eq!(value["ev"], "tool_receipts");
    assert_eq!(value["call_id"], "wrapper");
    assert_eq!(value["codemode_calls"], calls);
    let ApiEvent::ToolReceipts { codemode, .. } = &frames[0].event else {
        panic!("expected receipts")
    };
    assert_eq!(
        codemode.calls[1].status,
        jcode_session_types::CodemodeCallStatus::Running
    );
}

#[test]
fn memory_entries_reach_the_client_with_tool_results_and_injections() {
    let mut state = state_with_session();
    let memory = json!({"action": "recalled", "query": "deploy", "items": [
        {"id": "mem_1", "category": "fact", "content": "Deploy order:\n1. build\n2. test"}
    ]});
    let frames = state.legacy_event_to_api(&json!({
        "type": "tool_done", "id": "recall", "name": "memory",
        "output": "Recent memories:\n## Facts\n1. Deploy order:\n1. build\n2. test",
        "memory": memory
    }));
    let ApiEvent::ToolDone {
        memory: Some(live), ..
    } = &frames[0].event
    else {
        panic!("expected memory entries: {frames:?}")
    };
    assert_eq!(live.items.len(), 1);
    assert_eq!(serde_json::to_value(live).unwrap(), memory);

    let injected = json!({"action": "auto_recalled", "items": [
        {"id": "mem_2", "category": "preference", "content": "Terse"}
    ]});
    let frames = state.legacy_event_to_api(&json!({
        "type": "memory_injected", "count": 1, "prompt": "## Preferences\n1. Terse",
        "display_prompt": "## Preferences\n1. Terse", "memory": injected
    }));
    let ApiEvent::MemoryInjected {
        memory: Some(live), ..
    } = &frames[0].event
    else {
        panic!("expected injected entries: {frames:?}")
    };
    assert_eq!(serde_json::to_value(live).unwrap(), injected);
}

#[test]
fn replayed_queue_receipt_does_not_start_a_turn_or_echo_the_retry_payload() {
    let mut state = ids_state();
    let version = state.activity_version;
    let frames = state.legacy_event_to_api(&json!({
        "type": "soft_interrupt_injected", "point": "already_delivered",
        "content": "stale retry", "client_ids": ["req1"]
    }));
    assert!(!state.observed_turn_active);
    assert_eq!(state.activity_version, version);
    assert!(matches!(&frames[..], [frame] if matches!(&frame.event,
        ApiEvent::SoftInterruptInjected { content: None, client_ids, session_id, point, .. }
        if client_ids == &["req1"] && session_id == "s1" && point == "already_delivered")));
}

#[test]
fn stale_batch_receipt_does_not_finish_a_newer_response() {
    let mut state = ids_state();
    state.legacy_event_to_api(&json!({"type":"text_delta","text":"still typing"}));
    let version = state.activity_version;
    let frames = state.legacy_event_to_api(&json!({
        "type": "soft_interrupt_injected", "point": "already_delivered",
        "content": "", "client_ids": ["a", "b"]
    }));
    assert_eq!(frames.len(), 1);
    assert_eq!(state.activity_version, version);
    assert!(state.observed_turn_active);
    assert!(matches!(&frames[0].event, ApiEvent::SoftInterruptInjected {
        content: None, client_ids, .. } if client_ids == &["a", "b"]));
    assert!(
        matches!(&state.finish_text()[..], [frame] if matches!(&frame.event, ApiEvent::TextDone{ .. }))
    );
}
