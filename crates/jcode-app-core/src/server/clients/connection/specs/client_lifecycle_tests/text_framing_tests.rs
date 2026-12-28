#[tokio::test]
async fn text_framing_keeps_order_across_active_attachments_and_journal_replay() {
    use jcode_session_types::assistant_text::AssistantTextFrame as Frame;
    let _guard = crate::storage::lock_test_env();
    let _runtime = IsolatedReloadRecoveryEnv::new();
    let session_id = "session_live_attachment_fanout";

    let resume = Arc::new(tokio::sync::Notify::new());
    let provider: Arc<dyn Provider> = Arc::new(FanoutStreamProvider(Arc::clone(&resume)));
    let registry = Registry::new(Arc::clone(&provider)).await;
    let mut session = crate::session::Session::create_with_id(session_id.to_string(), None, None);
    session.apply_route(crate::session::Route {
        model: Some("fanout-stream".to_string()),
        ..session.route()
    });
    let agent = Arc::new(Mutex::new(Agent::new_with_session(
        provider, registry, session, None,
    )));

    let (origin_tx, mut origin_rx) = mpsc::unbounded_channel::<ServerEvent>();
    let (attached_tx, mut attached_rx) = mpsc::unbounded_channel::<ServerEvent>();
    let swarm_members = Arc::new(RwLock::new(HashMap::from([(
        session_id.to_string(),
        SwarmMember {
            session_id: session_id.to_string(),
            event_tx: origin_tx.clone(),
            event_txs: HashMap::from([("origin".to_string(), origin_tx.clone())]),
            working_dir: None,
            swarm_id: None,
            swarm_enabled: false,
            status: "ready".to_string(),
            detail: None,
            task_label: None,
            friendly_name: None,
            report_back_to_session_id: None,
            latest_completion_report: None,
            role: "agent".to_string(),
            joined_at: Instant::now(),
            last_status_change: Instant::now(),
            is_headless: false,
            output_tail: None,
            todo_progress: None,
            todo_items: Vec::new(),
            runtime: crate::protocol::SwarmMemberRuntime::default(),
        },
    )])));
    let swarms_by_id = Arc::new(RwLock::new(HashMap::new()));
    let event_history = Arc::new(RwLock::new(std::collections::VecDeque::new()));
    let event_counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (swarm_event_tx, _) = broadcast::channel(8);
    let (processing_done_tx, mut processing_done_rx) = mpsc::unbounded_channel();
    let mut client_is_processing = false;
    let mut processing_message_id = None;
    let mut processing_session_id = None;
    let mut processing_task = None;

    start_processing_message(
        ProcessingMessage {
            inline_html: false,
            attachment_data: None,
            queued_client_id: None,
            jarvis_voice: false,
            resume_cache_pause: false,
            id: 479,
            content: "stream to every attachment".to_string(),
            images: Vec::new(),
            system_reminder: None,
            active_skill: None,
            pending_check: None,
            server_failover: false,
        },
        session_id,
        &mut ProcessingState {
            client_is_processing: &mut client_is_processing,
            message_id: &mut processing_message_id,
            session_id: &mut processing_session_id,
            task: &mut processing_task,
        },
        &agent,
        &origin_tx,
        &processing_done_tx,
        Vec::new(),
        &SwarmStatusRefs {
            members: &swarm_members,
            swarms_by_id: &swarms_by_id,
            event_history: &event_history,
            event_counter: &event_counter,
            event_tx: &swarm_event_tx,
        },
    )
    .await;

    let first_id = loop {
        let event = tokio::time::timeout(Duration::from_secs(2), origin_rx.recv())
            .await
            .expect("origin should receive the initial stream event promptly")
            .expect("origin event channel should remain open");
        if let ServerEvent::TurnEvent {
            event, text_frames, ..
        } = event
            && matches!(*event, ServerEvent::TextDelta { ref text } if text == "**Élé")
        {
            let Some(
                [
                    Frame::Append {
                        message_id,
                        offset: 0,
                    },
                ],
            ) = text_frames.as_deref()
            else {
                panic!("first text delta has no turn-scoped block: {text_frames:?}");
            };
            break message_id.clone();
        }
    };

    crate::server::register_session_event_sender(
        &swarm_members,
        session_id,
        "attached",
        attached_tx,
    )
    .await;

    for event in [
        ServerEvent::Notification {
            from_session: "worker".into(),
            from_name: None,
            notification_type: crate::protocol::NotificationType::Message {
                scope: Some("dm".into()),
                channel: None,
                tldr: None,
            },
            message: "Incoming DM".into(),
        },
        ServerEvent::MemoryInjected {
            memory: None,
            count: 1,
            prompt: "One recalled memory".into(),
            display_prompt: None,
            prompt_chars: 19,
            computed_age_ms: 0,
        },
    ] {
        assert_eq!(
            super::super::super::state::fanout_session_event(&swarm_members, session_id, event)
                .await,
            2
        );
    }
    resume.notify_one();

    for rx in [&mut origin_rx, &mut attached_rx] {
        let mut observed = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(8), rx.recv())
                .await
                .unwrap_or_else(|_| panic!("attachment stopped after events {observed:?}"))
                .expect("attachment event channel should remain open");
            match event {
                ServerEvent::Notification { .. } => observed.push("dm"),
                ServerEvent::MemoryInjected { .. } => observed.push("memory"),
                ServerEvent::TurnEvent {
                    event, text_frames, ..
                } => match *event {
                    ServerEvent::TextDelta { text } if text == "ments** prêts." => {
                        assert!(
                            matches!(text_frames.as_deref(), Some([Frame::Append { message_id, offset }])
                            if message_id == &first_id && *offset == "**Élé".len())
                        );
                        observed.push("continuation");
                    }
                    ServerEvent::TextDone => {
                        assert!(
                            matches!(text_frames.as_deref(), Some([Frame::Complete { message_id, text }])
                            if message_id == &first_id && text == "**Éléments** prêts.")
                        );
                        observed.push("first block complete");
                    }
                    ServerEvent::TextDelta { text } if text == "Mode réglé." => {
                        assert!(
                            matches!(text_frames.as_deref(), Some([Frame::Append { message_id, offset: 0 }])
                            if message_id != &first_id)
                        );
                        observed.push("new block");
                    }
                    ServerEvent::MessageEnd { .. } => observed.push("message end"),
                    ServerEvent::Done { id: 479 } => break,
                    ServerEvent::Error { message, .. } => panic!("turn failed: {message}"),
                    _ => {}
                },
                ServerEvent::Error { message, .. } => panic!("attachment failed: {message}"),
                _ => {}
            }
        }
        assert_eq!(
            observed,
            [
                "dm",
                "memory",
                "continuation",
                "first block complete",
                "new block",
                "message end"
            ]
        );
    }

    let (done_id, result, _, _, _) =
        tokio::time::timeout(Duration::from_secs(2), processing_done_rx.recv())
            .await
            .expect("processing should complete promptly")
            .expect("processing completion channel should remain open");
    assert_eq!(done_id, 479);
    result.expect("turn should complete successfully");

    let persisted = crate::session::Session::load(session_id).unwrap();
    let answers: Vec<_> = crate::session::render_messages(&persisted)
        .into_iter()
        .filter(|row| row.role == "assistant")
        .map(|row| row.content)
        .collect();
    assert_eq!(answers, ["**Éléments** prêts.", "Mode réglé."]);

    if let Some(handle) = processing_task.take() {
        handle.await.expect("processing task join");
    }
}
