use super::*;

#[tokio::test]
async fn swarm_worker_control_keeps_busy_worker_identity_and_respects_owner_policy() {
    let _env = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    struct RestoreHome(Option<std::ffi::OsString>);
    impl Drop for RestoreHome {
        fn drop(&mut self) {
            match &self.0 {
                Some(home) => crate::env::set_var("JCODE_HOME", home),
                None => crate::env::remove_var("JCODE_HOME"),
            }
            crate::config::Config::invalidate_cache();
        }
    }
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    std::fs::write(
        home.path().join("config.toml"),
        r#"
        [agents]
        swarm_model_selection = true
        swarm_pool = { "openai:alpha" = ["low"], "openai:beta" = ["low", "medium", "high"], "openai:gamma" = ["low"] }
        swarm_effort_caps = { "openai:beta" = "medium" }
        [compaction]
        snapcompact = false
    "#,
    )
    .unwrap();
    crate::config::Config::invalidate_cache();

    let (owner, worker, sibling, swarm) = (
        "session_retune_owner",
        "session_retune_worker",
        "session_retune_sibling",
        "retune-swarm",
    );
    let (lead, _lead_events) = member(owner, Some(swarm), "coordinator");
    let (mut child, _worker_events) = member(worker, Some(swarm), "worker");
    child.report_back_to_session_id = Some(owner.into());
    let (sibling_member, _sibling_events) = member(sibling, Some(swarm), "worker");
    let members = Arc::new(RwLock::new(HashMap::from([
        (owner.into(), lead),
        (worker.into(), child),
        (sibling.into(), sibling_member),
    ])));
    let swarms = Arc::new(RwLock::new(HashMap::from([(
        swarm.into(),
        HashSet::from([owner.into(), worker.into(), sibling.into()]),
    )])));
    let requests: FakeRequests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn Provider> = Arc::new(RoutingProvider {
        name: "openai",
        model: std::sync::Mutex::new("alpha".into()),
        effort: std::sync::Mutex::new("low".into()),
        speed: std::sync::Mutex::new(SpeedMode::Standard),
        requests: Some(Arc::clone(&requests)),
    });
    let worktree = home.path().to_str().unwrap();
    let mut session = crate::session::Session::create_with_id(worker.into(), None, None);
    session.apply_route(crate::session::Route {
        provider_key: Some("openai".into()),
        ..session.route()
    });
    session.mark_swarm_worker();
    session.apply_workspace(crate::session::Workspace {
        working_dir: Some(worktree.into()),
        ..session.workspace()
    });
    for index in 0..30 {
        session.add_message(
            if index % 2 == 0 {
                crate::message::Role::User
            } else {
                crate::message::Role::Assistant
            },
            vec![crate::message::ContentBlock::Text {
                text: format!(
                    "worker context {index}: {}",
                    "preserve this earlier conversation. ".repeat(200)
                ),
                cache_control: None,
            }],
        );
    }
    session.save().unwrap();
    let registry = Registry::new(Arc::clone(&provider)).await;
    let agent = Arc::new(Mutex::new(Agent::new_with_session(
        Arc::clone(&provider),
        registry,
        session,
        None,
    )));
    let sessions = Arc::new(crate::server::SessionManager::from_agents(HashMap::from([
        (worker.into(), Arc::clone(&agent)),
    ])));
    let (tx, mut rx) = mpsc::unbounded_channel();
    use crate::protocol::SwarmWorkerControl::{Compact, SetModel};
    let retune = || SetModel {
        model: "openai:beta".into(),
        effort: Some("xhigh".into()),
    };
    let command = async |id, requester: &str, control| {
        crate::server::comm_worker_control::handle(
            id,
            requester.into(),
            worker.into(),
            control,
            &tx,
            &sessions,
            &members,
            &swarms,
        )
        .await;
    };

    command(1, sibling, retune()).await;
    assert!(
        matches!(rx.recv().await, Some(ServerEvent::Error { id: 1, message, .. }) if message.contains("not an owned worker"))
    );
    command(
        2,
        owner,
        SetModel {
            model: "openai:outside-pool".into(),
            effort: None,
        },
    )
    .await;
    assert!(
        matches!(rx.recv().await, Some(ServerEvent::Error { id: 2, message, .. }) if message.contains("swarm_model_allowlist"))
    );
    let mut active_turn = agent.lock().await;
    command(
        9,
        owner,
        SetModel {
            model: "openai:gamma".into(),
            effort: None,
        },
    )
    .await;
    assert!(matches!(
        rx.recv().await,
        Some(ServerEvent::CommWorkerControlResponse {
            id: 9,
            scheduled: true,
            ..
        })
    ));
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        command(3, owner, retune()),
    )
    .await
    .unwrap();
    assert!(
        matches!(rx.recv().await, Some(ServerEvent::CommWorkerControlResponse { id: 3, scheduled: true, target_session, message }) if target_session == worker && message.contains("next provider request"))
    );
    assert_eq!(active_turn.provider_model(), "alpha");
    assert_eq!(
        members.read().await[worker]
            .runtime
            .pending_model
            .as_deref(),
        Some("openai:beta")
    );
    assert!(requests.lock().unwrap().is_empty());
    command(4, owner, Compact).await;
    assert!(
        matches!(rx.recv().await, Some(ServerEvent::CommWorkerControlResponse { id: 4, scheduled: true, message, .. }) if message.contains("compaction scheduled"))
    );
    assert!(!active_turn.is_compacting_now());
    let (events, mut observed) = mpsc::unbounded_channel();
    active_turn
        .run_once_streaming_mpsc("Continue", vec![], None, events)
        .await
        .unwrap();
    drop(active_turn);
    let emitted: Vec<_> = std::iter::from_fn(|| observed.try_recv().ok()).collect();
    assert!(emitted.iter().any(|event| matches!(event, ServerEvent::ModelChanged { model, reasoning_effort: Some(effort), .. } if model == "beta" && effort == "medium")));
    assert!(
        emitted
            .iter()
            .any(|event| matches!(event, ServerEvent::CompactionStarted { .. }))
    );
    let persisted = crate::session::Session::load(worker).unwrap();
    assert_eq!(persisted.working_dir(), Some(worktree));
    assert_eq!(persisted.reasoning_effort(), Some("medium"));
    assert!(Arc::ptr_eq(&sessions.snapshot().await[worker], &agent));
    assert!(
        persisted.message_count() > 30,
        "compaction must retain the transcript"
    );
    assert!(
        persisted.compaction().is_some(),
        "manual compaction must be applied, not only acknowledged"
    );
    let requests = requests.lock().unwrap();
    assert!(!requests.is_empty());
    assert!(
        requests
            .iter()
            .all(|(model, effort, _)| model == "beta" && effort == "medium")
    );
}
