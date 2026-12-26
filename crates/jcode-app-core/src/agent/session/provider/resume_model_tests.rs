use super::*;
use crate::message::{Message, ToolDefinition};
use crate::provider::{EventStream, ModelRoute, Provider};
use crate::tool::Registry;
use std::sync::Mutex;

#[derive(Default)]
struct ResumeProvider {
    model: Mutex<Option<String>>,
    offered: Vec<ModelRoute>,
}

#[async_trait::async_trait]
impl Provider for ResumeProvider {
    fn name(&self) -> &str {
        if self.oauth_account_label().is_some() {
            "Claude"
        } else {
            "OpenAI"
        }
    }

    fn model(&self) -> String {
        self.model
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| "gpt-6.2-sol".into())
    }

    fn model_routes(&self) -> Vec<ModelRoute> {
        self.offered.clone()
    }

    fn oauth_account_label(&self) -> Option<String> {
        self.model.lock().unwrap().as_ref().map(|_| "work".into())
    }

    fn set_model(&self, request: &str) -> anyhow::Result<()> {
        if request == "gpt-6.2-sol" {
            *self.model.lock().unwrap() = None;
            return Ok(());
        }
        let model = request.strip_prefix("claude-oauth@work:").unwrap();
        anyhow::ensure!(
            self.offered
                .iter()
                .any(|r| r.model == model && r.api_method == "claude-oauth@work"),
            "unsupported model"
        );
        *self.model.lock().unwrap() = Some(model.to_owned());
        Ok(())
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(Self::default())
    }

    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<EventStream> {
        panic!("should not send inference")
    }
}

fn resume(routes: &[(&str, &str)]) -> Agent {
    let mut session = crate::session::Session::create(None, None);
    session.apply_route(crate::session::Route {
        model: Some("claude-opus-5-5".into()),
        provider_key: Some("claude-oauth@work".into()),
        route_api_method: Some("claude-oauth@work".into()),
        provider_session_id: None,
    });
    let offered = routes
        .iter()
        .map(|(model, account)| {
            serde_json::from_value(serde_json::json!({
        "model": model, "provider": "Anthropic", "api_method": format!("claude-oauth@{account}"),
        "available": true, "detail": ""
    })).unwrap()
        })
        .collect();
    Agent::new_with_session(
        Arc::new(ResumeProvider {
            offered,
            ..Default::default()
        }),
        Registry::empty(),
        session,
        None,
    )
}

#[tokio::test]
async fn resume_upgrades_only_the_saved_family_and_account() {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let agent = resume(&[
        ("claude-opus-5-6", "work"),
        ("claude-opus-5-10", "work"),
        ("claude-opus-6-0", "personal"),
        ("claude-haiku-7-0", "work"),
    ]);
    assert_eq!(agent.provider_model(), "claude-opus-5-10");
    assert_eq!(agent.session.model(), Some("claude-opus-5-10"));
    assert_eq!(agent.session.route_api_method(), Some("claude-oauth@work"));
    agent.ensure_session_lease().unwrap();
}

#[tokio::test]
async fn unavailable_model_requires_selection_even_when_default_is_chosen() {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut agent = resume(&[("claude-opus-5-4", "work"), ("claude-opus-5-6", "personal")]);
    assert_eq!(agent.provider_model(), "claude-opus-5-5");
    assert!(
        agent
            .ensure_session_lease()
            .unwrap_err()
            .to_string()
            .starts_with("Saved model ")
    );
    agent.set_model("gpt-6.2-sol").unwrap();
    assert_eq!(agent.provider_model(), "gpt-6.2-sol");
    agent.ensure_session_lease().unwrap();
}
