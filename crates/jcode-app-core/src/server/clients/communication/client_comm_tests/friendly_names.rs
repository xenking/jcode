use super::*;

#[tokio::test]
async fn comm_message_accepts_friendly_name_dm_target() {
    let sender = test_agent().await;
    let target = test_agent().await;

    let sender_id = sender.lock().await.session_id().to_string();
    let target_id = target.lock().await.session_id().to_string();
    let swarm_id = "swarm-test".to_string();

    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([
            (sender_id.clone(), sender.clone()),
            (target_id.clone(), target.clone()),
        ]),
    ));
    let soft_interrupt_queues: SessionInterruptQueues = Arc::new(RwLock::new(HashMap::new()));

    let (sender_event_tx, _sender_event_rx) = mpsc::unbounded_channel();
    let (target_event_tx, mut target_event_rx) = mpsc::unbounded_channel();
    let (client_event_tx, mut client_event_rx) = mpsc::unbounded_channel();

    let swarm_members = Arc::new(RwLock::new(HashMap::from([
        (
            sender_id.clone(),
            SwarmMember {
                session_id: sender_id.clone(),
                event_tx: sender_event_tx,
                event_txs: HashMap::new(),
                working_dir: None,
                swarm_id: Some(swarm_id.clone()),
                swarm_enabled: true,
                status: "ready".to_string(),
                detail: None,
                friendly_name: Some("falcon".to_string()),
                report_back_to_session_id: None,
                latest_completion_report: None,
                role: "coordinator".to_string(),
                joined_at: Instant::now(),
                last_status_change: Instant::now(),
                is_headless: false,
                output_tail: None,
                todo_progress: None,
                todo_items: Vec::new(),
                runtime: crate::protocol::SwarmMemberRuntime::default(),
                task_label: None,
            },
        ),
        (
            target_id.clone(),
            SwarmMember {
                session_id: target_id.clone(),
                event_tx: target_event_tx,
                event_txs: HashMap::new(),
                working_dir: None,
                swarm_id: Some(swarm_id.clone()),
                swarm_enabled: true,
                status: "ready".to_string(),
                detail: None,
                friendly_name: Some("bear".to_string()),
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
                task_label: None,
            },
        ),
    ])));
    let swarms_by_id = Arc::new(RwLock::new(HashMap::from([(
        swarm_id.clone(),
        HashSet::from([sender_id.clone(), target_id.clone()]),
    )])));
    let channel_subscriptions = Arc::new(RwLock::new(HashMap::new()));
    let event_history: Arc<RwLock<std::collections::VecDeque<SwarmEvent>>> =
        Arc::new(RwLock::new(std::collections::VecDeque::new()));
    let event_counter = Arc::new(AtomicU64::new(0));
    let (swarm_event_tx, _) = broadcast::channel(16);
    let client_connections = Arc::new(RwLock::new(HashMap::new()));

    handle_comm_message(
        1,
        sender_id.clone(),
        "hello bear".to_string(),
        Some("bear".to_string()),
        None,
        Some(CommDeliveryMode::Notify),
        None,
        None,
        None,
        false,
        false,
        &client_event_tx,
        &sessions,
        &soft_interrupt_queues,
        &swarm_members,
        &swarms_by_id,
        &channel_subscriptions,
        &event_history,
        &event_counter,
        &swarm_event_tx,
        &client_connections,
    )
    .await;

    match target_event_rx.recv().await.expect("target notification") {
        ServerEvent::Notification {
            from_session,
            from_name,
            notification_type,
            message,
        } => {
            assert_eq!(from_session, sender_id);
            assert_eq!(from_name.as_deref(), Some("falcon"));
            match notification_type {
                NotificationType::Message { scope, channel, .. } => {
                    assert_eq!(scope.as_deref(), Some("dm"));
                    assert_eq!(channel, None);
                }
                other => panic!("unexpected notification type: {:?}", other),
            }
            assert_eq!(message, "DM from falcon: hello bear");
        }
        other => panic!("unexpected event: {:?}", other),
    }

    match client_event_rx.recv().await.expect("done event") {
        ServerEvent::Done { id } => assert_eq!(id, 1),
        other => panic!("unexpected client event: {:?}", other),
    }
}

#[tokio::test]
async fn comm_message_rejects_ambiguous_friendly_name_dm_target() {
    let sender = test_agent().await;
    let target_one = test_agent().await;
    let target_two = test_agent().await;

    let sender_id = sender.lock().await.session_id().to_string();
    let target_one_id = target_one.lock().await.session_id().to_string();
    let target_two_id = target_two.lock().await.session_id().to_string();
    let swarm_id = "swarm-test".to_string();

    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([
            (sender_id.clone(), sender.clone()),
            (target_one_id.clone(), target_one.clone()),
            (target_two_id.clone(), target_two.clone()),
        ]),
    ));
    let soft_interrupt_queues: SessionInterruptQueues = Arc::new(RwLock::new(HashMap::new()));

    let (sender_event_tx, _sender_event_rx) = mpsc::unbounded_channel();
    let (target_one_event_tx, _target_one_event_rx) = mpsc::unbounded_channel();
    let (target_two_event_tx, _target_two_event_rx) = mpsc::unbounded_channel();
    let (client_event_tx, mut client_event_rx) = mpsc::unbounded_channel();

    let swarm_members = Arc::new(RwLock::new(HashMap::from([
        (
            sender_id.clone(),
            SwarmMember {
                session_id: sender_id.clone(),
                event_tx: sender_event_tx,
                event_txs: HashMap::new(),
                working_dir: None,
                swarm_id: Some(swarm_id.clone()),
                swarm_enabled: true,
                status: "ready".to_string(),
                detail: None,
                friendly_name: Some("falcon".to_string()),
                report_back_to_session_id: None,
                latest_completion_report: None,
                role: "coordinator".to_string(),
                joined_at: Instant::now(),
                last_status_change: Instant::now(),
                is_headless: false,
                output_tail: None,
                todo_progress: None,
                todo_items: Vec::new(),
                runtime: crate::protocol::SwarmMemberRuntime::default(),
                task_label: None,
            },
        ),
        (
            target_one_id.clone(),
            SwarmMember {
                session_id: target_one_id.clone(),
                event_tx: target_one_event_tx,
                event_txs: HashMap::new(),
                working_dir: None,
                swarm_id: Some(swarm_id.clone()),
                swarm_enabled: true,
                status: "ready".to_string(),
                detail: None,
                friendly_name: Some("bear".to_string()),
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
                task_label: None,
            },
        ),
        (
            target_two_id.clone(),
            SwarmMember {
                session_id: target_two_id.clone(),
                event_tx: target_two_event_tx,
                event_txs: HashMap::new(),
                working_dir: None,
                swarm_id: Some(swarm_id.clone()),
                swarm_enabled: true,
                status: "ready".to_string(),
                detail: None,
                friendly_name: Some("bear".to_string()),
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
                task_label: None,
            },
        ),
    ])));
    let swarms_by_id = Arc::new(RwLock::new(HashMap::from([(
        swarm_id.clone(),
        HashSet::from([
            sender_id.clone(),
            target_one_id.clone(),
            target_two_id.clone(),
        ]),
    )])));
    let channel_subscriptions = Arc::new(RwLock::new(HashMap::new()));
    let event_history: Arc<RwLock<std::collections::VecDeque<SwarmEvent>>> =
        Arc::new(RwLock::new(std::collections::VecDeque::new()));
    let event_counter = Arc::new(AtomicU64::new(0));
    let (swarm_event_tx, _) = broadcast::channel(16);
    let client_connections = Arc::new(RwLock::new(HashMap::new()));

    handle_comm_message(
        1,
        sender_id,
        "hello bears".to_string(),
        Some("bear".to_string()),
        None,
        None,
        None,
        None,
        None,
        false,
        false,
        &client_event_tx,
        &sessions,
        &soft_interrupt_queues,
        &swarm_members,
        &swarms_by_id,
        &channel_subscriptions,
        &event_history,
        &event_counter,
        &swarm_event_tx,
        &client_connections,
    )
    .await;

    match client_event_rx.recv().await.expect("error event") {
        ServerEvent::Error { id, message, .. } => {
            assert_eq!(id, 1);
            assert!(message.contains("ambiguous in swarm"), "{message}");
            assert!(message.contains("Use an exact session id"), "{message}");
            assert!(message.contains(&target_one_id), "{message}");
            assert!(message.contains(&target_two_id), "{message}");
            assert!(message.contains("bear ["), "{message}");
        }
        other => panic!("unexpected client event: {:?}", other),
    }
}
