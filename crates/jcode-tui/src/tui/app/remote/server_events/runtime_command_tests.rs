use super::*;
use crate::tui::app::tests::create_test_app;
use crate::tui::backend::RemoteConnection;

#[test]
fn local_tool_registration_error_is_visible_without_settling_active_turn() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let mut app = create_test_app();
    let mut remote = RemoteConnection::dummy();
    app.is_processing = true;
    app.current_message_id = Some(99);
    app.input = "unsent draft".into();
    remote.local_tools_request = Some((42, false));
    assert!(handle_server_event(
        &mut app,
        ServerEvent::Error {
            id: 42,
            message: "Session is busy".into(),
            retry_after_secs: None,
        },
        &mut remote,
    ));
    assert!(remote.local_tools_request.is_none());
    assert!(!remote.jarvis_tools_configured);
    assert!(app.is_processing);
    assert_eq!(app.current_message_id, Some(99));
    assert_eq!(app.input, "unsent draft");
    assert!(
        app.display_messages
            .last()
            .unwrap()
            .content
            .contains("registration failed")
    );
    remote.local_tools_request = Some((43, false));
    assert!(!handle_server_event(
        &mut app,
        ServerEvent::Ack { id: 43 },
        &mut remote
    ));
    assert!(remote.local_tools_request.is_none());
    assert!(app.is_processing);
}

#[test]
fn stale_terminals_cannot_settle_or_touch_newer_work() {
    let mut app = create_test_app();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let mut remote = RemoteConnection::dummy();
    app.is_processing = true;
    app.current_message_id = Some(99);
    app.status = ProcessingStatus::Sending;
    app.input = "unsent draft".into();
    app.replace_streaming_text("partial response".into());
    let activity = app.last_stream_activity;
    for event in [
        ServerEvent::Done { id: 98 },
        ServerEvent::Error {
            id: 98,
            message: "late failure".into(),
            retry_after_secs: None,
        },
        ServerEvent::Done { id: 100 },
    ] {
        assert!(!handle_server_event(&mut app, event, &mut remote));
        assert!(app.is_processing);
        assert_eq!(app.current_message_id, Some(99));
        assert!(matches!(app.status, ProcessingStatus::Sending));
        assert_eq!(app.input, "unsent draft");
        assert_eq!(app.streaming_text(), "partial response");
        assert_eq!(app.last_stream_activity, activity);
    }
    // Positive control: current terminal still settles the active turn.
    handle_server_event(&mut app, ServerEvent::Done { id: 99 }, &mut remote);
    assert!(!app.is_processing);
    assert_eq!(app.current_message_id, None);
}

#[test]
fn pending_decision_stays_answerable_until_its_ask_closes() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    for terminal in [
        ServerEvent::Done { id: 99 },
        ServerEvent::Error {
            id: 99,
            message: "provider error".into(),
            retry_after_secs: None,
        },
        ServerEvent::Interrupted,
    ] {
        let mut app = create_test_app();
        let mut remote = RemoteConnection::dummy();
        app.is_processing = true;
        app.current_message_id = Some(99);
        let request_id = "ask-budget-regression".to_owned();
        handle_server_event(
            &mut app,
            ServerEvent::AskUserRequest {
                request_id: request_id.clone(),
                tool_call_id: "budget-regression".into(),
                questions: vec![crate::protocol::AskQuestion {
                    question: "Extend the worker's budget?".into(),
                    header: Some("Budget".into()),
                    options: ["Grant", "Deny"]
                        .into_iter()
                        .map(|label| crate::protocol::AskOption {
                            label: label.into(),
                            description: None,
                        })
                        .collect(),
                    multi_select: false,
                    allow_other: false,
                    approval: None,
                }],
                requester_label: None,
                kind: crate::protocol::AskKind::Question,
                revision: None,
                body: None,
                opened_by: None,
            },
            &mut remote,
        );
        handle_server_event(&mut app, terminal, &mut remote);
        let picker = app
            .ask_picker
            .as_mut()
            .expect("decision remains answerable");
        let crate::tui::app::ask_picker::AskKeyOutcome::Done(response) =
            picker.handle_key(crossterm::event::KeyCode::Char('2'))
        else {
            panic!("Deny should submit the decision")
        };
        assert_eq!(response.answers.unwrap()[0].selected, ["Deny"]);
        handle_server_event(
            &mut app,
            ServerEvent::AskClosed {
                request_id,
                closure: crate::protocol::AskClosure::Withdrawn {
                    reason: "decided elsewhere".into(),
                },
            },
            &mut remote,
        );
        assert!(app.ask_picker.is_none());
    }
}

#[test]
fn hook_approval_leaves_sending_on_its_ack_or_connection_loss() {
    use crate::protocol::{AskKind, AskOption, AskQuestion};
    use crossterm::event::KeyCode;

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    for disconnect in [false, true] {
        let mut app = create_test_app();
        let mut remote = RemoteConnection::dummy();
        app.is_processing = true;
        app.current_message_id = Some(99);
        handle_server_event(
            &mut app,
            ServerEvent::TurnStarted {
                identity: crate::protocol::TurnIdentity {
                    runtime_generation: "hook-test".into(),
                    turn_id: 1,
                },
            },
            &mut remote,
        );
        let request = ServerEvent::AskUserRequest {
            request_id: "hook-approval-repro".into(),
            tool_call_id: "guarded-bash".into(),
            questions: vec![AskQuestion {
                question: "Allow this guarded Bash call?".into(),
                header: Some("Hook approval".into()),
                options: ["Deny", "Allow once"]
                    .into_iter()
                    .map(|label| AskOption {
                        label: label.into(),
                        description: None,
                    })
                    .collect(),
                multi_select: false,
                allow_other: false,
                approval: None,
            }],
            requester_label: None,
            kind: AskKind::HookApproval,
            revision: None,
            body: Some(Box::new(
                jcode_applet_types::compile_express(
                    r#"root = Form([{"type":"input","bind":"approval_note","multiline":true,"field":{"label":"Note to the agent (optional)","max_length":4096}}])"#,
                )
                .unwrap(),
            )),
            opened_by: None,
        };
        handle_server_event(&mut app, request.clone(), &mut remote);
        let (request_id, response) = app.handle_ask_picker_key(KeyCode::Char('2')).unwrap();
        assert_eq!(response.answers.unwrap()[0].selected, ["Allow once"]);
        app.sent_ask_answer(&request_id, 17);
        assert_eq!(
            app.ask_picker.as_ref().unwrap().view().status.as_deref(),
            Some("Sending…")
        );
        handle_server_event(&mut app, ServerEvent::Done { id: 18 }, &mut remote);
        assert!(
            app.ask_picker.is_some(),
            "unrelated ack cannot dismiss a card"
        );
        if disconnect {
            crate::tui::app::remote::handle_disconnect(&mut app, &mut Default::default(), None);
            assert!(app.ask_picker.is_none(), "the old ack cannot arrive");
            // A replayed request means the daemon still needs a decision.
            handle_server_event(&mut app, request, &mut remote);
            assert!(app.handle_ask_picker_key(KeyCode::Char('2')).is_some());
        } else {
            handle_server_event(&mut app, ServerEvent::Done { id: 17 }, &mut remote);
            assert!(app.ask_picker.is_none(), "matching ack must close the card");
            assert!(app.is_processing);
            assert_eq!(app.current_message_id, Some(99));
        }
    }
}

#[test]
fn runtime_command_error_preserves_active_turn_and_clears_request_ownership() {
    let mut app = create_test_app();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let mut remote = RemoteConnection::dummy();
        let id = remote
            .runtime_command("config", vec!["invalid".into()])
            .await
            .unwrap();
        app.is_processing = true;
        app.pending_turn = true;
        app.current_message_id = Some(99);
        app.status = ProcessingStatus::Sending;
        app.input = "unsent draft".into();
        app.replace_streaming_text("partial response".into());
        let activity = app.last_stream_activity;
        assert!(handle_server_event(
            &mut app,
            ServerEvent::Error {
                id,
                message: "Session is busy. Retry this command after the current turn.".into(),
                retry_after_secs: None,
            },
            &mut remote
        ));
        assert!(app.is_processing);
        assert!(app.pending_turn);
        assert_eq!(app.current_message_id, Some(99));
        assert!(matches!(app.status, ProcessingStatus::Sending));
        assert_eq!(app.input, "unsent draft");
        assert_eq!(app.streaming_text(), "partial response");
        assert_eq!(app.last_stream_activity, activity);
        assert_eq!(app.display_messages.last().unwrap().role, "error");
        assert!(!remote.finish_runtime_command(id));

        let id = remote
            .runtime_command("poke", vec!["status".into()])
            .await
            .unwrap();
        assert!(handle_server_event(
            &mut app,
            ServerEvent::RuntimeCommandResult {
                id,
                command: "poke".into(),
                data: serde_json::json!({}),
                message: "Stopped".into(),
            },
            &mut remote
        ));
        assert!(!remote.finish_runtime_command(id));
        assert!(app.is_processing);
    });
}

#[test]
fn remote_poke_response_synchronizes_toggle_without_disrupting_turn() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _runtime_guard = runtime.enter();
    let mut app = create_test_app();
    let mut remote = RemoteConnection::dummy();
    app.is_processing = true;
    app.current_message_id = Some(99);
    app.input = "unsent draft".into();
    for enabled in [false, true, false] {
        assert!(handle_server_event(
            &mut app,
            ServerEvent::RuntimeCommandResult {
                id: 42,
                command: "poke".into(),
                data: serde_json::json!({"poke_enabled": enabled, "server_owned": true}),
                message: "Remote poke updated".into(),
            },
            &mut remote,
        ));
        assert_eq!(app.auto_poke_incomplete_todos, enabled);
        assert_eq!(app.auto_poke_default_on, enabled);
        assert!(app.is_processing);
        assert_eq!(app.current_message_id, Some(99));
        assert_eq!(app.input, "unsent draft");
        assert!(app.queued_messages.is_empty());
    }
}

#[test]
fn runtime_command_result_renders_without_starting_or_disrupting_turn() {
    let runtime = tokio::runtime::Runtime::new().unwrap();

    for active in [false, true] {
        let mut app = create_test_app();
        let _runtime_guard = runtime.enter();
        let mut remote = RemoteConnection::dummy();
        app.input = "draft prompt".into();
        app.is_processing = active;
        app.status = if active {
            ProcessingStatus::Sending
        } else {
            ProcessingStatus::Idle
        };
        app.current_message_id = active.then_some(99);
        let activity = app.last_stream_activity;
        let count = app.display_messages.len();
        let event: ServerEvent = serde_json::from_value(serde_json::json!({
            "type": "runtime_command_result", "id": 42, "command": "agents",
            "data": {"enabled": true}, "message": "Agents enabled\nDaemon configuration updated."
        }))
        .unwrap();

        assert!(handle_server_event(&mut app, event, &mut remote));
        assert_eq!(app.display_messages.len(), count + 1);
        let notice = app.display_messages.last().unwrap();
        assert_eq!(notice.role, "system");
        assert_eq!(
            notice.content,
            "Agents enabled\nDaemon configuration updated."
        );
        assert_eq!(app.is_processing, active);
        assert_eq!(matches!(app.status, ProcessingStatus::Sending), active);
        assert_eq!(app.current_message_id, active.then_some(99));
        assert_eq!(app.last_stream_activity, activity);
        assert_eq!(app.input, "draft prompt");
    }
}

#[test]
fn pinned_mode_remote_acknowledgement_updates_session_without_a_turn() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _runtime_guard = runtime.enter();
    let mut app = create_test_app();
    let mut remote = RemoteConnection::dummy();
    for mode in [Some("server-only-skill"), None] {
        assert!(handle_server_event(
            &mut app,
            ServerEvent::RuntimeCommandResult {
                id: 42,
                command: "mode".into(),
                data: serde_json::json!({"pinned_skill": mode}),
                message: format!("Session mode: {}", mode.unwrap_or("off")),
            },
            &mut remote
        ));
        assert_eq!(app.active_skill.as_deref(), mode);
        assert_eq!(app.session.pinned_skill(), mode);
        assert!(!app.is_processing);
    }
}
