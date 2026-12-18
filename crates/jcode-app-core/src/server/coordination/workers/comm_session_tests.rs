#![cfg_attr(test, allow(clippy::await_holding_lock))]

use super::spawn_workspace::resolve as resolve_spawn_working_dir;
use super::{
    CoordinatorSpawnIdentity, ensure_spawn_coordinator_swarm, owns_worker,
    resolve_coordinator_spawn_identity, resolve_stop_target_session, resolve_swarm_spawn_selection,
    spawn_admission_lock,
};
use crate::agent::Agent;
use crate::message::{Message, ToolDefinition};
use crate::protocol::{NotificationType, ServerEvent};
use crate::provider::{EventStream, Provider};
use crate::server::{SwarmMember, VersionedPlan};
use crate::tool::Registry;
use anyhow::Result;
use async_trait::async_trait;
use jcode_message_types::{SpeedAvailability, SpeedMode, SpeedOption};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Instant;
use tokio::sync::{Mutex, RwLock, broadcast, mpsc};

struct MockProvider;

#[tokio::test]
async fn model_subset_filters_template_catalog_for_drafts_and_swarm() {
    struct RestoreHome(Option<std::ffi::OsString>);
    impl Drop for RestoreHome {
        fn drop(&mut self) {
            match self.0.take() {
                Some(home) => crate::env::set_var("JCODE_HOME", home),
                None => crate::env::remove_var("JCODE_HOME"),
            }
            crate::config::invalidate_config_cache();
        }
    }

    struct DirectProvider;
    #[async_trait]
    impl Provider for DirectProvider {
        async fn complete(
            &self,
            _: &[Message],
            _: &[ToolDefinition],
            _: &str,
            _: Option<&str>,
        ) -> Result<EventStream> {
            anyhow::bail!("listing models must not start an inference")
        }

        fn model(&self) -> String {
            "retired".into()
        }

        fn name(&self) -> &str {
            "Example gateway"
        }

        fn fork(&self) -> Arc<dyn Provider> {
            Arc::new(Self)
        }

        fn model_routes(&self) -> Vec<crate::provider::ModelRoute> {
            ["kept", "retired"]
                .map(|model| crate::provider::ModelRoute {
                    model: model.into(),
                    provider: self.name().into(),
                    api_method: "openai-compatible:example-gateway".into(),
                    available: true,
                    detail: String::new(),
                    cheapness: None,
                    usage: None,
                    account: None,
                    icon: None,
                    speed_options: Vec::new(),
                    reasoning_efforts: None,
                })
                .into()
        }
    }

    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    std::fs::write(
        home.path().join("config.toml"),
        "[models.allowed]\nexample-gateway = ['kept']\n",
    )
    .unwrap();
    crate::config::invalidate_config_cache();
    let provider: Arc<dyn Provider> = Arc::new(DirectProvider);
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::new(),
    ));
    for session in ["", "nonresident-worker"] {
        let mut result = None;
        super::handle_comm_list_models(1, session, &sessions, &provider, |event| {
            result = Some(event);
        })
        .await;
        let Some(ServerEvent::CommListModelsResponse {
            current_model,
            model_routes,
            ..
        }) = result
        else {
            panic!("expected model catalog");
        };
        if session.is_empty() {
            assert_eq!(current_model.as_deref(), Some("retired"));
        }
        let offers: Vec<_> = model_routes
            .iter()
            .map(|route| route.model.as_str())
            .collect();
        assert_eq!(offers, ["kept"], "session {session:?}");
    }
}

type FakeRequests = Arc<std::sync::Mutex<Vec<(String, String, SpeedMode)>>>;

struct RoutingProvider {
    name: &'static str,
    model: std::sync::Mutex<String>,
    effort: std::sync::Mutex<String>,
    speed: std::sync::Mutex<SpeedMode>,
    requests: Option<FakeRequests>,
}

impl RoutingProvider {
    fn new(model: &str) -> Self {
        Self {
            name: "mock",
            model: std::sync::Mutex::new(model.into()),
            effort: std::sync::Mutex::new("medium".into()),
            speed: std::sync::Mutex::new(SpeedMode::Fast),
            requests: None,
        }
    }
}

#[async_trait]
impl Provider for RoutingProvider {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        let Some(requests) = &self.requests else {
            anyhow::bail!("routing regression must not make model calls");
        };
        assert!(jcode_provider_core::worker_request_is_pinned());
        requests.lock().unwrap().push((
            self.model(),
            self.reasoning_effort().unwrap(),
            self.speed_mode(),
        ));
        use crate::message::StreamEvent;
        Ok(Box::pin(futures::stream::iter([
            Ok(StreamEvent::TextDelta("fake response".into())),
            Ok(StreamEvent::MessageEnd {
                stop_reason: Some("end_turn".into()),
            }),
        ])))
    }
    fn name(&self) -> &str {
        self.name
    }
    fn active_resolved_credential(&self) -> Option<jcode_provider_core::ResolvedCredential> {
        (self.name == "openai").then_some(jcode_provider_core::ResolvedCredential::ApiKey)
    }
    fn model(&self) -> String {
        self.model.lock().unwrap().clone()
    }
    fn set_model(&self, model: &str) -> Result<()> {
        *self.model.lock().unwrap() = model
            .rsplit_once(':')
            .map(|(_, model)| model)
            .unwrap_or(model)
            .to_string();
        Ok(())
    }
    fn reasoning_effort(&self) -> Option<String> {
        Some(self.effort.lock().unwrap().clone())
    }
    fn set_reasoning_effort(&self, effort: &str) -> Result<()> {
        *self.effort.lock().unwrap() = effort.into();
        Ok(())
    }
    fn available_efforts(&self) -> Vec<&'static str> {
        vec!["low", "medium", "high", "xhigh"]
    }
    fn speed_options(&self, model: &str) -> Vec<SpeedOption> {
        let mut options = vec![SpeedOption::standard()];
        if model != "unsupported-speed" {
            options.extend(
                [SpeedMode::Fast, SpeedMode::Ultrafast].map(|mode| SpeedOption {
                    mode,
                    availability: if model == "acceleratable-lane" {
                        SpeedAvailability::Unknown
                    } else {
                        SpeedAvailability::Available
                    },
                    reason: None,
                }),
            );
        }
        options
    }
    fn speed_mode(&self) -> SpeedMode {
        *self.speed.lock().unwrap()
    }
    fn set_speed_mode(&self, speed: SpeedMode) -> Result<()> {
        anyhow::ensure!(
            self.speed_options(&self.model())
                .iter()
                .any(|option| option.mode == speed)
        );
        *self.speed.lock().unwrap() = speed;
        Ok(())
    }
    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(Self {
            name: self.name,
            model: std::sync::Mutex::new(self.model()),
            effort: std::sync::Mutex::new(self.reasoning_effort().unwrap()),
            speed: std::sync::Mutex::new(self.speed_mode()),
            requests: self.requests.clone(),
        })
    }

    fn supports_compaction(&self) -> bool {
        self.requests.is_some()
    }
}

#[async_trait]
impl Provider for MockProvider {
    async fn complete(
        &self,
        _messages: &[Message],
        _tools: &[ToolDefinition],
        _system: &str,
        _resume_session_id: Option<&str>,
    ) -> Result<EventStream> {
        Err(anyhow::anyhow!("mock provider should not be called"))
    }

    fn name(&self) -> &str {
        "mock"
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(MockProvider)
    }
}

fn member(
    session_id: &str,
    swarm_id: Option<&str>,
    role: &str,
) -> (SwarmMember, mpsc::UnboundedReceiver<ServerEvent>) {
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    (
        SwarmMember {
            session_id: session_id.to_string(),
            event_tx,
            event_txs: HashMap::new(),
            working_dir: None,
            swarm_id: swarm_id.map(|id| id.to_string()),
            swarm_enabled: true,
            status: "ready".to_string(),
            detail: None,
            friendly_name: Some(session_id.to_string()),
            report_back_to_session_id: None,
            latest_completion_report: None,
            role: role.to_string(),
            joined_at: Instant::now(),
            last_status_change: Instant::now(),
            is_headless: false,
            output_tail: None,
            todo_progress: None,
            todo_items: Vec::new(),
            runtime: crate::protocol::SwarmMemberRuntime::default(),
            task_label: None,
        },
        event_rx,
    )
}

async fn test_agent_with_working_dir(session_id: &str, working_dir: &str) -> Arc<Mutex<Agent>> {
    let provider: Arc<dyn Provider> = Arc::new(MockProvider);
    let registry = Registry::new(provider.clone()).await;
    let mut session = crate::session::Session::create_with_id(session_id.to_string(), None, None);
    session.apply_route(crate::session::Route {
        model: Some("mock".to_string()),
        ..session.route()
    });
    session.apply_workspace(crate::session::Workspace {
        working_dir: Some(working_dir.to_string()),
        ..session.workspace()
    });
    let mut agent = Agent::new_with_session(provider, registry, session, None);
    agent.set_working_dir(working_dir);
    Arc::new(Mutex::new(agent))
}

async fn assert_headless_initial_status(has_initial_turn: bool, expected: &str) {
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    crate::env::set_var("JCODE_HOME", home.path());
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::new(),
    ));
    let members = Arc::new(RwLock::new(HashMap::new()));
    let provider: Arc<dyn Provider> = Arc::new(MockProvider);
    let result = super::create_headless_session(
        &sessions,
        &Arc::new(RwLock::new(String::new())),
        &provider,
        None,
        &members,
        &Arc::new(RwLock::new(HashMap::new())),
        &Arc::new(RwLock::new(HashMap::new())),
        false,
        None,
        None,
        Some("owner".into()),
        has_initial_turn,
        crate::server::headless::HeadlessMemoryScope::IsolatedTest,
        None,
    )
    .await;
    crate::env::remove_var("JCODE_HOME");
    let members = members.read().await;
    let worker = &members[&result.unwrap().session_id];
    assert_eq!(worker.status, expected);
}

async fn assert_premium_worker_approval(model: &str, auto_lane: bool, speed: Option<SpeedMode>) {
    let _env = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let previous = jcode_env::var_os("JCODE_HOME");
    crate::env::set_var("JCODE_HOME", home.path());
    std::fs::write(
        home.path().join("config.toml"),
        format!("[agents]\nswarm_effort_caps = {{ \"{model}\" = \"high\" }}\nswarm_speed_caps = {{ \"mock:{model}\" = \"fast\", \"openai-api:auth-cap-worker\" = \"standard\" }}\n"),
    )
    .unwrap();
    crate::config::invalidate_config_cache();
    let auth_cap_route = RoutingProvider {
        name: "openai",
        ..RoutingProvider::new("auth-cap-worker")
    };
    assert_eq!(
        Agent::cap_worker_speed(&auth_cap_route, Some("openai"), SpeedMode::Fast),
        SpeedMode::Standard
    );
    let coordinator = "session_lead_1_test";
    let lane = auto_lane.then(|| {
        let task = crate::todo::TodoItem {
            id: "premium-task".into(),
            content: "Exercise premium automatic lane".into(),
            status: "pending".into(),
            stage: Some(1),
            group: Some("premium-lane".into()),
            lane_owner: Some("worker".into()),
            lane_speed: speed,
            ..Default::default()
        };
        let lane = crate::todo::stages::lane_id(&task);
        crate::todo::save_todos(coordinator, &[task]).unwrap();
        lane
    });
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::new(),
    ));
    let requests = FakeRequests::default();
    let provider: Arc<dyn Provider> = Arc::new(RoutingProvider {
        requests: Some(requests.clone()),
        ..RoutingProvider::new(model)
    });
    let (parent, _receiver) = member(coordinator, Some("swarm"), "coordinator");
    let state = crate::server::SwarmState::new(
        HashMap::from([(coordinator.into(), parent)]),
        HashMap::from([("swarm".into(), HashSet::from([coordinator.into()]))]),
        HashMap::new(),
        HashMap::new(),
    );
    let pool = Arc::new(crate::mcp::SharedMcpPool::new(Default::default()));
    let global = Arc::new(RwLock::new(String::new()));
    let history = Arc::new(RwLock::new(VecDeque::new()));
    let counter = Arc::new(AtomicU64::new(0));
    let events = broadcast::channel(16).0;
    let queues = Arc::new(RwLock::new(HashMap::new()));
    let clients = Arc::new(RwLock::new(HashMap::new()));
    let (automation, mut automation_rx) = mpsc::unbounded_channel();
    let _automation = crate::tool::interactive::attach_client(coordinator, automation, false);
    let spawn = |key: &'static str, lane, effort: &'static str, requested_speed| {
        super::spawn_swarm_agent(
            coordinator,
            "swarm",
            lane,
            Some(home.path().to_string_lossy().into_owned()),
            None,
            Some("Execute isolated fake turn".into()),
            Some(crate::config::SwarmSpawnMode::Headless),
            None,
            Some(effort.into()),
            requested_speed,
            None,
            None,
            None,
            key,
            &sessions,
            &global,
            &provider,
            &state.members,
            &state.swarms_by_id,
            &state.coordinators,
            &state.plans,
            &history,
            &counter,
            &events,
            &pool,
            &queues,
            &clients,
        )
    };
    let explicit_speed = if auto_lane { None } else { speed };
    let target = |key| spawn(key, lane.clone(), "xhigh", explicit_speed);
    let effective = if speed.is_some() {
        SpeedMode::Fast
    } else {
        SpeedMode::Standard
    };
    let unattended = target("premium-fake-test").await.unwrap_err();
    assert!(
        unattended.to_string().contains("explicit owner approval"),
        "{unattended:#}"
    );
    for choice in ["Deny", "Allow this worker"] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let attachment = crate::tool::interactive::attach_client(coordinator, tx, true);
        let reply = async {
            let ask = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let question = ask.ask_questions.unwrap().to_string();
            if auto_lane && speed.is_some() {
                assert!(
                    question.contains("Account availability is unconfirmed"),
                    "{question}"
                );
            }
            assert!(question.contains(model), "{question}");
            assert!(question.contains("effort high"), "{question}");
            assert!(
                question.contains(&format!("Speed requested: {:?}", speed.unwrap_or_default())),
                "{question}"
            );
            assert!(
                question.contains(&format!("Effective speed: {effective:?}")),
                "{question}"
            );
            assert!(sessions.ids().await.is_empty());
            assert_eq!(state.members.read().await.len(), 1);
            assert!(requests.lock().unwrap().is_empty());
            assert!(
                automation_rx.try_recv().is_err(),
                "automation must not receive owner approval"
            );
            assert!(!crate::tool::interactive::answer_with_text(
                coordinator,
                "Allow this worker",
                vec![]
            ));
            ask.response_tx
                .send(
                    serde_json::json!({
                        "answers": [{"selected": [choice]}]
                    })
                    .to_string(),
                )
                .unwrap();
        };
        let (result, ()) = tokio::join!(target("premium-fake-test"), reply);
        drop(attachment);
        if choice == "Deny" {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("explicit owner approval")
            );
            assert!(requests.lock().unwrap().is_empty());
            continue;
        }
        let sid = result.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            while requests.lock().unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let agent = sessions.get(&sid).await.unwrap();
            drop(agent.lock().await);
        })
        .await
        .unwrap();
        let expected = (model.into(), "high".into(), effective);
        let startup_count = requests.lock().unwrap().len();
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .all(|observed| observed == &expected)
        );
        if !auto_lane {
            assert_eq!(startup_count, 1);
        }
        let saved = crate::session::Session::load(&sid).unwrap();
        let status = saved.speed_state().worker.unwrap();
        assert_eq!(status.requested, speed.unwrap_or_default());
        assert_eq!(status.effective, effective);
        assert!(saved.is_worker_model_approved(model, "mock", Some("high")));
        assert!(!saved.is_worker_model_approved(model, "mock", Some("xhigh")));
        assert!(!saved.is_worker_model_approved("gpt-5.4", "mock", Some("high")));
        assert_eq!(
            target("premium-fake-test").await.unwrap(),
            sid,
            "same spawn after UI detaches"
        );
        if auto_lane {
            assert_eq!(target("new-dispatch-nonce").await.unwrap(), sid);
        }
        assert_eq!(
            requests.lock().unwrap().len(),
            startup_count,
            "no replayed startup request"
        );
        let runtime = provider.fork();
        runtime.set_reasoning_effort("medium").unwrap();
        runtime.set_speed_mode(SpeedMode::Standard).unwrap();
        let registry = Registry::new(runtime.clone()).await;
        let mut resumed = Agent::new_with_session(runtime.clone(), registry, saved, None);
        runtime.set_reasoning_effort("medium").unwrap();
        assert!(
            resumed
                .run_once_capture("Unapproved effort")
                .await
                .unwrap_err()
                .to_string()
                .contains("matching owner approval")
        );
        runtime.set_reasoning_effort("high").unwrap();
        assert!(
            resumed
                .run_once_capture("Approved continuation")
                .await
                .unwrap()
                .contains("fake response")
        );
        assert_eq!(requests.lock().unwrap().len(), startup_count + 1);
        assert_eq!(requests.lock().unwrap().last(), Some(&expected));
        let mut observed = startup_count + 1;
        if speed.is_some() && !auto_lane {
            let sibling = spawn("standard-sibling", None, "low", None).await.unwrap();
            wait_for_worker_requests(&requests, observed + 1, &sessions, &sibling).await;
            observed += 1;
            assert_eq!(
                requests.lock().unwrap().last(),
                Some(&(model.into(), "low".into(), SpeedMode::Standard))
            );
            assert_eq!(
                crate::session::Session::load(&sibling)
                    .unwrap()
                    .speed_state()
                    .worker
                    .unwrap()
                    .effective,
                SpeedMode::Standard
            );
            assert_eq!(runtime.speed_mode(), SpeedMode::Fast);

            // A model fallback switches through Agent::set_model, which must
            // drop the route-scoped speed before the next provider request.
            resumed.set_model("fallback-worker").unwrap();
            resumed
                .run_once_capture("Continue on fallback")
                .await
                .unwrap();
            observed += 1;
            assert_eq!(
                requests.lock().unwrap().last().unwrap().2,
                SpeedMode::Standard
            );
            resumed.set_model(model).unwrap();
            assert_eq!(runtime.speed_mode(), SpeedMode::Standard);
            assert!(resumed.set_speed_mode(SpeedMode::Fast).is_err());
            assert_eq!(requests.lock().unwrap().len(), observed);

            provider.set_model("unsupported-speed").unwrap();
            let unsupported = spawn("unsupported-speed", None, "low", Some(SpeedMode::Fast))
                .await
                .unwrap();
            wait_for_worker_requests(&requests, observed + 1, &sessions, &unsupported).await;
            observed += 1;
            let status = crate::session::Session::load(&unsupported)
                .unwrap()
                .speed_state()
                .worker
                .unwrap();
            assert_eq!(status.requested, SpeedMode::Fast);
            assert_eq!(status.effective, SpeedMode::Standard);
            assert!(status.reason.unwrap().contains("not available"));
            assert_eq!(
                requests.lock().unwrap().last(),
                Some(&(
                    "unsupported-speed".into(),
                    "low".into(),
                    SpeedMode::Standard
                ))
            );
        }
        std::fs::write(
            home.path().join("config.toml"),
            "[agents]\nspawn_allowed_models = [\"gpt-5.4\"]\n",
        )
        .unwrap();
        crate::config::invalidate_config_cache();
        let denied = resumed
            .run_once_capture("Route removed from allowlist")
            .await
            .unwrap_err();
        assert!(
            denied.to_string().contains("spawn_allowed_models"),
            "{denied:#}"
        );
        assert_eq!(requests.lock().unwrap().len(), observed);
    }
    if let Some(previous) = previous {
        crate::env::set_var("JCODE_HOME", previous);
    } else {
        crate::env::remove_var("JCODE_HOME");
    }
    crate::config::invalidate_config_cache();
}

async fn wait_for_worker_requests(
    requests: &FakeRequests,
    count: usize,
    sessions: &super::super::SessionAgents,
    worker: &str,
) {
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        while requests.lock().unwrap().len() < count {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let agent = sessions.get(worker).await.unwrap();
        drop(agent.lock().await);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn federation_budget_refuses_local_spawn_from_a_bound_seat() {
    let _env = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let previous = jcode_env::var_os("JCODE_HOME");
    crate::env::set_var("JCODE_HOME", home.path());
    let coordinator = "session_bound_spawn_test";
    crate::server::harness_listener::federation::register_bound_session(home.path(), coordinator);
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::new(),
    ));
    let provider: Arc<dyn Provider> = Arc::new(RoutingProvider::new("mock"));
    let (parent, _receiver) = member(coordinator, Some("swarm"), "coordinator");
    let state = crate::server::SwarmState::new(
        HashMap::from([(coordinator.into(), parent)]),
        HashMap::from([("swarm".into(), HashSet::from([coordinator.into()]))]),
        HashMap::new(),
        HashMap::new(),
    );
    let pool = Arc::new(crate::mcp::SharedMcpPool::new(Default::default()));
    let result = super::spawn_swarm_agent(
        coordinator,
        "swarm",
        None,
        Some(home.path().to_string_lossy().into_owned()),
        None,
        None,
        Some(crate::config::SwarmSpawnMode::Headless),
        None,
        None,
        None,
        None,
        None,
        None,
        "bound-seat-spawn-test",
        &sessions,
        &Arc::new(RwLock::new(String::new())),
        &provider,
        &state.members,
        &state.swarms_by_id,
        &state.coordinators,
        &state.plans,
        &Arc::new(RwLock::new(VecDeque::new())),
        &Arc::new(AtomicU64::new(0)),
        &broadcast::channel(16).0,
        &pool,
        &Arc::new(RwLock::new(HashMap::new())),
        &Arc::new(RwLock::new(HashMap::new())),
    )
    .await;
    if let Some(previous) = previous {
        crate::env::set_var("JCODE_HOME", previous);
    } else {
        crate::env::remove_var("JCODE_HOME");
    }
    let error = result.expect_err("a budget-bound seat must not spawn a local worker");
    assert!(
        error.to_string().contains("federated budget seat"),
        "{error:#}"
    );
    assert_eq!(state.members.read().await.len(), 1);
}

fn test_placement(model: &str) -> jcode_federation_types::offers::ResolvedPlacement {
    use jcode_federation_types::offers::{OfferRevision, ResolvedPlacement, RouteId, RouteSpec};
    let table: jcode_federation_types::Digest = "0".repeat(64).parse().unwrap();
    let tools: jcode_federation_types::Digest = "1".repeat(64).parse().unwrap();
    ResolvedPlacement {
        offer_revision: OfferRevision(table),
        manifest_digest: tools,
        route_id: RouteId::from_bytes([1; 16]),
        route: RouteSpec::parse(&format!("openai-compatible:{model}")).unwrap(),
        api_method: "openai-compatible:openai-compatible".into(),
        effort: Some("low".into()),
        tools: vec![],
        dropped_optional_tools: vec![],
    }
}

#[tokio::test]
async fn remote_placement_rejects_an_unenforced_context_token_limit() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let members = Arc::new(RwLock::new(HashMap::new()));
    let grant = jcode_session_types::SpawnGrant {
        limits: jcode_session_types::SpawnLimits {
            requests: Some(1),
            context_tokens: Some(1_000),
            ..Default::default()
        },
        ..Default::default()
    };
    let error = super::remote_spawn::spawn_remote_worker(
        "session_remote_context_limit",
        &members,
        super::remote_spawn::RemoteSpawn {
            placement: crate::protocol::SpawnPlacement {
                peer: "ai-core".into(),
                workspace: None,
            },
            lane_id: None,
            label: "fox".into(),
            prompt: None,
            model: Some("gpt-5.6-foreign".into()),
            effort: None,
            grant: Some(grant),
            profile: None,
            isolation: None,
        },
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("context_tokens"), "{error:#}");
}

#[tokio::test]
async fn remote_placement_rejects_a_context_token_limit_inherited_from_the_spawner() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let spawner = "session_remote_inherited_limit";
    let (mut parent, _receiver) = member(spawner, Some("swarm"), "agent");
    parent.runtime.spawn_grant = Some(jcode_session_types::SpawnGrant {
        spawn: Some(jcode_session_types::SpawnRights {
            depth: 1,
            max_agents: 2,
            profiles: vec![],
            models: vec![],
        }),
        limits: jcode_session_types::SpawnLimits {
            requests: Some(5),
            context_tokens: Some(1_000),
            ..Default::default()
        },
        ..Default::default()
    });
    let members = Arc::new(RwLock::new(HashMap::from([(spawner.to_string(), parent)])));
    let placement = test_placement("fake-model");
    let error = super::remote_spawn::admit_remote_grant(spawner, &members, None, None, &placement)
        .await
        .expect_err("a cap the executor cannot enforce must not be dropped silently");
    assert!(error.to_string().contains("context_tokens"), "{error:#}");
}

#[tokio::test]
async fn remote_admission_carries_the_default_or_explicit_runtime_cap() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let spawner = "session_remote_runtime_cap";
    let (mut parent, _receiver) = member(spawner, Some("swarm"), "agent");
    parent.runtime.spawn_grant = Some(jcode_session_types::SpawnGrant {
        spawn: Some(jcode_session_types::SpawnRights {
            depth: 1,
            max_agents: 2,
            profiles: vec![],
            models: vec![],
        }),
        limits: jcode_session_types::SpawnLimits {
            requests: Some(5),
            ..Default::default()
        },
        ..Default::default()
    });
    let members = Arc::new(RwLock::new(HashMap::from([(spawner.to_string(), parent)])));
    let placement = test_placement("fake-model");
    let admitted =
        super::remote_spawn::admit_remote_grant(spawner, &members, None, None, &placement)
            .await
            .unwrap()
            .expect("a remote placement admits a grant");
    let default_runtime = crate::config::config()
        .worker_budget()
        .initial()
        .runtime_secs;
    assert_eq!(admitted.limits.runtime_secs, default_runtime);

    let requested = jcode_session_types::SpawnGrant {
        limits: jcode_session_types::SpawnLimits {
            requests: Some(5),
            runtime_secs: Some(3),
            ..Default::default()
        },
        ..Default::default()
    };
    let admitted = super::remote_spawn::admit_remote_grant(
        spawner,
        &members,
        Some(requested),
        None,
        &placement,
    )
    .await
    .unwrap()
    .expect("a remote placement admits a grant");
    assert_eq!(admitted.limits.runtime_secs, Some(3));
}

#[tokio::test]
async fn remote_admission_budget_uses_effective_request_and_tool_caps() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let spawner = "session_remote_effective_budget";
    let (mut parent, _receiver) = member(spawner, Some("swarm"), "agent");
    parent.runtime.spawn_grant = Some(jcode_session_types::SpawnGrant {
        spawn: Some(jcode_session_types::SpawnRights {
            depth: 1,
            max_agents: 2,
            profiles: vec![],
            models: vec![],
        }),
        limits: jcode_session_types::SpawnLimits {
            requests: Some(20),
            tool_calls: Some(2),
            runtime_secs: Some(600),
            ..Default::default()
        },
        ..Default::default()
    });
    let members = Arc::new(RwLock::new(HashMap::from([(spawner.to_string(), parent)])));
    let placement = test_placement("fake-model");
    let requested = jcode_session_types::SpawnGrant {
        limits: jcode_session_types::SpawnLimits {
            requests: Some(20),
            ..Default::default()
        },
        ..Default::default()
    };
    let grant = super::remote_spawn::admit_remote_grant(
        spawner,
        &members,
        Some(requested),
        None,
        &placement,
    )
    .await
    .unwrap();
    let admitted = super::remote_spawn::admitted_from_grant(grant.as_ref());
    let budget = admitted
        .budget
        .expect("admission carries the effective envelope");
    assert_eq!(budget.requests, 20);
    assert_eq!(
        budget.tool_calls, 2,
        "the inherited tool-call ceiling is what reaches W"
    );
    assert_eq!(admitted.runtime_secs, Some(600));
}

#[test]
fn admitted_tools_intersect_effective_grant_selection() {
    let grant = jcode_session_types::SpawnGrant {
        tools: Some(vec!["read".into()]),
        exclude_tools: vec!["mcp__files__write".into()],
        ..Default::default()
    };
    let placement_tools = vec![
        "read".to_string(),
        "write".to_string(),
        "mcp__files__read".to_string(),
        "mcp__files__write".to_string(),
    ];
    assert_eq!(
        super::remote_spawn::restrict_placement_tools(&placement_tools, &grant),
        vec!["read".to_string()]
    );
}

#[tokio::test]
async fn federation_budget_allows_unbound_spawn_in_a_home_with_a_store() {
    let _env = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let previous = jcode_env::var_os("JCODE_HOME");
    crate::env::set_var("JCODE_HOME", home.path());
    let coordinator = "session_unbound_spawn_test";
    crate::server::harness_listener::federation::register_bound_session(
        home.path(),
        "someone_else",
    );
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::new(),
    ));
    let provider: Arc<dyn Provider> = Arc::new(RoutingProvider::new("mock"));
    let (parent, _receiver) = member(coordinator, Some("swarm"), "coordinator");
    let state = crate::server::SwarmState::new(
        HashMap::from([(coordinator.into(), parent)]),
        HashMap::from([("swarm".into(), HashSet::from([coordinator.into()]))]),
        HashMap::new(),
        HashMap::new(),
    );
    let pool = Arc::new(crate::mcp::SharedMcpPool::new(Default::default()));
    let result = super::spawn_swarm_agent(
        coordinator,
        "swarm",
        None,
        Some(home.path().to_string_lossy().into_owned()),
        None,
        None,
        Some(crate::config::SwarmSpawnMode::Headless),
        None,
        None,
        None,
        None,
        None,
        None,
        "unbound-seat-spawn-test",
        &sessions,
        &Arc::new(RwLock::new(String::new())),
        &provider,
        &state.members,
        &state.swarms_by_id,
        &state.coordinators,
        &state.plans,
        &Arc::new(RwLock::new(VecDeque::new())),
        &Arc::new(AtomicU64::new(0)),
        &broadcast::channel(16).0,
        &pool,
        &Arc::new(RwLock::new(HashMap::new())),
        &Arc::new(RwLock::new(HashMap::new())),
    )
    .await;
    if let Some(previous) = previous {
        crate::env::set_var("JCODE_HOME", previous);
    } else {
        crate::env::remove_var("JCODE_HOME");
    }
    let worker = result.unwrap();
    assert!(!worker.is_empty());
}

#[path = "comm_session_effort_tests.rs"]
mod effort;

async fn remote_spawn_refusal_through_tool_entry(
    request_nonce: &str,
    profile: Option<String>,
    grant: Option<jcode_session_types::SpawnGrant>,
) -> String {
    let coordinator = "session_remote_entry_coordinator";
    let (parent, _receiver) = member(coordinator, Some("swarm"), "coordinator");
    let state = crate::server::SwarmState::new(
        HashMap::from([(coordinator.into(), parent)]),
        HashMap::from([("swarm".into(), HashSet::from([coordinator.into()]))]),
        HashMap::new(),
        HashMap::from([("swarm".to_string(), coordinator.to_string())]),
    );
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::new(),
    ));
    let provider: Arc<dyn Provider> = Arc::new(MockProvider);
    let global = Arc::new(RwLock::new(String::new()));
    let history = Arc::new(RwLock::new(VecDeque::new()));
    let counter = Arc::new(AtomicU64::new(0));
    let (events, _) = broadcast::channel(16);
    let pool = Arc::new(crate::mcp::SharedMcpPool::new(Default::default()));
    let queues = Arc::new(RwLock::new(HashMap::new()));
    let clients = Arc::new(RwLock::new(HashMap::new()));
    let channel_subscriptions: super::ChannelSubscriptions = Arc::new(RwLock::new(HashMap::new()));
    let mutation = crate::server::SwarmMutationRuntime::default();
    let (client_event_tx, mut client_event_rx) = mpsc::unbounded_channel();
    super::handle_comm_spawn(
        1,
        coordinator.to_string(),
        None,
        None,
        Some(jcode_session_types::WorkerIsolation::Shared),
        Some("do the task".into()),
        Some(request_nonce.into()),
        Some(crate::config::SwarmSpawnMode::Headless),
        None,
        None,
        None,
        Some("fox".into()),
        profile,
        grant,
        Some(crate::protocol::SpawnPlacement {
            peer: "ai-core".into(),
            workspace: None,
        }),
        &client_event_tx,
        &sessions,
        &global,
        &provider,
        &state.members,
        &state.swarms_by_id,
        &state.coordinators,
        &state.plans,
        &channel_subscriptions,
        &channel_subscriptions,
        &history,
        &counter,
        &events,
        &pool,
        &queues,
        &mutation,
        &clients,
    )
    .await;
    match tokio::time::timeout(std::time::Duration::from_secs(5), client_event_rx.recv()).await {
        Ok(Some(ServerEvent::Error { message, .. })) => message,
        other => panic!("expected a remote spawn refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn remote_spawn_refuses_a_profile_through_the_tool_entry() {
    let sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let grant = jcode_session_types::SpawnGrant {
        limits: jcode_session_types::SpawnLimits {
            requests: Some(5),
            ..Default::default()
        },
        ..Default::default()
    };
    let message = remote_spawn_refusal_through_tool_entry(
        "profile-refusal",
        Some("reviewer".into()),
        Some(grant),
    )
    .await;
    assert!(sandbox.root().exists());
    assert!(
        message.contains("Remote spawn supports only numeric limits"),
        "{message}"
    );
    assert!(message.contains("profile"), "{message}");
    assert!(message.contains("modes"), "{message}");
    assert!(
        !message.contains("tools"),
        "the refusal no longer names the tool grant: {message}"
    );
}

#[tokio::test]
async fn remote_spawn_refuses_modes_through_the_tool_entry() {
    let sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let grant = jcode_session_types::SpawnGrant {
        modes: vec!["swarm".into()],
        limits: jcode_session_types::SpawnLimits {
            requests: Some(5),
            ..Default::default()
        },
        ..Default::default()
    };
    let message = remote_spawn_refusal_through_tool_entry("modes-refusal", None, Some(grant)).await;
    assert!(sandbox.root().exists());
    assert!(
        message.contains("Remote spawn supports only numeric limits"),
        "{message}"
    );
    assert!(message.contains("modes"), "{message}");
    assert!(message.contains("profile"), "{message}");
    assert!(!message.contains("tools"), "{message}");
}

#[tokio::test]
async fn remote_spawn_accepts_a_tool_grant_through_the_tool_entry() {
    let sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let grant = jcode_session_types::SpawnGrant {
        tools: Some(vec!["read".into()]),
        exclude_tools: vec!["write".into()],
        limits: jcode_session_types::SpawnLimits {
            requests: Some(5),
            ..Default::default()
        },
        ..Default::default()
    };
    let message =
        remote_spawn_refusal_through_tool_entry("tool-grant-accepted", None, Some(grant)).await;
    assert!(sandbox.root().exists());
    assert!(
        !message.contains("Remote spawn supports only numeric limits"),
        "the tool grant must pass admission: {message}"
    );
    assert!(
        !message.contains("exclude_tools"),
        "the tool grant must pass admission: {message}"
    );
}

#[tokio::test]
async fn remote_spawn_refuses_a_budget_without_requests_through_the_tool_entry() {
    let sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let tool_calls_only = jcode_session_types::SpawnGrant {
        limits: jcode_session_types::SpawnLimits {
            tool_calls: Some(20),
            ..Default::default()
        },
        ..Default::default()
    };
    let runtime_secs_only = jcode_session_types::SpawnGrant {
        limits: jcode_session_types::SpawnLimits {
            runtime_secs: Some(60),
            ..Default::default()
        },
        ..Default::default()
    };
    let first =
        remote_spawn_refusal_through_tool_entry("tool-calls-only", None, Some(tool_calls_only))
            .await;
    let second =
        remote_spawn_refusal_through_tool_entry("runtime-secs-only", None, Some(runtime_secs_only))
            .await;
    assert!(sandbox.root().exists());
    assert!(first.contains("A remote spawn needs a budget"), "{first}");
    assert!(first.contains("requests"), "{first}");
    assert_eq!(
        first, second,
        "both zero-requests budgets share one message"
    );
}

fn route(model: &str, available: bool) -> crate::provider::ModelRoute {
    crate::provider::ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: None,
        model: model.to_string(),
        provider: "p".to_string(),
        api_method: "m".to_string(),
        available,
        detail: String::new(),
        cheapness: None,
        usage: None,
        account: None,
        icon: None,
    }
}

#[path = "comm_session_tests/part1.rs"]
mod part1;
#[path = "comm_session_tests/worker_control.rs"]
mod worker_control;
