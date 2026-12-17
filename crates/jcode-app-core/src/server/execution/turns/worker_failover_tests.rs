use super::*;
use crate::message::{ContentBlock, Message, StreamEvent, ToolDefinition};
use crate::network_retry::test_hooks::{TestNetworkHooks, with_test_network_hooks};
use crate::provider::{EventStream, Provider};
use async_trait::async_trait;
use std::sync::Mutex as StdMutex;

const POLICY: &str = "invalid_request (cyber_policy): request rejected by policy";
const QUOTA: &str = "HTTP 429 weekly usage limit reached";
const PRIMARY: &str = "gpt-6.2-sol";
const SPENT: &str = "deepseek-v4.1-flash";
const SIBLING: &str = "deepseek-v4-pro";
const HEALTHY: &str = "claude-sonnet-5-5";
const GO_ACCOUNT: &str = "opencode-go:worker-failover-spent";
const BRIEF: &str = "Act on the worker failover test brief.";
const NEXT_BRIEF: &str = "Continue on the selected model.";
const SESSION: &str = "session_worker_failover_regression";
const CURSOR: &str = "gemini-4-neon";
const STREAM_RESET: &str = "stream error received: unexpected internal error encountered";
const RESET_AFTER_TOOL: &str = "reset after native tool";

type RecordedCall = (String, Vec<Message>);

struct WorkerProvider {
    model: StdMutex<String>,
    calls: Arc<StdMutex<Vec<RecordedCall>>>,
    errors: &'static [(&'static str, &'static str)],
    saved_routes: Arc<StdMutex<Vec<crate::session::Route>>>,
}

#[async_trait]
impl Provider for WorkerProvider {
    async fn complete(
        &self,
        messages: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<EventStream> {
        let model = self.model();
        self.calls
            .lock()
            .unwrap()
            .push((model.clone(), messages.to_vec()));
        if self.errors.iter().any(|(name, _)| *name == CURSOR) {
            let saved = crate::session::Session::load(SESSION).unwrap();
            self.saved_routes.lock().unwrap().push(saved.route());
        }
        if let Some((_, error)) = self.errors.iter().find(|(name, _)| *name == model) {
            if *error == RESET_AFTER_TOOL {
                return Ok(Box::pin(futures::stream::iter([
                    Ok(StreamEvent::ToolResult {
                        tool_use_id: "already-executed".into(),
                        content: "provider ran the tool".into(),
                        is_error: false,
                    }),
                    Err(anyhow::anyhow!(STREAM_RESET)),
                ])));
            }
            if *error == STREAM_RESET {
                let next_turn = messages.iter().flat_map(|message| &message.content).any(|block| {
                    matches!(block, ContentBlock::Text { text, .. } if text.contains(NEXT_BRIEF))
                });
                if !next_turn {
                    return Ok(Box::pin(futures::stream::iter([Err(anyhow::anyhow!(
                        STREAM_RESET
                    ))])));
                }
            } else {
                anyhow::bail!("{error}");
            }
        }
        Ok(Box::pin(futures::stream::iter([
            Ok(StreamEvent::TextDelta("Acted on the brief".into())),
            Ok(StreamEvent::MessageEnd { stop_reason: None }),
        ])))
    }

    fn name(&self) -> &str {
        match self.model().as_str() {
            SPENT | SIBLING => "OpenCode Go",
            PRIMARY => "OpenAI",
            CURSOR => "Cursor",
            _ => "Claude",
        }
    }

    fn model(&self) -> String {
        self.model.lock().unwrap().clone()
    }

    fn set_model(&self, spec: &str) -> anyhow::Result<()> {
        *self.model.lock().unwrap() = spec.split_once(':').map_or(spec, |(_, model)| model).into();
        Ok(())
    }

    fn serving_api_key_account(&self) -> Option<String> {
        matches!(self.model().as_str(), SPENT | SIBLING).then(|| GO_ACCOUNT.into())
    }

    async fn complete_simple_with_usage(
        &self,
        _: &str,
        _: &str,
    ) -> anyhow::Result<(String, jcode_provider_core::SimpleCompletionUsage)> {
        Ok(("Worker failover".into(), Default::default()))
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(Self {
            model: StdMutex::new(self.model()),
            calls: self.calls.clone(),
            errors: self.errors,
            saved_routes: self.saved_routes.clone(),
        })
    }
}

struct TestHome {
    _dir: tempfile::TempDir,
    previous: Option<std::ffi::OsString>,
}

impl TestHome {
    fn new(quota_blocked: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let previous = jcode_env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", dir.path());
        if quota_blocked {
            std::fs::write(
                dir.path().join("config.toml"),
                format!(
                    "[routing]\nmode = \"auto\"\n[[routing.accounts]]\nid = \"{GO_ACCOUNT}\"\n"
                ),
            )
            .unwrap();
        }
        crate::config::Config::invalidate_cache();
        if quota_blocked {
            let account = jcode_routing_policy::AccountId::parse(GO_ACCOUNT).unwrap();
            jcode_base::routing_service::global().record_failure(&account, QUOTA);
        }
        Self {
            _dir: dir,
            previous,
        }
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        match &self.previous {
            Some(home) => crate::env::set_var("JCODE_HOME", home),
            None => crate::env::remove_var("JCODE_HOME"),
        }
        crate::config::Config::invalidate_cache();
    }
}

struct WorkerOutcome {
    result: anyhow::Result<()>,
    model: String,
    calls: Vec<(String, Vec<Message>)>,
    saved_routes: Vec<crate::session::Route>,
    events: Vec<ServerEvent>,
}

impl WorkerOutcome {
    fn requested_models(&self) -> Vec<&str> {
        self.calls.iter().map(|(model, _)| model.as_str()).collect()
    }
}

fn worker_turn(
    primary: &str,
    fallbacks: &[&str],
    errors: &'static [(&'static str, &'static str)],
    quota_blocked: bool,
) -> WorkerOutcome {
    let _guard = crate::storage::lock_test_env();
    let _home = TestHome::new(quota_blocked);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let calls = Arc::new(StdMutex::new(Vec::new()));
            let saved_routes = Arc::new(StdMutex::new(Vec::new()));
            let provider: Arc<dyn Provider> = Arc::new(WorkerProvider {
                model: StdMutex::new(primary.into()),
                calls: calls.clone(),
                errors,
                saved_routes: saved_routes.clone(),
            });
            let registry = crate::tool::Registry::new(provider.clone()).await;
            let mut session = crate::session::Session::create_with_id(SESSION.into(), None, None);
            if primary == SPENT {
                session.apply_route(crate::session::Route {
                    provider_key: Some("opencode-go".into()),
                    route_api_method: Some("openai-compatible:opencode-go".into()),
                    ..session.route()
                });
            }
            let mut agent = Agent::new_with_session(provider, registry, session, None);
            if primary == CURSOR {
                agent.set_model("cursor:gemini-4-neon").unwrap();
                agent.mark_swarm_worker().unwrap();
            }
            let lease = agent.claim_server_turn().unwrap();
            let (tx, mut events) = mpsc::unbounded_channel();
            let result = with_test_network_hooks(
                TestNetworkHooks::from_probe_sequence(vec![true]),
                process_reserved_locked_message_with_swarm_fallbacks(
                    &mut agent,
                    &lease,
                    BRIEF,
                    Vec::new(),
                    None,
                    tx.clone(),
                    &fallbacks
                        .iter()
                        .map(|fallback| (*fallback).into())
                        .collect::<Vec<_>>(),
                    &[],
                ),
            )
            .await;
            drop(lease);
            let model = agent.provider_model();
            if primary == CURSOR && result.is_ok() {
                let lease = agent.claim_server_turn().unwrap();
                process_reserved_locked_message_with_server_failover(
                    &mut agent,
                    &lease,
                    NEXT_BRIEF,
                    Vec::new(),
                    None,
                    tx,
                )
                .await
                .unwrap();
            }
            let calls = calls.lock().unwrap().clone();
            let saved_routes = saved_routes.lock().unwrap().clone();
            WorkerOutcome {
                result,
                model,
                calls,
                saved_routes,
                events: std::iter::from_fn(|| events.try_recv().ok()).collect(),
            }
        })
}

#[test]
fn a_cursor_stream_reset_never_replaces_the_chosen_worker_model() {
    let outcome = worker_turn(
        CURSOR,
        &["openai:gpt-6.2-sol"],
        &[(CURSOR, STREAM_RESET)],
        false,
    );
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    assert_eq!(outcome.model, CURSOR, "live selection after failover");
    for route in &outcome.saved_routes {
        assert_eq!(
            route.model.as_deref(),
            Some(CURSOR),
            "persisted route: {route:?}"
        );
    }
    let models = outcome.requested_models();
    assert!(models.len() >= 4, "expected a same-model retry: {models:?}");
    assert_eq!(models[0..2], [CURSOR, CURSOR]);
    assert_eq!(models[models.len() - 2..], [PRIMARY, CURSOR]);
    assert!(outcome.events.iter().any(|event| matches!(event,
        ServerEvent::ConnectionPhase { phase } if phase.contains("for this turn")
    )));
    let model_changes: Vec<_> = outcome
        .events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::ModelChanged { model, .. } => Some(model.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(model_changes, [PRIMARY, CURSOR]);
}

#[test]
fn a_cursor_reset_does_not_replay_an_uncheckpointed_native_tool_result() {
    let outcome = worker_turn(
        CURSOR,
        &["openai:gpt-6.2-sol"],
        &[(CURSOR, RESET_AFTER_TOOL)],
        false,
    );
    assert_eq!(outcome.requested_models(), [CURSOR]);
    assert_eq!(outcome.model, CURSOR);
    assert!(
        outcome
            .result
            .unwrap_err()
            .is::<crate::agent::UncheckpointedNativeTool>()
    );
}

#[test]
fn policy_rejection_surfaces_without_trying_a_fallback() {
    let outcome = worker_turn(
        PRIMARY,
        &["opencode-go:deepseek-v4-pro"],
        &[(PRIMARY, POLICY)],
        false,
    );
    assert_eq!(outcome.requested_models(), [PRIMARY]);
    assert_eq!(outcome.model, PRIMARY);
    assert!(format!("{:#}", outcome.result.unwrap_err()).contains(POLICY));
}

#[test]
fn fallback_does_not_request_a_quota_blocked_provider() {
    let outcome = worker_turn(
        PRIMARY,
        &["opencode-go:deepseek-v4-pro", "claude:claude-sonnet-5-5"],
        &[(PRIMARY, "provider unavailable"), (SIBLING, QUOTA)],
        true,
    );
    assert_eq!(outcome.requested_models(), [PRIMARY, HEALTHY]);
    outcome.result.unwrap();
}

#[test]
fn exhausted_fallbacks_restore_the_source_and_keep_the_first_error() {
    let outcome = worker_turn(
        PRIMARY,
        &["opencode-go:deepseek-v4-pro"],
        &[(PRIMARY, "provider unavailable"), (SIBLING, QUOTA)],
        false,
    );
    assert_eq!(outcome.requested_models(), [PRIMARY, SIBLING]);
    assert_eq!(outcome.model, PRIMARY);
    let error = format!("{:#}", outcome.result.unwrap_err());
    assert!(error.contains("provider unavailable"), "{error}");
    assert!(!error.contains(QUOTA), "{error}");
}

#[test]
fn spawn_skips_a_sibling_model_on_the_same_blocked_quota() {
    let outcome = worker_turn(
        SPENT,
        &["opencode-go:deepseek-v4-pro", "openai:gpt-6.2-sol"],
        &[(SPENT, QUOTA), (SIBLING, QUOTA)],
        true,
    );
    assert_eq!(outcome.requested_models(), [PRIMARY]);
    outcome.result.unwrap();
}

#[test]
fn failover_regression_first_request_contains_the_spawn_brief_once() {
    use crate::message::{ContentBlock, Role};

    let outcome = worker_turn(SPENT, &["openai:gpt-6.2-sol"], &[(SPENT, QUOTA)], true);
    outcome.result.unwrap();
    let (model, messages) = outcome
        .calls
        .first()
        .expect("first worker completion request");
    assert_eq!(model, PRIMARY);
    assert_eq!(
        messages
            .iter()
            .filter(|message| message.role == Role::User)
            .flat_map(|message| message.content.iter())
            .filter(
                |block| matches!(block, ContentBlock::Text { text, .. } if text.contains(BRIEF))
            )
            .count(),
        1,
        "the first provider must receive the brief exactly once"
    );
}

#[test]
fn empty_model_fallbacks_keep_the_captured_serving_model() {
    let _guard = crate::storage::lock_test_env();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let home = tempfile::tempdir().unwrap();
            let prev = jcode_env::var_os("JCODE_HOME");
            crate::env::set_var("JCODE_HOME", home.path());
            crate::config::Config::invalidate_cache();
            let governance =
                crate::server::harness_listener::federation::governance::observe_for_test;
            let reset =
                crate::server::harness_listener::federation::governance::reset_observation_for_test;
            reset();
            let provider: Arc<dyn Provider> = Arc::new(super::tests::OpusOnlyProvider);
            let registry = crate::tool::Registry::empty();
            let session = crate::session::Session::create_with_id(
                "empty_model_fallbacks_model".into(),
                None,
                None,
            );
            let mut agent = Agent::new_with_session(provider, registry, session, None);
            let session_id = agent.session_id().to_owned();
            governance(&session_id);
            let lease = agent.claim_server_turn().unwrap();
            let (tx, _rx) = mpsc::unbounded_channel();
            let (result, model) = retry_turn_with_model_fallbacks(
                &mut agent,
                &lease,
                Err(anyhow::anyhow!("HTTP 429: usage_limit_reached")),
                0,
                None,
                tx,
                WorkerFallbackPolicy {
                    fallbacks: &[],
                    allowed_models: &[],
                },
                Some("served-fallback".to_owned()),
            )
            .await;
            reset();
            if let Some(prev) = prev {
                crate::env::set_var("JCODE_HOME", prev);
            } else {
                crate::env::remove_var("JCODE_HOME");
            }
            assert!(result.is_err());
            assert_eq!(model.as_deref(), Some("served-fallback"));
        });
}
