//! A swarm retune without an effort keeps the worker's effort policy instead
//! of letting the new provider's configured default replace it.

use super::*;
use std::sync::Mutex;

const CLAUDE: &str = "claude-sonnet-5-5";
const OPENAI: &str = "openai:gpt-6.1-terra";

/// One provider process. Selecting the OpenAI model starts its runtime, which
/// reports its own configured default (`[provider] openai_reasoning_effort`)
/// instead of the effort the worker carried on Claude.
struct SwitchingProvider {
    name: Mutex<&'static str>,
    model: Mutex<String>,
    effort: Mutex<Option<String>>,
}

impl SwitchingProvider {
    fn new() -> Self {
        Self {
            name: Mutex::new("Anthropic"),
            model: Mutex::new(CLAUDE.into()),
            effort: Mutex::new(None),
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
        })
    }
}

struct RestoreConfig;

impl Drop for RestoreConfig {
    fn drop(&mut self) {
        crate::config::Config::invalidate_cache();
    }
}

/// The worker ran at `high` on Claude. The owner retuned it to an OpenAI model
/// without naming an effort, and the new runtime's own default (`low`) must not
/// silently replace the worker effort policy.
#[tokio::test]
async fn silent_retune_keeps_worker_effort_across_providers() {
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
    let _restore = RestoreConfig;
    assert_eq!(
        crate::config::config().agents.swarm_model_allowlist,
        vec![OPENAI.to_string()],
        "test config must load from {:?}",
        crate::config::Config::path()
    );
    assert!(crate::config::config().agents.swarm_model_selection);

    let provider = Arc::new(SwitchingProvider::new());
    let mut agent = Agent::new(provider, Registry::empty());
    agent.mark_swarm_worker().unwrap();
    agent.set_reasoning_effort("high").unwrap();
    assert_eq!(agent.provider_reasoning_effort().as_deref(), Some("high"));

    agent.apply_worker_model(OPENAI, None).unwrap();

    assert_eq!(agent.provider_name(), "OpenAI");
    assert_eq!(
        agent.provider_reasoning_effort().as_deref(),
        Some("high"),
        "the silent retune must keep the worker effort"
    );
    assert_eq!(agent.session.reasoning_effort(), Some("high"));
}
