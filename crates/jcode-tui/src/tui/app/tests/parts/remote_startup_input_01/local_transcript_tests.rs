#[test]
fn test_new_for_remote_fresh_spawn_restores_local_transcript() {
    with_temp_jcode_home(|| {
        let session_id = "session_spawn_fresh_skip";
        let mut session = crate::session::Session::create_with_id(
            session_id.to_string(),
            None,
            Some("spawn fresh".to_string()),
        );
        session.apply_route(crate::session::Route {
            model: Some("gpt-5.4".to_string()),
            ..session.route()
        });
        session.append_stored_message(crate::session::StoredMessage {
            author: None,
            memory: None,
            codemode: None,
            ask: None,
            attachment_data: None,
            id: "msg_spawn_fresh_skip".to_string(),
            role: crate::message::Role::Assistant,
            content: vec![crate::message::ContentBlock::Text {
                text: "persisted transcript should be restored locally".to_string(),
                cache_control: None,
            }]
            .into(),
            display_role: None,
            timestamp: None,
            tool_started_at_ms: None,
            tool_duration_ms: None,
            attempts_without_usage: None,
            token_usage: None,
        });
        session.save().expect("save spawned child session");

        super::App::save_startup_message_for_session(
            session_id,
            super::commands::build_autojudge_startup_message("session_parent_123"),
        );

        let mut app = App::new_for_remote_with_options(Some(session_id.to_string()), true);

        assert_eq!(crate::tui::TuiState::provider_model(&app), "gpt-5.4");
        assert!(!app.pending_queued_dispatch);
        assert!(!app.is_processing());
        assert_eq!(app.hidden_queued_system_messages.len(), 1);
        assert_eq!(app.display_messages().len(), 2);
        assert!(
            app.display_messages().iter().any(|message| message
                .content
                .contains("persisted transcript should be restored locally")),
            "fresh-spawn resumes should render persisted parent transcript immediately"
        );
        let startup_banner = app.display_messages().last().expect("startup banner");
        assert_eq!(startup_banner.role, "system");
        assert_eq!(startup_banner.title.as_deref(), Some("Autojudge"));

        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let mut remote = crate::tui::backend::RemoteConnection::dummy();
        rt.block_on(super::remote::process_remote_followups(
            &mut app,
            &mut remote,
        ));
        assert_eq!(app.hidden_queued_system_messages.len(), 1);
        assert!(!app.is_processing());

        remote.mark_history_loaded();
        rt.block_on(super::remote::process_remote_followups(
            &mut app,
            &mut remote,
        ));
        assert!(app.hidden_queued_system_messages.is_empty());
        assert!(app.is_processing());
        assert!(app.current_message_id.is_some());
    });
}
