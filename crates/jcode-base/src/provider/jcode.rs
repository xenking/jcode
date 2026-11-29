use super::{EventStream, ModelRoute, MultiProvider, NativeToolResultSender, Provider, copilot};
use crate::message::{Message, ToolDefinition};
use anyhow::Result;
use async_trait::async_trait;
use std::sync::{Arc, RwLock};

pub struct JcodeProvider {
    inner: MultiProvider,
    selected_model: Arc<RwLock<String>>,
}

impl JcodeProvider {
    fn runtime_model_spec(model: &str) -> String {
        // Use the explicit managed-subscription route. `openrouter:` denotes
        // BYOK and deliberately rebinds the shared slot to an OpenRouter key,
        // even if the slot previously held a managed subscription runtime.
        format!("jcode:{}", model.trim())
    }

    pub fn new() -> Self {
        let configured = crate::subscription_catalog::apply_runtime_env();
        Self::apply_runtime_profile();
        let inner = MultiProvider::new_fast();
        let default_model = crate::subscription_catalog::default_model()
            .map(|model| model.id.to_string())
            .unwrap_or_default();
        if configured && !default_model.is_empty() {
            let _ = inner.set_model(&Self::runtime_model_spec(&default_model));
        }
        Self {
            inner,
            selected_model: Arc::new(RwLock::new(default_model)),
        }
    }

    fn apply_runtime_profile() {
        if let Some(default) = crate::subscription_catalog::default_model() {
            let _ = crate::provider::activation::ProviderActivation::jcode_subscription(default.id)
                .apply_env();
        }
    }

    fn ensure_runtime_mode(&self) {
        if !crate::subscription_catalog::is_runtime_mode_enabled() {
            crate::subscription_catalog::apply_runtime_env();
        }
        Self::apply_runtime_profile();
    }

    /// Models the configured base serves. The only source is live discovery
    /// through the bound runtime; a base that serves none yields no routes.
    fn served_model_routes(&self) -> Vec<ModelRoute> {
        if crate::subscription_catalog::configured_api_base().is_none() {
            return Vec::new();
        }
        // A gateway that says it serves no models offers no Jcode route, even
        // if a stale catalog would otherwise be reused.
        if crate::subscription_catalog::models_served() == Some(false) {
            return Vec::new();
        }
        self.ensure_runtime_mode();
        self.inner
            .model_routes()
            .into_iter()
            .filter(|route| route.api_method == crate::subscription_catalog::JCODE_ROUTE_API_METHOD)
            .collect()
    }
}

impl Default for JcodeProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Provider for JcodeProvider {
    async fn complete(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        system: &str,
        resume_session_id: Option<&str>,
    ) -> Result<EventStream> {
        self.ensure_runtime_mode();
        self.inner
            .complete(messages, tools, system, resume_session_id)
            .await
    }

    async fn complete_split(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        system_static: &str,
        system_dynamic: &str,
        resume_session_id: Option<&str>,
    ) -> Result<EventStream> {
        self.ensure_runtime_mode();
        self.inner
            .complete_split(
                messages,
                tools,
                system_static,
                system_dynamic,
                resume_session_id,
            )
            .await
    }

    fn name(&self) -> &str {
        crate::subscription_catalog::JCODE_PROVIDER_DISPLAY_NAME
    }

    fn model(&self) -> String {
        self.selected_model
            .read()
            .map(|model| model.clone())
            .unwrap_or_default()
    }

    fn set_model(&self, model: &str) -> Result<()> {
        let model = super::jcode_subscription_model_prefix(model).unwrap_or(model);
        if crate::subscription_catalog::configured_api_base().is_none() {
            anyhow::bail!(crate::subscription_catalog::CLOUD_NOT_CONFIGURED);
        }
        if crate::subscription_catalog::models_served() == Some(false) {
            anyhow::bail!(crate::subscription_catalog::CLOUD_SERVES_NO_MODELS);
        }
        self.ensure_runtime_mode();
        self.inner.set_model(&Self::runtime_model_spec(model))?;
        if let Ok(mut selected_model) = self.selected_model.write() {
            *selected_model = model.to_string();
        }
        Ok(())
    }

    fn available_models(&self) -> Vec<&'static str> {
        // Discovery returns owned ids; they are exposed through
        // `available_models_display` and `model_routes`.
        Vec::new()
    }

    fn available_models_display(&self) -> Vec<String> {
        self.served_model_routes()
            .into_iter()
            .map(|route| route.model)
            .collect()
    }

    fn available_models_for_switching(&self) -> Vec<String> {
        self.available_models_display()
    }

    fn available_providers_for_model(&self, model: &str) -> Vec<String> {
        self.inner.available_providers_for_model(model)
    }

    fn provider_details_for_model(&self, model: &str) -> Vec<(String, String)> {
        self.inner.provider_details_for_model(model)
    }

    fn preferred_provider(&self) -> Option<String> {
        self.inner.preferred_provider()
    }

    fn model_routes(&self) -> Vec<ModelRoute> {
        self.served_model_routes()
    }

    async fn prefetch_models(&self) -> Result<()> {
        self.ensure_runtime_mode();
        self.inner.prefetch_models().await
    }

    fn on_auth_changed(&self) {
        self.ensure_runtime_mode();
        self.inner.on_auth_changed();
        let selected_model = self.model();
        let _ = self
            .inner
            .set_model(&Self::runtime_model_spec(&selected_model));
    }

    fn auth_model_refresh_pending(&self) -> bool {
        self.inner.auth_model_refresh_pending()
    }

    fn reasoning_effort(&self) -> Option<String> {
        self.inner.reasoning_effort()
    }

    fn set_reasoning_effort(&self, effort: &str) -> Result<()> {
        self.inner.set_reasoning_effort(effort)
    }

    fn available_efforts(&self) -> Vec<&'static str> {
        self.inner.available_efforts()
    }

    fn native_compaction_mode(&self) -> Option<String> {
        self.inner.native_compaction_mode()
    }

    fn native_compaction_threshold_tokens(&self) -> Option<usize> {
        self.inner.native_compaction_threshold_tokens()
    }

    fn transport(&self) -> Option<String> {
        self.inner.transport()
    }

    fn set_transport(&self, transport: &str) -> Result<()> {
        self.inner.set_transport(transport)
    }

    fn available_transports(&self) -> Vec<&'static str> {
        self.inner.available_transports()
    }

    fn handles_tools_internally(&self) -> bool {
        self.inner.handles_tools_internally()
    }

    async fn invalidate_credentials(&self) {
        self.inner.invalidate_credentials().await;
    }

    fn set_premium_mode(&self, mode: copilot::PremiumMode) {
        self.inner.set_premium_mode(mode);
    }

    fn premium_mode(&self) -> copilot::PremiumMode {
        self.inner.premium_mode()
    }

    fn supports_compaction(&self) -> bool {
        self.inner.supports_compaction()
    }

    fn uses_jcode_compaction(&self) -> bool {
        self.inner.uses_jcode_compaction()
    }

    fn supports_explicit_native_compaction(&self) -> bool {
        self.inner.supports_explicit_native_compaction()
    }

    async fn native_compact(
        &self,
        messages: &[Message],
        existing_summary_text: Option<&str>,
        existing_openai_encrypted_content: Option<&str>,
    ) -> Result<crate::provider::NativeCompactionResult> {
        self.inner
            .native_compact(
                messages,
                existing_summary_text,
                existing_openai_encrypted_content,
            )
            .await
    }

    fn context_window(&self) -> usize {
        self.inner.context_window()
    }

    fn fork(&self) -> Arc<dyn Provider> {
        self.ensure_runtime_mode();
        let forked = Self::new();
        let selected_model = self.model();
        let _ = forked.set_model(&selected_model);
        Arc::new(forked)
    }

    fn native_result_sender(&self) -> Option<NativeToolResultSender> {
        self.inner.native_result_sender()
    }

    fn drain_startup_notices(&self) -> Vec<String> {
        self.inner.drain_startup_notices()
    }

    fn switch_active_provider_to(&self, provider: &str) -> Result<()> {
        self.ensure_runtime_mode();
        self.inner.switch_active_provider_to(provider)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jcode_provider_without_a_base_offers_no_models() {
        let _guard = crate::storage::lock_test_env();
        // An isolated JCODE_HOME keeps a credential file on the machine running
        // the tests from supplying a base.
        let temp = tempfile::tempdir().expect("temp home");
        let saved_home = std::env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", temp.path());
        crate::subscription_catalog::clear_runtime_env();
        crate::env::remove_var(crate::subscription_catalog::JCODE_API_BASE_ENV);
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");

        runtime.block_on(async {
            let provider = JcodeProvider::new();
            // No configured base means no account runtime and no model routes.
            assert!(!crate::subscription_catalog::is_runtime_mode_enabled());
            assert!(provider.available_models_display().is_empty());
            assert!(provider.model_routes().is_empty());
            assert_eq!(provider.name(), "Jcode Subscription");
            assert!(provider.model().is_empty());
        });

        crate::subscription_catalog::clear_runtime_env();
        match saved_home {
            Some(home) => crate::env::set_var("JCODE_HOME", home),
            None => crate::env::remove_var("JCODE_HOME"),
        }
    }


    #[test]
    fn jcode_models_are_pinned_to_the_managed_transport() {
        assert_eq!(
            JcodeProvider::runtime_model_spec("claude-opus-5-5"),
            "jcode:claude-opus-5-5"
        );
        assert_eq!(
            JcodeProvider::runtime_model_spec("claude-haiku-5-5"),
            "jcode:claude-haiku-5-5"
        );
        assert_eq!(
            JcodeProvider::runtime_model_spec("gpt-6.1-sol"),
            "jcode:gpt-6.1-sol"
        );
    }

}
