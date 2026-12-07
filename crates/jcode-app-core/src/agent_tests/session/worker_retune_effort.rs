//! A swarm retune without an effort keeps the worker's effort policy instead
//! of letting the new provider's configured default replace it.

use crate::agent::Agent;
use crate::message::{Message, ToolDefinition};
use crate::provider::{EventStream, Provider};
use crate::tool::Registry;
use anyhow::Result;
use async_trait::async_trait;
use std::sync::{Arc, Mutex};

const CLAUDE: &str = "claude-sonnet-5-5";
const OPENAI: &str = "openai:gpt-6.1-terra";

/// One provider process. Selecting the OpenAI model starts its runtime, which
/// reports its own configured default (`[provider] openai_reasoning_effort`)
/// instead of the effort the worker carried on Claude. A fork owns its effort,
/// like every provider's fork must.
struct SwitchingProvider {
    name: Mutex<&'static str>,
    model: Mutex<String>,
    effort: Mutex<Option<String>>,
    effort_changes_model: bool,
}

impl SwitchingProvider {
    fn new(effort_changes_model: bool) -> Self {
        Self {
            name: Mutex::new("Anthropic"),
            model: Mutex::new(CLAUDE.into()),
            effort: Mutex::new(None),
            effort_changes_model,
        }
    }

    fn default_effort(&self) -> String {
        if self.model().contains("gpt") {
            crate::config::config()
                .provider
                .openai_reasoning_effort
                .clone()
                .unwrap_or_else(|| "low".into())
        } else {
            "high".into()
        }
    }
}

#[async_trait]
impl Provider for SwitchingProvider {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        anyhow::bail!("a retune test must not send a provider request")
    }

    fn name(&self) -> &str {
        *self.name.lock().unwrap()
    }

    fn model(&self) -> String {
        self.model.lock().unwrap().clone()
    }

    fn set_model(&self, model: &str) -> Result<()> {
        let model = model
            .rsplit_once(':')
            .map(|(_, model)| model)
            .unwrap_or(model);
        *self.name.lock().unwrap() = if model.contains("gpt") {
            "OpenAI"
        } else {
            "Anthropic"
        };
        *self.model.lock().unwrap() = model.to_string();
        *self.effort.lock().unwrap() = None;
        Ok(())
    }

    fn reasoning_effort(&self) -> Option<String> {
        self.effort
            .lock()
            .unwrap()
            .clone()
            .or_else(|| Some(self.default_effort()))
    }

    fn set_reasoning_effort(&self, effort: &str) -> Result<()> {
        *self.effort.lock().unwrap() = Some(effort.to_string());
        if self.effort_changes_model && self.model().contains("gpt") {
            let selected = format!("{}-{effort}", self.model());
            *self.model.lock().unwrap() = selected;
        }
        Ok(())
    }

    fn available_efforts(&self) -> Vec<&'static str> {
        vec!["low", "medium", "high", "xhigh"]
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(Self {
            name: Mutex::new(*self.name.lock().unwrap()),
            model: Mutex::new(self.model()),
            effort: Mutex::new(self.effort.lock().unwrap().clone()),
            effort_changes_model: self.effort_changes_model,
        })
    }
}

struct RestoreConfig;

impl Drop for RestoreConfig {
    fn drop(&mut self) {
        crate::config::Config::invalidate_cache();
    }
}

struct Fixture {
    _sandbox: crate::auth::test_sandbox::AuthTestSandbox,
    _restore: RestoreConfig,
    agent: Agent,
}

/// A worker at `high` on Claude, with config that lets the owner retune it to
/// the OpenAI model.
fn worker_fixture(effort_changes_model: bool) -> Fixture {
    let sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    std::fs::write(
        sandbox.root().join("config.toml"),
        r#"
[agents]
swarm_model_selection = true
swarm_model_allowlist = ["openai:gpt-6.1-terra"]
spawn_allowed_models = ["openai:gpt-6.1-terra"]

[provider]
openai_reasoning_effort = "low"
"#,
    )
    .unwrap();
    crate::config::Config::invalidate_cache();
    let restore = RestoreConfig;
    assert_eq!(
        crate::config::config().agents.swarm_model_allowlist,
        vec![OPENAI.to_string()],
        "test config must load from {:?}",
        crate::config::Config::path()
    );
    assert!(crate::config::config().agents.swarm_model_selection);

    let mut agent = Agent::new(
        Arc::new(SwitchingProvider::new(effort_changes_model)),
        Registry::empty(),
    );
    agent.mark_swarm_worker().unwrap();
    agent.set_reasoning_effort("high").unwrap();
    Fixture {
        _sandbox: sandbox,
        _restore: restore,
        agent,
    }
}

/// The owner retuned the worker to an OpenAI model without naming an effort,
/// and the new runtime's own default (`low`) must not silently replace the
/// worker effort policy.
#[tokio::test]
async fn silent_retune_keeps_worker_effort_across_providers() {
    let mut fx = worker_fixture(false);
    assert_eq!(
        fx.agent.provider_reasoning_effort().as_deref(),
        Some("high")
    );

    fx.agent.apply_worker_model(OPENAI, None).unwrap();

    assert_eq!(fx.agent.provider_name(), "OpenAI");
    assert_eq!(
        fx.agent.provider_reasoning_effort().as_deref(),
        Some("high"),
        "the silent retune must keep the worker effort"
    );
    assert_eq!(fx.agent.session.reasoning_effort(), Some("high"));
}

/// Some providers' forks share effort state with the live runtime. Previewing
/// a silent retune must not change the worker before the switch is accepted.
#[tokio::test]
async fn silent_retune_preview_leaves_the_live_effort_alone() {
    let fx = worker_fixture(false);

    let expected = fx.agent.preview_swarm_retune(OPENAI, None).unwrap();

    assert_eq!(expected.as_deref(), Some("high"));
    assert_eq!(
        fx.agent.provider_reasoning_effort().as_deref(),
        Some("high"),
        "preview must not mutate the live worker"
    );
}

/// Some providers change the model when their effort changes. Preview must
/// validate the route that effort selects, not only the routed model name.
#[tokio::test]
async fn silent_retune_validates_the_model_the_effort_selects() {
    let fx = worker_fixture(true);

    let error = fx.agent.preview_swarm_retune(OPENAI, None).unwrap_err();

    assert!(
        error.to_string().contains("spawn_allowed_models"),
        "{error}"
    );
    assert_eq!(fx.agent.provider_model(), CLAUDE);
}
