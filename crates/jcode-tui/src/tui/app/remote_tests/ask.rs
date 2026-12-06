use super::*;

#[test]
fn approval_snapshots_queue_and_peer_close_removes_only_the_matching_request() {
    use crossterm::event::KeyCode;

    let mut app = create_test_app();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let mut remote = crate::tui::backend::RemoteConnection::dummy();
    for id in ["approval-a", "approval-b", "approval-c"] {
        let event = ServerEvent::AskUserRequest {
            request_id: id.into(), tool_call_id: id.into(),
            questions: serde_json::from_value(serde_json::json!([{"question":"Allow?", "options":[{"label":"Deny"},{"label":"Allow once"}]}])).unwrap(),
            kind: crate::protocol::AskKind::McpApproval, revision: Some(0), body: None, requester_label: None, opened_by: None,
        };
        handle_server_event(&mut app, event, &mut remote);
    }
    handle_server_event(
        &mut app,
        ServerEvent::AskClosed {
            request_id: "approval-b".into(),
            closure: crate::protocol::AskClosure::Answered {
                by: "Desktop".into(),
            },
        },
        &mut remote,
    );
    for id in ["approval-a", "approval-c"] {
        let (request_id, answer) = app.handle_ask_picker_key(KeyCode::Char('2')).unwrap();
        assert_eq!(request_id, id);
        assert_eq!(answer.revision, Some(0));
        assert_eq!(answer.answers.unwrap()[0].selected, ["Allow once"]);
    }
    assert!(app.ask_picker.is_none());
}

#[test]
fn live_ask_result_preserves_questions_without_tool_input_event() {
    let mut app = create_test_app();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let mut remote = crate::tui::backend::RemoteConnection::dummy();
    let questions = serde_json::from_value(serde_json::json!([
        {"question":"Which?", "options":[{"label":"A"},{"label":"B"}]}
    ]))
    .unwrap();
    handle_server_event(
        &mut app,
        ServerEvent::AskUserRequest {
            request_id: "request-not-derived-from-tool".into(),
            tool_call_id: "call-1".into(),
            questions,
            kind: Default::default(),
            revision: None,
            body: None,
            requester_label: None,
            opened_by: None,
        },
        &mut remote,
    );
    handle_server_event(
        &mut app,
        ServerEvent::ToolDone {
            memory: None,
            codemode: None,
            ask: None,
            id: "call-1".into(),
            name: "ask".into(),
            output: "User answers:\n1. Which? -> B\n".into(),
            error: None,
        },
        &mut remote,
    );
    assert!(
        app.ask_picker.is_none(),
        "peer answer must close the picker"
    );
    let result = app
        .display_messages()
        .iter()
        .find(|message| message.is_ask_decision())
        .unwrap();
    assert_eq!(
        result.tool_data.as_ref().unwrap().input["questions"][0]["question"],
        "Which?"
    );
    assert!(result.is_answered_ask());
}
