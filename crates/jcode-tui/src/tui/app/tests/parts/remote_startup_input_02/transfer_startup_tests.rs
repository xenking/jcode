#[test]
fn test_create_transfer_session_from_parent_copies_todos_and_uses_compacted_context_only() {
    with_temp_jcode_home(|| {
        let mut app = create_test_app();
        app.session.apply_workspace(crate::session::Workspace {
            working_dir: Some("/tmp".to_string()),
            ..app.session.workspace()
        });
        app.session.apply_route(crate::session::Route {
            model: Some("test-model".to_string()),
            ..app.session.route()
        });
        app.session.apply_route(crate::session::Route {
            provider_key: Some("test-provider".to_string()),
            ..app.session.route()
        });
        app.session
            .set_system_prompt(Some("custom transfer prompt".to_string()));
        app.session
            .messages_mut_for_tests()
            .push(crate::session::StoredMessage {
                author: None,
                memory: None,
                codemode: None,
                ask: None,
                attachment_data: None,
                id: "msg-1".to_string(),
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "full transcript should not be copied".to_string(),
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
        let transfer_compaction = crate::session::StoredCompactionState {
            summary_text: "Compacted handoff summary".to_string(),
            plan_context: None,
            openai_encrypted_content: None,
            snapcompact: None,
            covers_up_to_turn: 1,
            original_turn_count: 1,
            compacted_count: 0,
        };
        crate::todo::save_todos(
            app.session.id(),
            &[crate::todo::TodoItem {
                lane_speed: None,
                lane_profile: None,
                lane_after: None,
                lane_owner: None,
                stage: None,
                details: None,
                group: None,
                id: "todo-1".to_string(),
                content: "Carry this forward".to_string(),
                status: "pending".to_string(),
                priority: "high".to_string(),
                blocked_by: Vec::new(),
                assigned_to: None,
                confidence: None,
                completion_confidence: None,
                confidence_history: Vec::new(),
                waiting_reason: None,
                requires_user_auth: None,
                waiting_on: vec!["parent-build-task".to_string()],
            }],
        )
        .expect("save todos");

        let (child_id, _) = super::commands::create_transfer_session_from_parent(
            app.session.id(),
            &app.session,
            Some(transfer_compaction.clone()),
        )
        .expect("create transfer session");
        let child = crate::session::Session::load(&child_id).expect("load child session");
        let child_todos = crate::todo::load_todos(&child_id).expect("load child todos");

        assert_eq!(child.parent_id(), Some(app.session.id()));
        assert!(child.has_no_messages());
        assert_eq!(child.compaction().as_deref(), Some(&transfer_compaction));
        assert_eq!(child.model(), Some("test-model"));
        assert_eq!(child.provider_key(), Some("test-provider"));
        assert_eq!(child.system_prompt(), app.session.system_prompt());
        assert_eq!(child.working_dir(), Some("/tmp"));
        assert_eq!(child_todos.len(), 1);
        assert_eq!(child_todos[0].content, "Carry this forward");
        assert!(child_todos[0].waiting_on.is_empty());
        assert_eq!(
            crate::todo::load_todos(app.session.id()).unwrap()[0].waiting_on,
            ["parent-build-task"]
        );
        for prompt in [None, Some("")] {
            app.session.set_system_prompt(prompt.map(str::to_string));
            let (child_id, _) = super::commands::create_transfer_session_from_parent(
                app.session.id(),
                &app.session,
                None,
            )
            .expect("create transfer session with optional prompt");
            let child = crate::session::Session::load(&child_id).expect("load child session");
            assert_eq!(child.system_prompt(), app.session.system_prompt());
        }
    });
}
