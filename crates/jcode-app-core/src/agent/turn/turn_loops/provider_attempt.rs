use anyhow::Result;
use jcode_base::request_usage::RequestPrefix;

use super::{Agent, spawn_budget::WorkerBudget, streaming::StreamUsageRecorder};
use crate::{
    message::{Message, ToolDefinition},
    prompt::SplitSystemPrompt,
    server::harness_listener::federation::BudgetEffect,
};

impl Agent {
    pub(super) async fn prepare_provider_attempt(
        &mut self,
        budget: &WorkerBudget<'_>,
        messages: &[Message],
        tools: &[ToolDefinition],
        system: &SplitSystemPrompt,
    ) -> Result<Option<StreamUsageRecorder>> {
        self.enforce_worker_request()?;
        let mut recorder = StreamUsageRecorder::new(
            &self.session,
            self.provider.as_ref(),
            messages,
            tools,
            system,
        );
        if !budget
            .reserve_request(&mut self.session, recorder.estimated_prompt_tokens())
            .await?
        {
            return Ok(None);
        }
        if budget.is_federated() {
            anyhow::ensure!(
                self.provider
                    .direct_openai_compatible_route_parts()
                    .is_some_and(|(_, method, _)| method.starts_with("openai-compatible:")),
                "federated budget admission currently requires the gated OpenAI-compatible transport"
            );
            recorder.attach_permit(
                BudgetEffect::provider(self.session.id(), self.graceful_shutdown.notified())
                    .await?,
            );
        }
        if recorder.request_id().is_some() {
            let session_id = self.session.id();
            let prefix = (self.last_prefix_session.as_deref() != Some(session_id)).then(|| {
                self.last_prefix_session = Some(session_id.to_owned());
                RequestPrefix {
                    system_bytes: system.static_part.len() + system.dynamic_part.len(),
                    tools: tools.to_vec(),
                }
            });
            recorder.record_context(&self.session, prefix);
        }
        Ok(Some(recorder))
    }
}
