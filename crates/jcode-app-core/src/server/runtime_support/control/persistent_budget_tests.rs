use super::*;
use jcode_provider_core::ResolvedCredential;
use std::sync::Arc;

#[derive(Clone)]
struct Astra(ResolvedCredential);

#[async_trait::async_trait]
impl crate::provider::Provider for Astra {
    async fn complete(
        &self,
        _: &[crate::message::Message],
        _: &[crate::message::ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<crate::provider::EventStream> {
        panic!("Budget controls must not start inference")
    }
    fn name(&self) -> &str {
        "OpenAI"
    }
    fn model(&self) -> String {
        "gpt-6.3-astra".into()
    }
    fn available_efforts(&self) -> Vec<&'static str> {
        vec!["max", "persistent"]
    }
    fn active_resolved_credential(&self) -> Option<ResolvedCredential> {
        Some(self.0)
    }
    fn fork(&self) -> Arc<dyn crate::provider::Provider> {
        Arc::new(self.clone())
    }
}

async fn budget(agent: &mut Agent, args: &[&str]) -> Result<jcode_harness_api::PersistentBudget> {
    let args: Vec<_> = args.iter().map(|s| s.to_string()).collect();
    let (data, _) = execute(
        agent,
        RuntimeCommand::PersistentBudget,
        &args,
        false,
        Value::Null,
    )
    .await?;
    Ok(serde_json::from_value(data)?)
}

#[tokio::test]
async fn persistent_budget_is_session_scoped_idle_only_and_durable_before_the_first_prompt() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let provider = Arc::new(Astra(ResolvedCredential::Oauth));
    let mut a = Agent::new(provider.clone(), crate::tool::Registry::empty());
    let mut b = Agent::new(provider.clone(), crate::tool::Registry::empty());
    let defaults = budget(&mut a, &[]).await.unwrap();
    assert!(defaults.supported);
    assert_eq!(defaults.minutes, 1440);
    assert_eq!(budget(&mut a, &["90"]).await.unwrap().minutes, 90);
    for args in [
        &["0"][..],
        &["1441"],
        &["-5"],
        &["2h"],
        &["1.5"],
        &["90", "30"],
    ] {
        assert!(budget(&mut a, args).await.is_err());
    }
    let id = a.session_id().to_owned();
    let active = crate::turn_cancel_registry::register_active_turn(
        &id,
        jcode_agent_runtime::InterruptSignal::new(),
    );
    assert!(budget(&mut a, &["30"]).await.is_err());
    drop(active);
    assert_eq!(budget(&mut b, &[]).await.unwrap(), defaults);
    drop(a);
    let mut resumed = Agent::new_with_session(
        provider,
        crate::tool::Registry::empty(),
        crate::session::Session::load_for_resume(&id).unwrap(),
        None,
    );
    assert_eq!(budget(&mut resumed, &[]).await.unwrap().minutes, 90);
    assert_eq!(budget(&mut resumed, &["default"]).await.unwrap(), defaults);

    let mut api = Agent::new(
        Arc::new(Astra(ResolvedCredential::ApiKey)),
        crate::tool::Registry::empty(),
    );
    assert!(!budget(&mut api, &[]).await.unwrap().supported);
    assert!(budget(&mut api, &["90"]).await.is_err());
}
