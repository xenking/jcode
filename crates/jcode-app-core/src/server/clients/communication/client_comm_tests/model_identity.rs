use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
struct SwitchedWorker(AtomicBool);

#[async_trait]
impl Provider for SwitchedWorker {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        anyhow::bail!("no completion expected")
    }

    fn name(&self) -> &str {
        if self.0.load(Ordering::Relaxed) {
            "OpenAI"
        } else {
            "OpenCode Go"
        }
    }

    fn model(&self) -> String {
        if self.0.load(Ordering::Relaxed) {
            "gpt-6.2-sol"
        } else {
            "deepseek-v4.1-flash"
        }
        .into()
    }

    fn set_model(&self, _: &str) -> Result<()> {
        self.0.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(Self(AtomicBool::new(self.0.load(Ordering::Relaxed))))
    }
}

#[tokio::test]
async fn comm_list_and_status_include_busy_member_model_identity() {
    check_busy_model_identity(false).await;
}

#[tokio::test]
async fn failover_regression_busy_model_identity_tracks_the_serving_route() {
    check_busy_model_identity(true).await;
}

async fn check_busy_model_identity(switch: bool) {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let requester = test_agent().await;
    let peer = if switch {
        let provider: Arc<dyn Provider> = Arc::new(SwitchedWorker::default());
        let registry = Registry::new(provider.clone()).await;
        Arc::new(Mutex::new(Agent::new(provider, registry)))
    } else {
        test_agent().await
    };

    let requester_id = requester.lock().await.session_id().to_string();
    let peer_id = peer.lock().await.session_id().to_string();
    let swarm_id = "swarm-test".to_string();

    let (requester_event_tx, mut requester_event_rx) = mpsc::unbounded_channel();
    let (peer_event_tx, _peer_event_rx) = mpsc::unbounded_channel();
    let (client_event_tx, mut client_event_rx) = mpsc::unbounded_channel();

    let swarm_members = Arc::new(RwLock::new(HashMap::from([
        (
            requester_id.clone(),
            SwarmMember {
                session_id: requester_id.clone(),
                event_tx: requester_event_tx,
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
            peer_id.clone(),
            SwarmMember {
                session_id: peer_id.clone(),
                event_tx: peer_event_tx,
                event_txs: HashMap::new(),
                working_dir: None,
                swarm_id: Some(swarm_id.clone()),
                swarm_enabled: true,
                status: "running".to_string(),
                detail: Some("working on tests".to_string()),
                friendly_name: Some("bear".to_string()),
                report_back_to_session_id: Some(requester_id.clone()),
                latest_completion_report: None,
                role: "agent".to_string(),
                joined_at: Instant::now(),
                last_status_change: Instant::now(),
                is_headless: false,
                output_tail: None,
                todo_progress: None,
                todo_items: Vec::new(),
                runtime: crate::protocol::SwarmMemberRuntime {
                    model: Some("busy-worker-model".into()),
                    provider: Some("busy-worker-provider".into()),
                    effort: Some("high".into()),
                    ..Default::default()
                },
                task_label: None,
            },
        ),
    ])));
    let swarms_by_id = Arc::new(RwLock::new(HashMap::from([(
        swarm_id,
        HashSet::from([requester_id.clone(), peer_id.clone()]),
    )])));
    let file_touch = crate::server::FileTouchService::new();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([
            (requester_id.clone(), requester.clone()),
            (peer_id.clone(), peer.clone()),
        ]),
    ));
    let client_connections = Arc::new(RwLock::new(HashMap::new()));
    let mut busy = peer.lock().await;
    let (provider, model, effort) = if switch {
        crate::server::session_manager::register_session_provider(
            &peer_id,
            &busy.provider_handle(),
        );
        busy.persist_session_now().unwrap();
        busy.set_model("openai:gpt-6.2-sol").unwrap();
        ("OpenAI", "gpt-6.2-sol", None)
    } else {
        ("busy-worker-provider", "busy-worker-model", Some("high"))
    };

    tokio::time::timeout(
        Duration::from_secs(2),
        handle_comm_list(
            1,
            Vec::new(),
            requester_id.clone(),
            &client_event_tx,
            &swarm_members,
            &swarms_by_id,
            &file_touch,
            &sessions,
            &client_connections,
        ),
    )
    .await
    .expect("list must not wait for the busy agent");

    match client_event_rx.recv().await.expect("comm list response") {
        ServerEvent::CommMembers { id, members, .. } => {
            assert_eq!(id, 1);
            let peer = members
                .into_iter()
                .find(|member| member.friendly_name.as_deref() == Some("bear"))
                .expect("peer entry present");
            assert_eq!(peer.status.as_deref(), Some("running"));
            assert_eq!(peer.detail.as_deref(), Some("working on tests"));
            assert_eq!(peer.provider_name.as_deref(), Some(provider));
            assert_eq!(peer.provider_model.as_deref(), Some(model));
            assert_eq!(peer.provider_effort.as_deref(), effort);
        }
        other => panic!("unexpected response: {other:?}"),
    }

    tokio::time::timeout(
        Duration::from_secs(2),
        crate::server::comm_sync::handle_comm_status(
            2,
            requester_id.clone(),
            peer_id.clone(),
            &sessions,
            &swarm_members,
            &client_connections,
            &file_touch,
            &client_event_tx,
        ),
    )
    .await
    .expect("status must not wait for the busy agent");
    match client_event_rx.recv().await.expect("comm status response") {
        ServerEvent::CommStatusResponse { id: 2, snapshot } => {
            assert_eq!(snapshot.provider_name.as_deref(), Some(provider));
            assert_eq!(snapshot.provider_model.as_deref(), Some(model));
        }
        other => panic!("unexpected response: {other:?}"),
    }

    if switch {
        crate::server::swarm_status::broadcast_swarm_status_now(
            vec![requester_id, peer_id.clone()],
            &swarm_members,
        )
        .await;
        let ServerEvent::SwarmStatus { members } = requester_event_rx.try_recv().unwrap() else {
            panic!("expected a swarm snapshot");
        };
        let peer = members
            .iter()
            .find(|member| member.session_id == peer_id)
            .unwrap();
        assert_eq!(peer.runtime.model.as_deref(), Some(model));
        assert_eq!(peer.runtime.provider.as_deref(), Some(provider));
        assert_eq!(peer.runtime.effort.as_deref(), effort);
        assert_eq!(
            crate::session::Session::load_startup_stub(&peer_id)
                .unwrap()
                .model(),
            Some(model),
        );
    }
}
