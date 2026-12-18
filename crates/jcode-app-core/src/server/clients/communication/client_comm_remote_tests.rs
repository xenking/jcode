use super::handle_comm_message;
use crate::protocol::ServerEvent;
use crate::server::{SessionInterruptQueues, SwarmEvent, SwarmMember};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, atomic::AtomicU64};
use std::time::Instant;
use tokio::sync::{RwLock, broadcast, mpsc};

#[tokio::test]
async fn comm_message_to_an_unlinked_remote_address_never_reaches_the_local_handler() {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (sender_event_tx, _sender_event_rx) = mpsc::unbounded_channel();
    let swarm_members = Arc::new(RwLock::new(HashMap::from([(
        "alpha".to_string(),
        SwarmMember {
            session_id: "alpha".to_string(),
            event_tx: sender_event_tx,
            event_txs: HashMap::new(),
            working_dir: None,
            swarm_id: Some("swarm-a".to_string()),
            swarm_enabled: true,
            status: "ready".to_string(),
            detail: None,
            friendly_name: Some("alpha".to_string()),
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
    )])));
    let swarms_by_id = Arc::new(RwLock::new(HashMap::from([(
        "swarm-a".to_string(),
        HashSet::from(["alpha".to_string()]),
    )])));
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::new(),
    ));
    let soft_interrupt_queues: SessionInterruptQueues = Arc::new(RwLock::new(HashMap::new()));
    let channel_subscriptions = Arc::new(RwLock::new(HashMap::new()));
    let event_history: Arc<RwLock<std::collections::VecDeque<SwarmEvent>>> =
        Arc::new(RwLock::new(std::collections::VecDeque::new()));
    let event_counter = Arc::new(AtomicU64::new(0));
    let (swarm_event_tx, _) = broadcast::channel(16);
    let client_connections = Arc::new(RwLock::new(HashMap::new()));
    let (client_event_tx, mut client_event_rx) = mpsc::unbounded_channel();

    handle_comm_message(
        7,
        "alpha".to_string(),
        "hello".to_string(),
        Some("fox@ai-core".to_string()),
        None,
        None,
        None,
        None,
        None,
        false,
        true,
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

    let message =
        match tokio::time::timeout(std::time::Duration::from_secs(5), client_event_rx.recv()).await
        {
            Ok(Some(ServerEvent::Error { id: 7, message, .. })) => message,
            other => panic!("expected an unlinked-address refusal, got {other:?}"),
        };
    assert!(message.contains("No link"), "{message}");
    assert!(message.contains("fox@ai-core"), "{message}");
    assert!(message.contains("jcode iroh link"), "{message}");
    assert!(message.contains("remote spawn"), "{message}");
    assert!(
        !message.contains("Unknown session"),
        "must not fall through to local resolution: {message}"
    );
}
