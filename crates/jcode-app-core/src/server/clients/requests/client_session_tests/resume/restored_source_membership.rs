#[tokio::test]
async fn handle_resume_session_publishes_restored_source_membership() -> Result<()> {
    let _guard = crate::storage::lock_test_env();
    let (_runtime, prev_runtime) = setup_runtime_dir()?;

    let target_session_id = "session_existing_restored_source_membership";
    let temp_session_id = "session_temp_restored_source_membership";
    let mut persisted = crate::session::Session::create_with_id(
        target_session_id.to_string(),
        None,
        Some("Restored Source Membership".to_string()),
    );
    persisted.save()?;

    let provider: Arc<dyn Provider> = Arc::new(MockProvider);
    let registry = Registry::new(provider.clone()).await;
    let new_agent = Arc::new(Mutex::new(build_test_agent_with_id(
        provider.clone(),
        registry.clone(),
        temp_session_id,
        Vec::new(),
    )));
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(temp_session_id.to_string(), Arc::clone(&new_agent))]),
    ));
    let shutdown_signals = Arc::new(RwLock::new(HashMap::<String, InterruptSignal>::new()));
    let soft_interrupt_queues: SessionInterruptQueues = Arc::new(RwLock::new(HashMap::new()));
    let now = Instant::now();
    let client_connections = Arc::new(RwLock::new(HashMap::from([(
        "conn_restore".to_string(),
        ClientConnectionInfo {
            client_id: "conn_restore".to_string(),
            session_id: temp_session_id.to_string(),
            client_instance_id: None,
            debug_client_id: Some("debug_restore".to_string()),
            connected_at: now,
            last_seen: now,
            is_processing: false,
            current_tool_name: None,
            terminal_env: Vec::new(),
            disconnect_tx: mpsc::unbounded_channel().0,
        },
    )])));
    let client_debug_state = Arc::new(RwLock::new(ClientDebugState::default()));
    let old_swarm = format!("session:{temp_session_id}");
    let new_swarm = format!("session:{target_session_id}");
    let mut temp_member = test_swarm_member(temp_session_id, "ready");
    temp_member.swarm_id = Some(old_swarm.clone());
    let swarm_members = Arc::new(RwLock::new(HashMap::from([(
        temp_session_id.to_string(),
        temp_member,
    )])));
    let swarms_by_id = Arc::new(RwLock::new(HashMap::from([(
        old_swarm.clone(),
        HashSet::from([temp_session_id.to_string()]),
    )])));
    let file_touch = FileTouchService::new();
    let channel_subscriptions = Arc::new(RwLock::new(HashMap::<
        String,
        HashMap<String, HashSet<String>>,
    >::new()));
    let channel_subscriptions_by_session = Arc::new(RwLock::new(HashMap::<
        String,
        HashMap<String, HashSet<String>>,
    >::new()));
    let swarm_plans = Arc::new(RwLock::new(HashMap::<String, VersionedPlan>::new()));
    let swarm_coordinators = Arc::new(RwLock::new(HashMap::<String, String>::new()));
    let client_count = Arc::new(RwLock::new(1usize));
    let (writer, _peer_stream) = test_writer()?;
    let (client_event_tx, mut client_event_rx) = mpsc::unbounded_channel::<ServerEvent>();
    let event_history = Arc::new(RwLock::new(VecDeque::<SwarmEvent>::new()));
    let event_counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (swarm_event_tx, _swarm_event_rx) = broadcast::channel::<SwarmEvent>(8);
    let mcp_pool = Arc::new(crate::mcp::SharedMcpPool::from_default_config());

    let mut client_selfdev = false;
    let mut client_session_id = temp_session_id.to_string();
    handle_resume_session(
        45,
        target_session_id.to_string(),
        None,
        super::ResumeTarget::Normal,
        None,
        None,
        false,
        None,
        true,
        &mut client_selfdev,
        &mut client_session_id,
        "conn_restore",
        &new_agent,
        &provider,
        &registry,
        &sessions,
        &shutdown_signals,
        &soft_interrupt_queues,
        &client_connections,
        &client_debug_state,
        &swarm_members,
        &swarms_by_id,
        &file_touch,
        &channel_subscriptions,
        &channel_subscriptions_by_session,
        &swarm_plans,
        &swarm_coordinators,
        &client_count,
        &writer,
        "test-server",
        "🌿",
        &client_event_tx,
        &mcp_pool,
        &event_history,
        &event_counter,
        &swarm_event_tx,
        false,
        false,
    )
    .await?;

    let events = collect_events_until_done(&mut client_event_rx, 45).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ServerEvent::Done { id } if *id == 45)),
        "expected Done event for restored attach, got {events:?}"
    );
    assert_eq!(client_session_id, target_session_id);
    let history = event_history.read().await;
    let left = history
        .iter()
        .filter(|event| {
            event.session_id == temp_session_id
                && event.swarm_id.as_deref() == Some(old_swarm.as_str())
                && matches!(&event.event, crate::server::SwarmEventType::MemberChange { action } if action == "left")
        })
        .count();
    let joined = history
        .iter()
        .filter(|event| {
            event.session_id == target_session_id
                && event.swarm_id.as_deref() == Some(new_swarm.as_str())
                && matches!(&event.event, crate::server::SwarmEventType::MemberChange { action } if action == "joined")
        })
        .count();
    assert_eq!(
        (left, joined),
        (1, 1),
        "restored source membership events: {history:?}"
    );
    drop(history);
    restore_runtime_dir(prev_runtime);
    Ok(())
}
