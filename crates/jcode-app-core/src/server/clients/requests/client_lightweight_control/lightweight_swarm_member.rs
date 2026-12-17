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

    // Subscribe owns live session membership. Honor its disabled state.
    if sessions.contains(session_id).await {
        return;
    }

    // Headless `jcode run` saves a stub before executing tools. Reject unknown IDs
    // and read the caller's cwd from its stub. CommSpawn's cwd belongs to the worker.
    let Ok(stub) = crate::session::Session::load_startup_stub(session_id) else {
        return;
    };
    let working_dir = stub.working_dir().map(PathBuf::from);

    let swarm_id = super::super::util::swarm_id_for_session(session_id);
    let now = std::time::Instant::now();

    // Create a dedicated event channel for the member with a lifecycle-owned
    // drain task, mirroring create_headless_session's pattern: the channel
    // stays open for as long as the member exists in swarm_members. Without
    // the drain task, dropping the receiver would close the channel
    // immediately, and a shared-swarm root replacement would treat the
    // still-running coordinator as unreachable (review: "Live coordinator
    // gets replaced"). When the member is removed (comm stop / daemon
    // shutdown), dropping the last sender closes the channel and the drain
    // task exits naturally.
    //
    // KNOWN LIMITATION (design follow-up): the drain task keeps the channel
    // open after the headless caller exits, so the member stays "ready". In
    // a shared swarm (JCODE_SWARM_ID), a later root's spawn may defer to
    // the exited coordinator. The proper fix requires a session-exit hook
    // (mark/remove the auto-registered member when the in-process `jcode run`
    // session reaches its terminal state): connection close is NOT a valid
    // proxy (it only proves one request finished, not that the session
    // exited). Tracked as a follow-up; the single-caller case (the primary
    // use case: headless run + swarm spawn) works correctly.
    let (member_event_tx, mut member_event_rx) = mpsc::unbounded_channel::<ServerEvent>();
    tokio::spawn(async move {
        while member_event_rx.recv().await.is_some() {
            // Drain events to keep the channel alive
        }
    });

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
            event_tx: member_event_tx,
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
