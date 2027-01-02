use super::*;
use crate::message::{Message, StreamEvent, ToolDefinition};
use crate::provider::{EventStream, ModelRoute, Provider};
use std::sync::Mutex as StdMutex;

const MODEL: &str = "gpt-6.3-astra";
const SIBLING: &str = "gpt-6.1-sol";
const CROSS_PROVIDER: &str = "claude-sonnet-5-6";

#[test]
fn usage_limits_and_router_prompts_want_failover() {
    assert!(error_wants_failover(
        "The usage limit has been reached (usage_limit_reached)"
    ));
    assert!(error_wants_failover("HTTP 429 Too Many Requests"));
    assert!(error_wants_failover(
        "403 Forbidden: Your account does not have access to this model"
    ));
    assert!(!error_wants_failover("413 context length exceeded"));
    assert!(!error_wants_failover(
        "OpenAI API error 403 Forbidden: Unable to verify model access right now. Please retry."
    ));
    let prompt = jcode_provider_core::ProviderFailoverPrompt {
        from_provider: "openai".into(),
        from_label: "OpenAI (a)".into(),
        to_provider: "openai".into(),
        to_label: "OpenAI (b)".into(),
        target_route: Some("openai-oauth@b:gpt-6.1-sol".into()),
        reason: "usage limit".into(),
        estimated_input_chars: 0,
        estimated_input_tokens: 0,
    };
    assert!(error_wants_failover(&prompt.to_error_message()));
}

#[test]
fn context_and_generic_errors_do_not_switch_accounts() {
    assert!(!error_wants_failover("context length exceeded"));
    assert!(!error_wants_failover("stream closed unexpectedly"));
}

#[test]
fn retry_identity_uses_the_catalog_method_even_for_a_model_only_spec() {
    for (provider, method, expected) in [
        ("Antigravity", "acp", Some("antigravity")),
        ("Custom", "openai-compatible:custom", Some("custom")),
        ("Claude", "api-key", Some("anthropic-api")),
        ("OpenAI", "openai-key", Some("openai-api")),
        ("Current", "current", None),
    ] {
        let selection = RouteSelection::from_model_route(&ModelRoute {
            model: "model-only".into(),
            provider: provider.into(),
            api_method: method.into(),
            available: true,
            detail: String::new(),
            cheapness: None,
            usage: None,
            account: None,
            icon: None,
            reasoning_efforts: None,
            speed_options: Vec::new(),
        });
        assert_eq!(
            target_pool_key("model-only", Some(&selection)).as_deref(),
            expected,
            "{method}"
        );
    }
}

/// Like the gateway, this relay does not write local credential cooldowns.
/// The catalog keeps offering the first login, but on a different model.
#[derive(Clone)]
struct QuotaRelay {
    provider_name: &'static str,
    selected: Arc<StdMutex<String>>,
    calls: Arc<StdMutex<Vec<usize>>>,
    routes: Vec<ModelRoute>,
    stale_prompt: bool,
    success_on: Option<usize>,
}

impl QuotaRelay {
    fn new(accounts: usize) -> anyhow::Result<Self> {
        let mut pool = crate::auth::account_pool::AccountPool::default();
        let mut routes = Vec::new();
        for index in 0..accounts {
            let label = crate::auth::codex::upsert_account_from_tokens(
                &format!("fixture-{index}"),
                &format!("fixture-oauth-{index}"),
                &format!("fixture-refresh-{index}"),
                None,
                Some(9_999_999_999_999),
            )?;
            pool.members.push(format!("openai:{label}"));
            crate::provider::populate_account_models_for_scope(
                &label,
                vec![MODEL.into(), SIBLING.into()],
            );
            routes.push(ModelRoute {
                model: if index == 0 { SIBLING } else { MODEL }.into(),
                provider: format!("OpenAI ({label})"),
                api_method: format!("openai-oauth@{label}"),
                available: true,
                detail: String::new(),
                cheapness: None,
                usage: None,
                account: None,
                icon: None,
                reasoning_efforts: None,
                speed_options: Vec::new(),
            });
        }
        pool.save()?;
        Ok(Self {
            provider_name: "serverless",
            selected: Arc::new(StdMutex::new(format!("{}:{MODEL}", routes[0].api_method))),
            calls: Arc::default(),
            routes,
            stale_prompt: false,
            success_on: None,
        })
    }

    fn agent(&self) -> Agent {
        Agent::new(Arc::new(self.clone()), crate::tool::Registry::empty())
    }
}

#[async_trait::async_trait]
impl Provider for QuotaRelay {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<EventStream> {
        let method = self.active_route_api_method().unwrap();
        let account = self
            .routes
            .iter()
            .position(|route| route.api_method == method)
            .unwrap();
        self.calls.lock().unwrap().push(account);
        if self.success_on == Some(account) {
            return Ok(Box::pin(futures::stream::iter([
                Ok(StreamEvent::TextDelta("answered".into())),
                Ok(StreamEvent::MessageEnd { stop_reason: None }),
            ])));
        }
        if self.stale_prompt && account == 1 {
            let prompt = jcode_provider_core::ProviderFailoverPrompt {
                from_provider: "openai".into(),
                from_label: self.routes[1].provider.clone(),
                to_provider: "openai".into(),
                to_label: self.routes[0].provider.clone(),
                target_route: Some(format!("{}:{MODEL}", self.routes[0].api_method)),
                reason: "usage limit".into(),
                estimated_input_chars: 0,
                estimated_input_tokens: 0,
            };
            anyhow::bail!(prompt.to_error_message());
        }
        anyhow::bail!("HTTP 429: usage_limit_reached for account {account}");
    }

    fn name(&self) -> &str {
        self.provider_name
    }
    fn owns_agent_loop(&self) -> bool {
        self.provider_name == "serverless"
    }
    fn automatic_account_failover(&self) -> bool {
        true
    }
    fn active_resolved_credential(&self) -> Option<jcode_provider_core::ResolvedCredential> {
        Some(jcode_provider_core::ResolvedCredential::Oauth)
    }
    fn active_route_api_method(&self) -> Option<String> {
        Some(self.selected.lock().unwrap().split_once(':')?.0.into())
    }
    fn oauth_account_label(&self) -> Option<String> {
        jcode_provider_core::oauth_account_label(&self.active_route_api_method()?)
            .map(str::to_owned)
    }
    fn model(&self) -> String {
        self.selected
            .lock()
            .unwrap()
            .split_once(':')
            .unwrap()
            .1
            .into()
    }
    fn set_model(&self, spec: &str) -> anyhow::Result<()> {
        let model = spec.rsplit(':').next().unwrap_or(spec);
        anyhow::ensure!(
            [MODEL, SIBLING].contains(&model),
            "fixture does not serve {model}"
        );
        let mut selected = self.selected.lock().unwrap();
        *selected = match (spec.split_once(':'), selected.split_once(':')) {
            (None, Some((method, _))) => format!("{method}:{spec}"),
            _ => spec.into(),
        };
        Ok(())
    }
    fn model_routes(&self) -> Vec<ModelRoute> {
        self.routes.clone()
    }
    fn fork(&self) -> Arc<dyn Provider> {
        let selected = self.selected.lock().unwrap().clone();
        Arc::new(Self {
            selected: Arc::new(StdMutex::new(selected)),
            ..self.clone()
        })
    }
}

#[test]
fn implicit_oauth_competes_with_enrolled_api_key_on_priority() -> anyhow::Result<()> {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new()?;
    let _on = jcode_env::EnvVarGuard::set("JCODE_SAME_PROVIDER_ACCOUNT_FAILOVER", "true");
    let mut provider = QuotaRelay::new(2)?;
    let sibling = format!("{}:{MODEL}", provider.routes[1].api_method);
    provider.routes.push(ModelRoute {
        provider: "OpenAI".into(),
        api_method: "openai-api".into(),
        ..provider.routes[1].clone()
    });
    crate::routing_availability::clear_provider_unavailable_for_account("openai-api");
    let mut pool = crate::auth::account_pool::AccountPool {
        members: vec!["openai-api".into()],
        ..Default::default()
    };
    for (priority, expected) in [(2, sibling), (0, format!("openai-api:{MODEL}"))] {
        pool.set_priority("openai-api", priority);
        pool.save()?;
        for name in ["OpenAI", "serverless"] {
            provider.provider_name = name;
            let target = pick_fresh_failover_target(
                &provider.agent(),
                "HTTP 429 Too Many Requests",
                &mut std::collections::HashSet::new(),
            )
            .expect("a healthy backup");
            assert_eq!(target.spec, expected, "{name}, API priority {priority}");
        }
    }
    Ok(())
}

#[test]
fn disabled_same_provider_skips_sibling_for_prompt_ranking_and_dispatch() -> anyhow::Result<()> {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new()?;
    let _off = jcode_env::EnvVarGuard::set("JCODE_SAME_PROVIDER_ACCOUNT_FAILOVER", "false");
    let mut provider = QuotaRelay::new(2)?;
    let sibling = format!("{}:{MODEL}", provider.routes[1].api_method);
    let prompt = jcode_provider_core::ProviderFailoverPrompt {
        from_provider: "openai".into(),
        from_label: provider.routes[0].provider.clone(),
        to_provider: "openai".into(),
        to_label: provider.routes[1].provider.clone(),
        target_route: Some(sibling.clone()),
        reason: "usage limit".into(),
        estimated_input_chars: 0,
        estimated_input_tokens: 0,
    };
    provider.routes.push(ModelRoute {
        provider: "Anthropic".into(),
        model: CROSS_PROVIDER.into(),
        api_method: "anthropic-api".into(),
        ..provider.routes[1].clone()
    });
    crate::routing_availability::clear_provider_unavailable_for_account("anthropic-api");
    let mut pool = crate::auth::account_pool::AccountPool::load();
    pool.members.push("anthropic-api".into());
    pool.save()?;
    assert!(crate::provider::MultiProvider::is_failover_route_pool_approved(&sibling));
    for name in ["OpenAI", "serverless"] {
        provider.provider_name = name;
        let mut agent = provider.agent();
        for error in ["HTTP 429 Too Many Requests", &prompt.to_error_message()] {
            let target =
                pick_fresh_failover_target(&agent, error, &mut std::collections::HashSet::new())
                    .expect("cross-provider failover is still enabled");
            assert_eq!(
                target.spec,
                format!("claude-api:{CROSS_PROVIDER}"),
                "{name}"
            );
        }
        assert!(apply_automatic_switch(&mut agent, &sibling, None).is_err());
        assert_eq!(
            agent.session_route_api_method().as_deref(),
            Some(provider.routes[0].api_method.as_str())
        );
    }
    Ok(())
}

#[tokio::test]
async fn sdk_tries_each_login_once_per_turn_even_with_a_sibling_model() -> anyhow::Result<()> {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new()?;
    let _on = jcode_env::EnvVarGuard::set("JCODE_SAME_PROVIDER_ACCOUNT_FAILOVER", "true");
    let relay = QuotaRelay::new(2)?;
    let agent = Arc::new(Mutex::new(relay.agent()));
    let (tx, _rx) = mpsc::unbounded_channel();
    let error = process_message_with_server_failover(
        agent.clone(),
        "hello",
        vec![],
        None,
        tx.clone(),
        true,
    )
    .await
    .unwrap_err();
    assert_eq!(*relay.calls.lock().unwrap(), [0, 1]);
    assert!(format!("{error:#}").contains("account 1"), "{error:#}");

    let error = process_message_with_server_failover(agent, "next", vec![], None, tx, true)
        .await
        .unwrap_err();
    assert_eq!(
        *relay.calls.lock().unwrap(),
        [0, 1, 0, 1],
        "failover lasts one turn"
    );
    assert!(format!("{error:#}").contains("account 1"), "{error:#}");
    Ok(())
}

#[tokio::test]
async fn headless_skips_stale_prompt_and_ranked_sibling_for_fresh_login() -> anyhow::Result<()> {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new()?;
    let _on = jcode_env::EnvVarGuard::set("JCODE_SAME_PROVIDER_ACCOUNT_FAILOVER", "true");
    let mut relay = QuotaRelay::new(3)?;
    relay.stale_prompt = true;
    relay.success_on = Some(2);
    assert!(
        crate::provider::MultiProvider::is_failover_route_pool_approved(
            &relay.selected.lock().unwrap()
        )
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    process_locked_message_with_server_failover(&mut relay.agent(), "work", vec![], None, tx)
        .await?;
    assert_eq!(*relay.calls.lock().unwrap(), [0, 1, 2]);
    Ok(())
}

#[tokio::test]
async fn headless_retries_at_most_three_distinct_backups() -> anyhow::Result<()> {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new()?;
    let _on = jcode_env::EnvVarGuard::set("JCODE_SAME_PROVIDER_ACCOUNT_FAILOVER", "true");
    let relay = QuotaRelay::new(5)?;
    let (tx, _rx) = mpsc::unbounded_channel();
    let error =
        process_locked_message_with_server_failover(&mut relay.agent(), "work", vec![], None, tx)
            .await
            .unwrap_err();
    assert_eq!(*relay.calls.lock().unwrap(), [0, 1, 2, 3]);
    assert!(error.to_string().contains("account 3"), "{error:#}");
    Ok(())
}
