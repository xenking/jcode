//! Auto-registration of headless lightweight client sessions as swarm members.

use super::*;

/// Ensure a session referenced by a lightweight Comm* request has a
/// SwarmMember entry. Headless `jcode run` sessions are in-process agents
/// whose session_id was never registered on the server (no Subscribe ever
/// happened), so every swarm lookup returns "Not in a swarm" (#1748).
/// Auto-registering here makes the swarm tool work for any lightweight
/// client without changing the transport or requiring a Subscribe frame.
pub(super) async fn ensure_lightweight_swarm_member(
    session_id: &str,
    sessions: &SessionAgents,
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    swarms_by_id: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    event_history: &Arc<RwLock<std::collections::VecDeque<SwarmEvent>>>,
    event_counter: &Arc<std::sync::atomic::AtomicU64>,
    swarm_event_tx: &broadcast::Sender<SwarmEvent>,
) {
    if !crate::config::config().features.swarm {
        return;
    }

    if swarm_members.read().await.contains_key(session_id) {
        return;
    }

    if sessions.contains(session_id).await {
        return;
    }

    let Ok(stub) = crate::session::Session::load_startup_stub(session_id) else {
        return;
    };
    let working_dir = stub.working_dir().map(PathBuf::from);

    let swarm_id = super::super::util::swarm_id_for_session(session_id);
    let now = std::time::Instant::now();

    let mut members = swarm_members.write().await;
    // Re-check under the write lock: another request may have registered
    // this session while we were waiting.
    if members.contains_key(session_id) {
        return;
    }
    members.insert(
        session_id.to_string(),
        SwarmMember {
            session_id: session_id.to_string(),
            event_tx: sessions.headless_event_sink(),
            event_txs: HashMap::new(),
            working_dir: working_dir.clone(),
            swarm_id: swarm_id.clone(),
            swarm_enabled: true,
            status: "ready".to_string(),
            detail: None,
            task_label: None,
            friendly_name: None,
            report_back_to_session_id: None,
            latest_completion_report: None,
            role: "agent".to_string(),
            joined_at: now,
            last_status_change: now,
            is_headless: true,
            output_tail: None,
            todo_progress: None,
            todo_items: Vec::new(),
            runtime: crate::protocol::SwarmMemberRuntime::default(),
        },
    );
    drop(members);

    if let Some(swarm_id) = swarm_id.as_ref() {
        let mut swarms = swarms_by_id.write().await;
        swarms
            .entry(swarm_id.clone())
            .or_insert_with(HashSet::new)
            .insert(session_id.to_string());
    }
    crate::server::record_swarm_event(
        event_history,
        event_counter,
        swarm_event_tx,
        session_id.to_string(),
        None,
        swarm_id,
        crate::server::SwarmEventType::MemberChange {
            action: "joined".into(),
        },
    )
    .await;

    crate::logging::event_info(
        "SWARM_LIFECYCLE",
        vec![
            ("phase", "lightweight_member_registered".to_string()),
            ("session_id", session_id.to_string()),
            ("working_dir_recovered", working_dir.is_some().to_string()),
        ],
    );
}
