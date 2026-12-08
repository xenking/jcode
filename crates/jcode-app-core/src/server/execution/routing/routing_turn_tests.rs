use super::*;
use crate::message::{ContentBlock, Message, Role as MessageRole, ToolDefinition};
use crate::provider::{EventStream, Provider, RouteSelection};
use crate::tool::Registry;
use std::sync::{Arc, Mutex};

/// Records what routing asks of the session's provider.
struct Probe {
    name: &'static str,
    selection: Mutex<Option<RouteSelection>>,
    key: Mutex<Option<Option<String>>>,
    /// Fails every model request, such as the summary of a compaction.
    broken: bool,
}

impl Probe {
    fn new(name: &'static str) -> Arc<Self> {
        Self::with(name, false)
    }

    fn with(name: &'static str, broken: bool) -> Arc<Self> {
        Arc::new(Self {
            name,
            selection: Mutex::new(None),
            key: Mutex::new(None),
            broken,
        })
    }
}

#[async_trait::async_trait]
impl Provider for Probe {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<EventStream> {
        if self.broken {
            anyhow::bail!("summary backend down");
        }
        panic!("binding an account must not send a model request")
    }

    fn name(&self) -> &str {
        self.name
    }

    fn model(&self) -> String {
        self.selection
            .lock()
            .unwrap()
            .as_ref()
            .map_or_else(|| "probe-model".into(), |selection| selection.model.clone())
    }

    fn set_route_selection(&self, selection: &RouteSelection) -> anyhow::Result<()> {
        *self.selection.lock().unwrap() = Some(selection.clone());
        Ok(())
    }

    fn set_api_key_account(&self, label: Option<&str>) -> anyhow::Result<()> {
        *self.key.lock().unwrap() = Some(label.map(str::to_string));
        Ok(())
    }

    fn serving_api_key_account(&self) -> Option<String> {
        self.key.lock().unwrap().clone().map(|label| match label {
            Some(label) => format!("opencode-go:{label}"),
            None => "opencode-go".to_string(),
        })
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Probe::with(self.name, self.broken)
    }
}

struct Home {
    _lock: std::sync::MutexGuard<'static, ()>,
    _dir: tempfile::TempDir,
    previous: Option<std::ffi::OsString>,
}

impl Home {
    fn new() -> Self {
        let lock = crate::storage::lock_test_env();
        let dir = tempfile::tempdir().unwrap();
        let previous = jcode_env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", dir.path());
        Self {
            _lock: lock,
            _dir: dir,
            previous,
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => crate::env::set_var("JCODE_HOME", value),
            None => crate::env::remove_var("JCODE_HOME"),
        }
        crate::config::Config::invalidate_cache();
    }
}

fn account(raw: &str) -> AccountId {
    AccountId::parse(raw).unwrap()
}

#[test]
fn a_routing_gate_choice_replaces_a_temporary_fallback() {
    let _home = Home::new();
    let provider = Probe::new("OpenCode Go");
    let mut agent = with_history(Agent::new(provider, Registry::empty()));
    let (events, _rx) = mpsc::unbounded_channel();
    let control = crate::server::SessionControlHandle::new(
        agent.session_id(),
        agent.soft_interrupt_queue(),
        crate::agent::InterruptSignal::new(),
        agent.graceful_shutdown_signal(),
    )
    .with_provider(agent.provider_handle());
    let mut offered = RouteSelection::from_model_route(&keyed_model_route());
    let account = account("opencode-go:gate-choice");
    offered.model = "temporary-model".into();
    agent
        .set_turn_failover(&offered.model, Some(&offered))
        .unwrap();
    assert_eq!(agent.provider_model(), "temporary-model");
    assert_eq!(
        control.provider_handle().unwrap().model(),
        "temporary-model"
    );
    assert!(agent.finish_turn_failover());
    assert_eq!(control.provider_handle().unwrap().model(), "probe-model");
    agent
        .set_turn_failover(&offered.model, Some(&offered))
        .unwrap();
    offered.model = "chosen-at-gate".into();
    apply_gate_switch(
        &mut agent,
        &routing_service::Outcome {
            account,
            reason: "chosen at the gate".into(),
            warnings: Vec::new(),
            pending: None,
            alternative: false,
        },
        &offered,
        &events,
    )
    .unwrap();
    assert!(!agent.finish_turn_failover());
    assert_eq!(agent.provider_model(), "chosen-at-gate");
    let saved = crate::session::Session::load(agent.session_id()).unwrap();
    assert_eq!(saved.model(), Some("chosen-at-gate"));
}

fn keyed_model_route() -> crate::provider::ModelRoute {
    crate::provider::ModelRoute {
        model: "probe-model".into(),
        provider: "OpenCode Go".into(),
        api_method: "openai-compatible:opencode-go".into(),
        available: true,
        detail: String::new(),
        speed_options: Vec::new(),
        reasoning_efforts: None,
        cheapness: None,
        usage: None,
        account: None,
        icon: None,
    }
}

#[test]
fn bare_api_key_routes_are_move_targets() {
    let _home = Home::new();
    for (name, bare, runtime_key, method) in [
        (
            "Claude",
            "claude",
            jcode_provider_core::RuntimeKey::AnthropicApiKey,
            "claude-api",
        ),
        (
            "OpenAI",
            "openai",
            jcode_provider_core::RuntimeKey::OpenAIApiKey,
            "openai-api",
        ),
    ] {
        let probe = Probe::new(name);
        let mut agent = Agent::new(probe.clone(), Registry::empty());
        let (tx, mut events) = mpsc::unbounded_channel();

        bind(&mut agent, &account(bare), &tx).expect("a bare API route is a move target");

        let selection = probe.selection.lock().unwrap().clone().unwrap();
        assert_eq!(selection.runtime_key, runtime_key, "{bare}");
        assert_eq!(selection.api_method, method, "{bare}");
        assert_eq!(selection.model, "probe-model", "the model is kept");
        assert!(
            matches!(events.try_recv(), Ok(ServerEvent::ModelChanged { .. })),
            "the move is announced like an account switch"
        );
    }
}

#[test]
fn a_bare_api_route_of_another_provider_is_refused() {
    let _home = Home::new();
    let probe = Probe::new("OpenAI");
    let mut agent = Agent::new(probe.clone(), Registry::empty());
    let (tx, _events) = mpsc::unbounded_channel();
    assert!(bind(&mut agent, &account("claude"), &tx).is_err());
    assert!(probe.selection.lock().unwrap().is_none());
}

#[test]
fn a_labelled_key_binds_to_the_session_and_leaves_the_global_key_alone() {
    let _home = Home::new();
    // The first labelled key of a provider becomes the global active one.
    crate::auth::save_labelled_api_key("opencode-go", "first", "sk-first").unwrap();
    crate::auth::save_labelled_api_key("opencode-go", "second", "sk-second").unwrap();
    let probe = Probe::new("OpenCode Go");
    let mut agent = Agent::new(probe.clone(), Registry::empty());
    let (tx, _events) = mpsc::unbounded_channel();

    bind(&mut agent, &account("opencode-go:second"), &tx).unwrap();

    assert_eq!(*probe.key.lock().unwrap(), Some(Some("second".into())));
    assert_eq!(
        crate::auth::active_api_key_account("opencode-go")
            .unwrap()
            .to_string(),
        "opencode-go:first",
        "binding a session must not rewrite the global active key"
    );
}

/// A session on `opencode-go:first` that routing moves to `second` after a
/// compaction that cannot succeed. Returns the decision event routing sent.
async fn forced_move_with_failing_compaction(context_chars: usize) -> (Arc<Probe>, ServerEvent) {
    crate::auth::save_labelled_api_key("opencode-go", "first", "sk-first").unwrap();
    crate::auth::save_labelled_api_key("opencode-go", "second", "sk-second").unwrap();
    let probe = Probe::with("OpenCode Go", true);
    let mut agent = Agent::new(probe.clone(), Registry::empty());
    for _ in 0..4 {
        agent.add_message(
            MessageRole::User,
            vec![ContentBlock::Text {
                text: "x".repeat(context_chars),
                cache_control: None,
            }],
        );
    }
    let (tx, mut events) = mpsc::unbounded_channel();
    let outcome = routing_service::Outcome {
        account: account("opencode-go:second"),
        reason: "opencode-go:first cannot serve, moving to opencode-go:second".into(),
        warnings: Vec::new(),
        pending: None,
        alternative: false,
    };

    apply(&mut agent, Plan::CompactThenMove(outcome), &tx)
        .await
        .unwrap();

    let decision = std::iter::from_fn(|| events.try_recv().ok())
        .find(|event| matches!(event, ServerEvent::RoutingDecision { .. }))
        .expect("the move is reported");
    (probe, decision)
}

// A forced move never stalls on its compaction: it moves either way, and only
// a compaction that started and failed is worth a warning.
#[tokio::test]
async fn a_forced_move_proceeds_when_its_compaction_cannot_run() {
    let _home = Home::new();
    let (probe, decision) = forced_move_with_failing_compaction(10).await;

    assert_eq!(*probe.key.lock().unwrap(), Some(Some("second".into())));
    let ServerEvent::RoutingDecision { warnings, .. } = decision else {
        unreachable!()
    };
    assert!(
        warnings.is_empty(),
        "nothing to compact is no news: {warnings:?}"
    );
}

#[tokio::test]
async fn a_forced_move_warns_when_its_compaction_fails_unexpectedly() {
    let _home = Home::new();
    let (probe, decision) = forced_move_with_failing_compaction(30_000).await;

    assert_eq!(*probe.key.lock().unwrap(), Some(Some("second".into())));
    let ServerEvent::RoutingDecision { warnings, .. } = decision else {
        unreachable!()
    };
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("moved without compacting")),
        "{warnings:?}"
    );
}

/// Turns `[routing] mode = "auto"` on for these accounts (lower priority
/// number first).
fn route_auto(accounts: &[(&str, u32)]) {
    let mut config = String::from("[routing]\nmode = \"auto\"\n");
    for (id, priority) in accounts {
        config += &format!("[[routing.accounts]]\nid = \"{id}\"\npriority = {priority}\n");
    }
    let home = crate::storage::jcode_dir().unwrap();
    std::fs::write(home.join("config.toml"), config).unwrap();
    crate::config::Config::invalidate_cache();
}

fn with_history(mut agent: Agent) -> Agent {
    for _ in 0..4 {
        agent.add_message(
            MessageRole::User,
            vec![ContentBlock::Text {
                text: "hello".into(),
                cache_control: None,
            }],
        );
    }
    agent
}

/// A routed turn's decision, with every event routing sent.
async fn routed_turn(agent: &mut Agent) -> Vec<ServerEvent> {
    let (tx, mut events) = mpsc::unbounded_channel();
    before_turn(agent, &tx, 0).await.unwrap();
    std::iter::from_fn(|| events.try_recv().ok()).collect()
}

/// An OAuth provider whose process-wide active login is `global`; a session
/// bound to a saved account (`set_model("claude-oauth@a:..")`) serves that one.
struct Logins {
    global: Arc<Mutex<String>>,
    bound: Mutex<Option<String>>,
}

impl Logins {
    fn new(global: &Arc<Mutex<String>>) -> Arc<Self> {
        Arc::new(Self {
            global: global.clone(),
            bound: Mutex::new(None),
        })
    }
}

#[async_trait::async_trait]
impl Provider for Logins {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<EventStream> {
        panic!("a routing decision sends no model request")
    }

    fn name(&self) -> &str {
        "Claude"
    }

    fn model(&self) -> String {
        "probe-model".into()
    }

    fn set_model(&self, model: &str) -> anyhow::Result<()> {
        let method = model.rsplit_once(':').map_or(model, |(method, _)| method);
        if let Some(label) = jcode_provider_core::oauth_account_label(method) {
            *self.bound.lock().unwrap() = Some(label.to_string());
        }
        Ok(())
    }

    fn oauth_account_label(&self) -> Option<String> {
        self.bound.lock().unwrap().clone()
    }

    fn set_oauth_account(&self, label: Option<&str>) -> anyhow::Result<()> {
        *self.bound.lock().unwrap() = label.map(str::to_string);
        Ok(())
    }

    fn serving_oauth_account_label(&self) -> Option<String> {
        self.oauth_account_label()
            .or_else(|| Some(self.global.lock().unwrap().clone()))
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Logins::new(&self.global)
    }
}

// R5: a session that never carried an account route is served by whichever
// login is globally active. Resuming it after that login changed must not move
// it: the account it was served by is part of its route.
#[tokio::test]
async fn a_resumed_session_stays_on_the_login_that_served_it() {
    let _home = Home::new();
    route_auto(&[("claude:a", 2), ("claude:b", 1)]);
    let global = Arc::new(Mutex::new("a".to_string()));
    let mut agent = with_history(Agent::new(Logins::new(&global), Registry::empty()));
    routed_turn(&mut agent).await;
    assert_eq!(current_account(&agent), Some(account("claude:a")));
    agent
        .ensure_session_lease()
        .expect("the recorded route is runnable");
    agent.persist_session_now().unwrap();

    *global.lock().unwrap() = "b".into();
    let session = crate::session::Session::load(agent.session_id()).unwrap();
    let mut resumed =
        Agent::new_with_session(Logins::new(&global), Registry::empty(), session, None);
    routed_turn(&mut resumed).await;

    assert_eq!(current_account(&resumed), Some(account("claude:a")));
    resumed
        .ensure_session_lease()
        .expect("the resumed route is runnable");
}

/// A provider with two labelled API keys; the first is the global active one.
struct Keyed {
    bound: Mutex<Option<String>>,
}

#[async_trait::async_trait]
impl Provider for Keyed {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<EventStream> {
        panic!("a routing decision sends no model request")
    }

    fn name(&self) -> &str {
        "OpenCode Go"
    }

    fn model(&self) -> String {
        "probe-model".into()
    }

    fn model_routes(&self) -> Vec<crate::provider::ModelRoute> {
        vec![keyed_model_route()]
    }

    fn set_route_selection(&self, _: &RouteSelection) -> anyhow::Result<()> {
        Ok(())
    }

    fn direct_openai_compatible_route_parts(&self) -> Option<(String, String, String)> {
        Some((
            "opencode-go".into(),
            "openai-compatible:opencode-go".into(),
            String::new(),
        ))
    }

    fn set_api_key_account(&self, label: Option<&str>) -> anyhow::Result<()> {
        *self.bound.lock().unwrap() = label.map(str::to_string);
        Ok(())
    }

    fn serving_api_key_account(&self) -> Option<String> {
        match self.bound.lock().unwrap().clone() {
            Some(label) => Some(format!("opencode-go:{label}")),
            None => crate::auth::active_api_key_account("opencode-go")
                .map(|account| account.to_string()),
        }
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(Keyed {
            bound: Mutex::new(None),
        })
    }
}

fn keyed_agent(route: Option<&str>) -> Agent {
    let mut agent = Agent::new(
        Arc::new(Keyed {
            bound: Mutex::new(None),
        }),
        Registry::empty(),
    );
    if let Some(route) = route {
        agent
            .set_route_selection(&RouteSelection {
                model: "probe-model".into(),
                provider_label: "OpenRouter".into(),
                runtime_key: jcode_provider_core::RuntimeKey::OpenRouter,
                api_method: route.into(),
                detail: String::new(),
            })
            .unwrap();
    }
    assert_eq!(agent.session_route_api_method().as_deref(), route);
    agent
}

#[test]
fn current_account_uses_live_key_when_no_route_is_persisted() {
    let _home = Home::new();
    crate::auth::save_labelled_api_key("opencode-go", "first", "sk-first").unwrap();
    assert_eq!(
        current_account(&keyed_agent(None)),
        Some(account("opencode-go:first"))
    );
}

#[test]
fn current_account_uses_live_key_when_openrouter_is_persisted() {
    let _home = Home::new();
    crate::auth::save_labelled_api_key("opencode-go", "first", "sk-first").unwrap();
    assert_eq!(
        current_account(&keyed_agent(Some("openrouter"))),
        Some(account("opencode-go:first"))
    );
}

#[test]
fn current_account_uses_live_key_when_a_profile_route_is_persisted() {
    let _home = Home::new();
    crate::auth::save_labelled_api_key("opencode-go", "first", "sk-first").unwrap();
    assert_eq!(
        current_account(&keyed_agent(Some("openai-compatible:opencode-go"))),
        Some(account("opencode-go:first"))
    );
    assert_eq!(
        current_account(&keyed_agent(Some("openai-compatible:deepinfra"))),
        Some(account("opencode-go:first"))
    );
}

#[test]
fn current_account_without_a_key_binding_uses_the_live_profile_not_the_slot() {
    let _home = Home::new();
    let agent = keyed_agent(Some("openrouter"));
    assert!(agent.provider_handle().serving_api_key_account().is_none());
    assert_eq!(current_account(&agent), Some(account("opencode-go")));
}

#[test]
fn legacy_failover_requires_the_exact_serving_api_key_to_be_in_the_pool() {
    let _home = Home::new();
    crate::auth::save_labelled_api_key("opencode-go", "first", "sk-first").unwrap();
    let agent = keyed_agent(Some("openrouter"));
    let mut pool = crate::auth::account_pool::AccountPool::load();
    pool.members = vec!["opencode-go:other".to_owned()];
    pool.save().unwrap();
    assert!(!super::super::provider_control::automatic_failover_source_is_pool_member(&agent));
    pool.members = vec!["opencode-go:first".to_owned()];
    pool.save().unwrap();
    assert!(super::super::provider_control::automatic_failover_source_is_pool_member(&agent));
}

#[tokio::test]
async fn a_resumed_session_stays_on_the_labelled_key_that_served_it() {
    let _home = Home::new();
    crate::auth::save_labelled_api_key("opencode-go", "first", "sk-first").unwrap();
    crate::auth::save_labelled_api_key("opencode-go", "second", "sk-second").unwrap();
    route_auto(&[("opencode-go:first", 2), ("opencode-go:second", 1)]);
    let keyed = || {
        Arc::new(Keyed {
            bound: Mutex::new(None),
        })
    };
    let mut agent = with_history(Agent::new(keyed(), Registry::empty()));
    // The session was moved onto the second key, which is not the global one.
    let (tx, _events) = mpsc::unbounded_channel();
    bind(&mut agent, &account("opencode-go:second"), &tx).unwrap();
    routed_turn(&mut agent).await;
    assert_eq!(current_account(&agent), Some(account("opencode-go:second")));
    agent.persist_session_now().unwrap();

    let session = crate::session::Session::load(agent.session_id()).unwrap();
    let mut resumed = Agent::new_with_session(keyed(), Registry::empty(), session, None);
    routed_turn(&mut resumed).await;

    assert_eq!(
        current_account(&resumed),
        Some(account("opencode-go:second"))
    );
}

/// A session on the exhausted `first` key hits OpenCode Go's monthly limit
/// mid-turn. The turn must move to `second` and retry, not stop.
#[tokio::test]
async fn a_usage_limit_mid_turn_moves_the_turn_to_the_other_key() {
    let _home = Home::new();
    crate::auth::save_labelled_api_key("opencode-go", "first", "sk-first").unwrap();
    crate::auth::save_labelled_api_key("opencode-go", "second", "sk-second").unwrap();
    route_auto(&[("opencode-go:first", 2), ("opencode-go:second", 1)]);
    let mut agent = with_history(Agent::new(
        Arc::new(Keyed {
            bound: Mutex::new(None),
        }),
        Registry::empty(),
    ));
    let (tx, _events) = mpsc::unbounded_channel();
    bind(&mut agent, &account("opencode-go:first"), &tx).unwrap();
    let message = "OpenAI-compatible chat request failed\n  status: 429 Too Many Requests\n  response: {\"type\":\"error\",\"error\":{\"type\":\"GoUsageLimitError\",\"message\":\"OpenCode Go usage limit reached (monthly, resets in 15d 14h).\"}}";

    let route = on_failure(&mut agent, message, &tx).await;

    assert!(matches!(route, Some(FailureRoute::Retry)));
    assert_eq!(current_account(&agent), Some(account("opencode-go:second")));
}

/// A provider whose OpenAI-compatible transport reports the generic
/// `openrouter` route, the way the desktop's OpenCode Go session does, while
/// it still serves a labelled OpenCode Go key.
struct RoutedViaOpenRouter {
    bound: Mutex<Option<String>>,
}

#[async_trait::async_trait]
impl Provider for RoutedViaOpenRouter {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<EventStream> {
        panic!("a routing decision sends no model request")
    }

    fn name(&self) -> &str {
        "OpenRouter"
    }

    fn model(&self) -> String {
        "probe-model".into()
    }

    fn model_routes(&self) -> Vec<crate::provider::ModelRoute> {
        vec![keyed_model_route()]
    }

    fn direct_openai_compatible_route_parts(&self) -> Option<(String, String, String)> {
        Some(("OpenRouter".into(), "openrouter".into(), String::new()))
    }

    fn set_api_key_account(&self, label: Option<&str>) -> anyhow::Result<()> {
        *self.bound.lock().unwrap() = label.map(str::to_string);
        Ok(())
    }

    fn serving_api_key_account(&self) -> Option<String> {
        match self.bound.lock().unwrap().clone() {
            Some(label) => Some(format!("opencode-go:{label}")),
            None => crate::auth::active_api_key_account("opencode-go")
                .map(|account| account.to_string()),
        }
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(RoutedViaOpenRouter {
            bound: Mutex::new(None),
        })
    }
}

#[tokio::test]
async fn a_usage_limit_on_an_openrouter_routed_opencode_session_moves_to_the_other_key() {
    let _home = Home::new();
    crate::auth::save_labelled_api_key("opencode-go", "first", "sk-first").unwrap();
    crate::auth::save_labelled_api_key("opencode-go", "second", "sk-second").unwrap();
    route_auto(&[("opencode-go:first", 2), ("opencode-go:second", 1)]);
    let mut agent = with_history(Agent::new(
        Arc::new(RoutedViaOpenRouter {
            bound: Mutex::new(None),
        }),
        Registry::empty(),
    ));
    let (tx, _events) = mpsc::unbounded_channel();
    bind(&mut agent, &account("opencode-go:first"), &tx).unwrap();
    assert_eq!(current_account(&agent), Some(account("opencode-go:first")));
    let message = "OpenAI-compatible chat request failed\n  status: 429 Too Many Requests\n  response: {\"type\":\"error\",\"error\":{\"type\":\"GoUsageLimitError\",\"message\":\"OpenCode Go usage limit reached (monthly, resets in 15d 14h).\"}}";

    let route = on_failure(&mut agent, message, &tx).await;

    assert!(matches!(route, Some(FailureRoute::Retry)));
    assert_eq!(current_account(&agent), Some(account("opencode-go:second")));
}
