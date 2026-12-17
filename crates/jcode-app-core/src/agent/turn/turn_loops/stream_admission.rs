use anyhow::{Result, ensure};

use super::{super::spawn_budget::WorkerBudget, StreamUsageRecorder};
use crate::{
    provider::Provider, server::harness_listener::federation::BudgetEffect, session::Session,
};

impl StreamUsageRecorder {
    pub(in crate::agent) async fn admit_federated(
        &mut self,
        provider: &dyn Provider,
        session: &Session,
        cancelled: impl Future<Output = ()>,
    ) -> Result<()> {
        ensure!(
            provider
                .direct_openai_compatible_route_parts()
                .is_some_and(|(_, method, _)| method.starts_with("openai-compatible:")),
            "federated budget admission currently requires the gated OpenAI-compatible transport"
        );
        self.permit = Some(BudgetEffect::provider(session.id(), cancelled).await?);
        Ok(())
    }

    pub(super) async fn readmit_replay(
        &mut self,
        budget: &mut WorkerBudget<'_>,
        session: &mut Session,
        cancelled: impl Future<Output = ()>,
    ) -> Result<()> {
        self.permit = budget
            .admit_replay(session, self.estimated_prompt_tokens(), cancelled)
            .await?;
        self.record_context(session, None);
        Ok(())
    }
}
