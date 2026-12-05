//! The `native-ui` session mode is the one switch for Express/applet authoring:
//! without it the `applet` tool and its hint cost nothing in a request.

use super::*;
use jcode_applet_types::express::TOOL_HINT;
use std::sync::Mutex;

struct Sent {
    tools: Vec<ToolDefinition>,
    /// Everything else the provider sees: system prompt and transcript.
    text: String,
}

#[derive(Clone)]
struct Capture {
    deferred: bool,
    sent: Arc<Mutex<Vec<Sent>>>,
}

#[async_trait]
impl Provider for Capture {
    async fn complete(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        system: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        self.sent.lock().unwrap().push(Sent {
            tools: tools.to_vec(),
            text: format!("{system}\n{}", serde_json::to_string(messages).unwrap()),
        });
        Ok(Box::pin(futures::stream::iter([
            Ok(StreamEvent::TextDelta("ok".into())),
            Ok(StreamEvent::MessageEnd {
                stop_reason: Some("end_turn".into()),
            }),
        ])))
    }
    fn name(&self) -> &str {
        "Anthropic"
    }
    fn supports_deferred_tools(&self) -> bool {
        self.deferred
    }
    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

struct Fixture {
    _project: tempfile::TempDir,
    capture: Capture,
    registry: Registry,
    agent: Agent,
}

impl Fixture {
    async fn new(deferred: bool) -> Self {
        let project = tempfile::tempdir().unwrap();
        let capture = Capture {
            deferred,
            sent: Arc::default(),
        };
        let provider: Arc<dyn Provider> = Arc::new(capture.clone());
        let registry = Registry::new(provider.clone()).await;
        let agent = Agent::new_with_initial_working_dir(
            provider,
            registry.clone(),
            project.path().to_str(),
        );
        Self {
            _project: project,
            capture,
            registry,
            agent,
        }
    }

    async fn ask(agent: &mut Agent) {
        agent.run_once_capture("hello").await.unwrap();
    }

    fn last_request(&self) -> Sent {
        self.capture.sent.lock().unwrap().pop().unwrap()
    }
}

fn applet(sent: &Sent) -> Option<&ToolDefinition> {
    sent.tools.iter().find(|tool| tool.name == "applet")
}

fn mentions_hint(sent: &Sent) -> bool {
    // A distinctive sentence of the hint, free of characters JSON would escape.
    let hint = "Use native Desktop UI when a choice or editable input helps";
    assert!(TOOL_HINT.contains(hint));
    sent.text.contains(hint)
        || sent
            .tools
            .iter()
            .any(|tool| tool.description.contains(hint))
}

async fn prepare_granted_worker(fx: &mut Fixture, grant: jcode_session_types::SpawnGrant) {
    fx.agent
        .prepare_swarm_worker(
            None,
            None,
            crate::session::SwarmWorkerSetup {
                approval: None,
                speed: jcode_message_types::WorkerSpeedStatus {
                    requested: Default::default(),
                    effective: Default::default(),
                    reason: None,
                },
                speed_selection: None,
                profile: None,
                grant: Some(grant),
            },
        )
        .unwrap();
}

#[tokio::test]
async fn spawn_model_policy_denies_provider_dispatch_after_restore() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut fx = Fixture::new(false).await;
    prepare_granted_worker(
        &mut fx,
        jcode_session_types::SpawnGrant {
            model_policy: jcode_session_types::SpawnModelPolicy {
                route_allowlists: vec![vec!["different-model-from-fixture".into()]],
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    fx.agent.session = crate::session::Session::load(fx.agent.session_id()).unwrap();
    let error = fx
        .agent
        .run_once_capture("no provider call")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("outside its spawn grant"));
    assert!(fx.capture.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn spawn_grant_context_budget_refuses_before_provider_dispatch() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut fx = Fixture::new(false).await;
    prepare_granted_worker(
        &mut fx,
        jcode_session_types::SpawnGrant {
            limits: jcode_session_types::SpawnLimits {
                context_tokens: Some(1),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    assert!(
        fx.agent
            .run_once_capture("prompt")
            .await
            .unwrap_err()
            .to_string()
            .contains("limit: context")
    );
    assert!(fx.capture.sent.lock().unwrap().is_empty());
    assert_eq!(
        fx.agent.session.spawn_usage().stopped_by,
        Some(jcode_session_types::SpawnLimitKind::Context)
    );
}

#[tokio::test]
async fn spawn_grant_request_budget_notices_then_closes_and_stays_closed() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut fx = Fixture::new(false).await;
    prepare_granted_worker(
        &mut fx,
        jcode_session_types::SpawnGrant {
            limits: jcode_session_types::SpawnLimits {
                requests: Some(1),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    Fixture::ask(&mut fx.agent).await;
    assert!(!fx.last_request().text.contains("Worker budget reached"));
    Fixture::ask(&mut fx.agent).await;
    assert!(
        fx.last_request()
            .text
            .contains("Worker budget reached (limit: requests)")
    );
    Fixture::ask(&mut fx.agent).await;
    assert!(
        fx.last_request()
            .text
            .contains("Finish the current turn now (limit: requests)")
    );
    let restored = crate::session::Session::load_startup_stub(fx.agent.session_id()).unwrap();
    assert_eq!(restored.spawn_usage().requests, 3);
    assert_eq!(
        restored.spawn_usage().stopped_by,
        Some(jcode_session_types::SpawnLimitKind::Requests)
    );
    let error = fx.agent.run_once_capture("another turn").await.unwrap_err();
    assert!(error.to_string().contains("limit: requests"));
    assert!(fx.capture.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn legacy_runtime_limits_survive_worker_resume_without_a_native_ledger() {
    use jcode_session_types::{SpawnGrant, SpawnLimitKind, SpawnLimits};

    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    for (runtime_secs, stopped) in [(0, false), (600, true)] {
        let mut fx = Fixture::new(false).await;
        prepare_granted_worker(
            &mut fx,
            SpawnGrant {
                limits: SpawnLimits {
                    runtime_secs: Some(runtime_secs),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await;
        if stopped {
            fx.agent
                .session
                .stop_spawn_budget(SpawnLimitKind::Runtime)
                .unwrap();
        }
        let id = fx.agent.session_id().to_owned();
        fx.agent.restore_session(&id).unwrap();
        assert!(
            jcode_base::worker_budget::effective_limits(&id)
                .unwrap()
                .is_none()
        );
        let outcome = fx.agent.run_once_capture("resume legacy worker").await;
        assert_eq!(fx.capture.sent.lock().unwrap().len(), 0, "{outcome:?}");
        assert!(outcome.unwrap_err().to_string().contains("limit: runtime"));
    }
}

#[tokio::test]
async fn spawn_cost_budget_fails_closed_for_a_request_a_crash_left_unbooked() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut fx = Fixture::new(false).await;
    prepare_granted_worker(
        &mut fx,
        jcode_session_types::SpawnGrant {
            limits: jcode_session_types::SpawnLimits {
                cost_usd_milli: Some(1_000_000),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    // The request was reserved and sent, then the daemon died before booking it.
    fx.agent.session.reserve_spawn_request().unwrap();
    fx.agent.session = crate::session::Session::load(fx.agent.session_id()).unwrap();
    let error = fx
        .agent
        .run_once_capture("after restart")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("limit: cost"), "{error}");
    assert!(fx.capture.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn spawn_grant_rejects_a_direct_registry_call_outside_allowlist() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut fx = Fixture::new(false).await;
    prepare_granted_worker(
        &mut fx,
        jcode_session_types::SpawnGrant {
            modes: vec!["native-ui".into()],
            tools: Some(vec!["read".into()]),
            ..Default::default()
        },
    )
    .await;
    let ctx = ToolContext {
        session_id: fx.agent.session_id().to_owned(),
        message_id: "spawn-grant-test".into(),
        tool_call_id: "spawn-grant-tool-test".into(),
        working_dir: Some(fx._project.path().to_owned()),
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: crate::tool::ToolExecutionMode::Direct,
    };
    let error = fx
        .registry
        .execute(
            "functions.shell_exec",
            serde_json::json!({"command": "true"}),
            ctx,
        )
        .await
        .expect_err("the registry must reject Bash even when the caller uses an alias");
    assert!(error.to_string().contains("Tool 'bash' is not allowed"));
    Fixture::ask(&mut fx.agent).await;
    let first = fx.last_request();
    assert!(first.text.contains("Active mode: native-ui"));
    assert!(first.tools.iter().any(|tool| tool.name == "read"));
    assert!(
        !first
            .tools
            .iter()
            .any(|tool| tool.name == "bash" || tool.name == "applet")
    );
}

#[tokio::test]
async fn applet_costs_nothing_until_the_mode_is_on_and_follows_it_both_ways() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut fx = Fixture::new(false).await;

    Fixture::ask(&mut fx.agent).await;
    let off = fx.last_request();
    assert!(applet(&off).is_none(), "applet is advertised by default");
    assert!(!mentions_hint(&off));
    assert!(
        !off.text.contains("native-ui"),
        "the built-in mode must not be listed to the model by default"
    );
    assert!(off.tools.len() > 3, "the rest of the tool surface stays");

    fx.agent.mode_command("native-ui").unwrap();
    Fixture::ask(&mut fx.agent).await;
    let on = fx.last_request();
    let tool = applet(&on).expect("the mode adds the applet tool");
    assert_eq!(tool.description, TOOL_HINT);
    assert!(tool.input_schema["properties"].get("express").is_some());
    assert_eq!(on.tools.len(), off.tools.len() + 1);

    fx.agent.mode_command("off").unwrap();
    Fixture::ask(&mut fx.agent).await;
    let off_again = fx.last_request();
    assert!(applet(&off_again).is_none());
    assert_eq!(off_again.tools.len(), off.tools.len());
}

#[tokio::test]
async fn deferred_tool_providers_follow_the_mode_too() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut fx = Fixture::new(true).await;
    Fixture::ask(&mut fx.agent).await;
    assert!(applet(&fx.last_request()).is_none());
    fx.agent.mode_command("native-ui").unwrap();
    Fixture::ask(&mut fx.agent).await;
    assert!(applet(&fx.last_request()).is_some());
}

#[tokio::test]
async fn codemode_lists_applet_only_while_the_mode_is_on() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut fx = Fixture::new(false).await;
    let id = fx.agent.session_id().to_owned();
    let listed = |defs: Vec<ToolDefinition>| defs.iter().any(|tool| tool.name == "applet");
    assert!(!listed(fx.registry.definitions_for_session(&id).await));
    fx.agent.mode_command("native-ui").unwrap();
    assert!(listed(fx.registry.definitions_for_session(&id).await));
    fx.agent.mode_command("off").unwrap();
    assert!(!listed(fx.registry.definitions_for_session(&id).await));
}

#[tokio::test]
async fn resumed_sessions_and_workers_inherit_the_mode_not_a_default() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut fx = Fixture::new(false).await;
    fx.agent.mode_command("native-ui").unwrap();
    let pinned = Session::load(fx.agent.session_id()).unwrap();
    let provider: Arc<dyn Provider> = Arc::new(fx.capture.clone());

    let mut resumed =
        Agent::new_with_session(provider.clone(), fx.registry.clone(), pinned.clone(), None);
    Fixture::ask(&mut resumed).await;
    assert!(applet(&fx.last_request()).is_some(), "resume lost the mode");

    let project = fx._project.path().to_str();
    let mut worker = Agent::new_with_initial_working_dir(provider, fx.registry.clone(), project);
    Fixture::ask(&mut worker).await;
    assert!(
        applet(&fx.last_request()).is_none(),
        "a fresh worker has no mode"
    );
    worker.inherit_pinned_skill(&pinned).unwrap();
    Fixture::ask(&mut worker).await;
    assert!(
        applet(&fx.last_request()).is_some(),
        "worker did not inherit the mode"
    );
}

#[tokio::test]
async fn a_fresh_install_lists_the_mode_and_pinning_it_is_the_only_step() {
    // Empty JCODE_HOME (no skills dir) and a cwd without `.jcode`.
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let fx = Fixture::new(false).await;
    let snapshot = fx.agent.runtime_skills_snapshot();
    let mode = snapshot["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|skill| skill["name"] == "native-ui")
        .expect("native-ui is not in the skills snapshot");
    assert_eq!(mode["mode"], true);
    assert!(
        mode["description"]
            .as_str()
            .unwrap()
            .contains("interactive cards")
    );
    assert!(snapshot["pinned_skills"].as_array().unwrap().is_empty());
}
