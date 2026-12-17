use super::*;

#[test]
fn test_persisted_state_round_trip_preserves_compacted_view() {
    let mut manager = CompactionManager::new().with_budget(500);
    let mut messages = Vec::new();
    for i in 0..20 {
        messages.push(make_text_message(
            Role::User,
            &format!("turn {} {}", i, "x".repeat(40)),
        ));
        manager.notify_message_added();
    }
    manager.update_observed_input_tokens(490);
    manager
        .hard_compact_with(&messages)
        .expect("should compact before persisting");

    let persisted = manager
        .persisted_state()
        .expect("compaction state should be exportable");
    let expected = manager.messages_for_api_with(&messages);

    let mut restored = CompactionManager::new().with_budget(500);
    restored.restore_persisted_state(&persisted, messages.len());
    let restored_msgs = restored.messages_for_api_with(&messages);

    assert_eq!(restored.compacted_count, persisted.compacted_count);
    assert_eq!(restored_msgs.len(), expected.len());
    match &restored_msgs[0].content[0] {
        ContentBlock::Text { text, .. } => {
            assert!(text.contains("Previous Conversation Summary"));
            assert!(text.contains("Emergency compaction"));
        }
        _ => panic!("expected restored summary block"),
    }
}

#[test]
fn compacted_replay_preserves_and_refreshes_phased_todo_plan() {
    fn text(message: &Message) -> &str {
        match message.content.first() {
            Some(ContentBlock::Text { text, .. }) => text,
            _ => "",
        }
    }
    let _guard = crate::storage::lock_test_env();
    let mut session = crate::session::Session::create(None, None);
    let session_id = session.id().to_owned();
    let mut manager = CompactionManager::new();
    manager.restore_persisted_state(
        &crate::session::StoredCompactionState {
            summary_text: "Previously compacted".into(),
            plan_context: None,
            openai_encrypted_content: Some("opaque".into()),
            snapcompact: None,
            covers_up_to_turn: 0,
            original_turn_count: 0,
            compacted_count: 0,
        },
        0,
    );
    let mut todo = crate::todo::TodoItem {
        id: "step".into(),
        content: "Check receipt against ledger".into(),
        status: "pending".into(),
        group: Some("acceptance".into()),
        stage: Some(2),
        ..Default::default()
    };
    crate::todo::save_todos(&session_id, std::slice::from_ref(&todo)).unwrap();
    crate::todo::save_plan(
        &session_id,
        &crate::todo::TodoPlan {
            user_intention: Some("Reconcile the invoice".into()),
            ..Default::default()
        },
    )
    .unwrap();
    crate::todo::save_goals(
        &session_id,
        &[crate::todo::TodoGoal {
            group: Some("acceptance".into()),
            feedback_loop: Some("Verify the exported report".into()),
            ..Default::default()
        }],
    )
    .unwrap();
    let initial = manager
        .messages_for_api_session(&mut session, false, CompactionReplayFormat::PlainText)
        .messages;
    let snapshot = text(&initial[1]);
    for expected in [
        "Phase 2",
        "acceptance",
        "Reconcile the invoice",
        "Verify the exported report",
        "[ ]",
    ] {
        assert!(
            snapshot.contains(expected),
            "missing {expected}: {snapshot}"
        );
    }
    todo.status = "completed".into();
    crate::todo::save_todos(&session_id, std::slice::from_ref(&todo)).unwrap();
    let refreshed = manager
        .messages_for_api_session(&mut session, false, CompactionReplayFormat::PlainText)
        .messages;
    assert!(!refreshed.iter().any(|message| text(message) == snapshot));
    assert!(text(refreshed.last().unwrap()).contains("1 completed (not listed)"));
    assert!(!text(refreshed.last().unwrap()).contains("Check receipt against ledger"));

    todo.status = "in_progress".into();
    crate::todo::save_todos(&session_id, &[todo]).unwrap();
    let native = manager
        .messages_for_api_session(&mut session, false, CompactionReplayFormat::OpenAiResponses)
        .messages;
    assert!(matches!(
        &native[0].content[..],
        [ContentBlock::OpenAICompaction { .. }]
    ));
    assert!(text(native.last().unwrap()).contains("[>]"));
    assert!(!native.iter().any(|message| text(message).contains("[x]")));

    crate::todo::save_todos(&session_id, &[]).unwrap();
    let cleared = manager
        .messages_for_api_session(&mut session, false, CompactionReplayFormat::PlainText)
        .messages;
    assert!(text(cleared.last().unwrap()).contains("The todo plan is now empty"));
}

#[test]
fn compacted_todo_updates_extend_the_full_responses_prefix() {
    let _guard = crate::storage::lock_test_env();
    let mut session = crate::session::Session::create(None, None);
    let mut manager = CompactionManager::new();
    let checkpoint = crate::session::StoredCompactionState {
        summary_text: "Previous history".into(),
        plan_context: Some(String::new()),
        openai_encrypted_content: None,
        snapcompact: None,
        covers_up_to_turn: 0,
        original_turn_count: 0,
        compacted_count: 0,
    };
    session.adopt_compaction(Some(checkpoint.clone()));
    manager.restore_persisted_state(&checkpoint, 0);
    let mut todo = crate::todo::TodoItem {
        id: "audit".into(),
        status: "in_progress".into(),
        content: "Audit the ledger".into(),
        ..Default::default()
    };
    crate::todo::save_todos(session.id(), std::slice::from_ref(&todo)).unwrap();
    let request = |manager: &mut CompactionManager,
                   session: &mut crate::session::Session,
                   nudge: bool| {
        let mut messages = manager
            .messages_for_api_session(session, false, CompactionReplayFormat::OpenAiResponses)
            .messages;
        assert!(messages.iter().all(|message| !message.is_request_only()));
        if nudge {
            messages.push(Message::user("Request-only test nudge").into_request_only());
        }
        jcode_provider_openai::request::build_responses_input(&Message::with_timestamps(&messages))
    };
    let first = request(&mut manager, &mut session, false);
    assert!(
        first.last().unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Audit the ledger")
    );

    session.add_message(
        Role::Assistant,
        vec![
            ContentBlock::OpenAIReasoning {
                id: "rs_audit".into(),
                summary: vec![],
                encrypted_content: Some("opaque-reasoning".into()),
                status: None,
            },
            ContentBlock::ToolUse {
                id: "call_audit".into(),
                name: "lookup".into(),
                input: serde_json::json!({}),
                thought_signature: None,
            },
        ],
    );
    session.add_message(
        Role::User,
        vec![ContentBlock::ToolResult {
            tool_use_id: "call_audit".into(),
            content: "Ledger entry found".into(),
            is_error: None,
        }],
    );
    let second = request(&mut manager, &mut session, false);
    assert!(second.starts_with(&first), "previous wire input changed");
    assert_eq!(
        second[first.len()..]
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["reasoning", "function_call", "function_call_output"],
    );

    session.save().unwrap();
    let mut session = crate::session::Session::load(session.id()).unwrap();
    let mut manager = CompactionManager::new();
    manager.restore_persisted_state(
        session.compaction().as_deref().unwrap(),
        session.message_count(),
    );
    let with_nudge = request(&mut manager, &mut session, true);
    assert_eq!(&with_nudge[..second.len()], second);
    assert_eq!(with_nudge.len(), second.len() + 1);
    assert_eq!(request(&mut manager, &mut session, false), second);

    todo.status = "completed".into();
    crate::todo::save_todos(session.id(), &[todo]).unwrap();
    let completed = request(&mut manager, &mut session, false);
    assert!(completed.starts_with(&second));
    assert_eq!(completed.len(), second.len() + 1);
    let completed_delta = completed.last().unwrap()["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(completed_delta.contains("1 completed (not listed)"));
    assert!(
        !completed_delta
            .lines()
            .any(|line| line.starts_with('+') && line.contains("Audit the ledger")),
        "completed work must never be added back to the plan: {completed_delta}"
    );
    assert!(
        completed_delta
            .lines()
            .any(|line| line.starts_with('-') && line.contains("Audit the ledger")),
        "the plan delta must remove the newly completed row: {completed_delta}"
    );

    crate::todo::save_todos(session.id(), &[]).unwrap();
    let cleared = request(&mut manager, &mut session, false);
    assert!(cleared.starts_with(&completed));
    assert_eq!(cleared.len(), completed.len() + 1);
    assert!(
        cleared.last().unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("The todo plan is now empty")
    );
    assert_eq!(request(&mut manager, &mut session, false), cleared);

    crate::todo::save_todos(
        session.id(),
        &[crate::todo::TodoItem {
            id: "followup".into(),
            status: "pending".into(),
            content: "Verify the balance".into(),
            ..Default::default()
        }],
    )
    .unwrap();
    let new_checkpoint = crate::session::StoredCompactionState {
        plan_context: None,
        compacted_count: session.message_count(),
        ..checkpoint
    };
    manager.restore_persisted_state(&new_checkpoint, session.message_count());
    let after_compaction = request(&mut manager, &mut session, false);
    assert!(
        after_compaction.last().unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("[ ] Verify the balance")
    );
    assert!(!after_compaction.iter().any(|item| {
        item["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("Audit the ledger"))
    }));
    assert_eq!(request(&mut manager, &mut session, false), after_compaction);
}

#[test]
fn responses_replay_sends_only_a_small_delta_for_a_large_plan_edit() {
    let _guard = crate::storage::lock_test_env();
    let mut session = crate::session::Session::create(None, None);
    session.add_message(
        Role::User,
        Message::user("Review the fixture work items.").content,
    );
    let mut todos: Vec<_> = (0..200)
        .map(|i| crate::todo::TodoItem {
            id: i.to_string(),
            status: "pending".into(),
            content: format!("Work item {i:04}: verify the recorded fixture"),
            ..Default::default()
        })
        .collect();
    crate::todo::save_todos(session.id(), &todos).unwrap();
    let full = format_compaction_plan(session.id()).unwrap();
    assert!(
        (3_500..=4_096).contains(&full.len()),
        "fixture plan is {} bytes",
        full.len()
    );
    let checkpoint = crate::session::StoredCompactionState {
        summary_text: "Earlier conversation".into(),
        plan_context: Some(full),
        openai_encrypted_content: None,
        snapcompact: None,
        covers_up_to_turn: 1,
        original_turn_count: 1,
        compacted_count: session.message_count(),
    };
    let mut manager = CompactionManager::new();
    manager.restore_persisted_state(&checkpoint, session.message_count());
    session.adopt_compaction(Some(checkpoint));
    let wire = |manager: &mut CompactionManager, session: &mut crate::session::Session| {
        let replay = manager.messages_for_api_session(
            session,
            false,
            CompactionReplayFormat::OpenAiResponses,
        );
        jcode_provider_openai::request::build_responses_input(&replay.messages)
    };
    let original = wire(&mut manager, &mut session);
    assert!(
        original.last().unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("[ ] Work item 0000")
    );
    crate::todo::save_todos(session.id(), &todos).unwrap();
    let no_op = wire(&mut manager, &mut session);
    assert_eq!(no_op, original);

    todos[0].content = todos[0].content.replace("recorded", "replayed");
    crate::todo::save_todos(session.id(), &todos).unwrap();
    let changed = wire(&mut manager, &mut session);
    assert!(changed.starts_with(&original));
    assert_eq!(changed.len(), original.len() + 1);
    let delta = changed.last().unwrap()["content"][0]["text"]
        .as_str()
        .unwrap();
    println!(
        "913 tasks: checkpoint={} bytes, no-op=0 new bytes, edit={} bytes",
        original.last().unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .len(),
        delta.len()
    );
    assert!(
        delta.len() < 512,
        "single edit re-sent {} bytes",
        delta.len()
    );
    assert!(delta.contains("replayed fixture"));
    assert!(
        !delta.contains("Work item 0001"),
        "single edit re-sent neighboring work: {delta}"
    );

    session.save().unwrap();
    let mut session = crate::session::Session::load(session.id()).unwrap();
    let mut manager = CompactionManager::new();
    manager.restore_persisted_state(
        session.compaction().as_deref().unwrap(),
        session.message_count(),
    );
    assert_eq!(wire(&mut manager, &mut session), changed);
}

/// Closed work is counted, never listed, so a long plan cannot fill the
/// reminder budget with rows no reader may redo.
#[test]
fn reminder_lists_open_work_only_and_counts_closed_work() {
    let _guard = crate::storage::lock_test_env();
    let session = crate::session::Session::create(None, None);
    let session_id = session.id().to_owned();
    let mut todos: Vec<_> = (0..40)
        .map(|index| crate::todo::TodoItem {
            id: format!("done-{index}"),
            content: format!("finished ledger check {index}"),
            status: "completed".into(),
            ..Default::default()
        })
        .collect();
    todos.push(crate::todo::TodoItem {
        id: "open".into(),
        content: "Audit the ledger".into(),
        status: "in_progress".into(),
        group: Some("acceptance".into()),
        ..Default::default()
    });
    todos.push(crate::todo::TodoItem {
        id: "dropped".into(),
        content: "Dropped idea".into(),
        status: "cancelled".into(),
        ..Default::default()
    });
    crate::todo::save_todos(&session_id, &todos).unwrap();
    let plan = crate::compaction::format_compaction_plan(&session_id).unwrap();
    assert!(plan.contains("[>] (acceptance) Audit the ledger"), "{plan}");
    assert!(
        plan.contains("40 completed, 1 cancelled (not listed)"),
        "{plan}"
    );
    assert!(!plan.contains("finished ledger check"), "{plan}");
    assert!(!plan.contains("Dropped idea"), "{plan}");
    assert!(plan.len() <= 4 * 1024, "{} bytes", plan.len());
}
