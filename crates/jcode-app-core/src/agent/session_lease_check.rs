use super::*;

impl Agent {
    /// Refuse to run a model turn when this session moved to another machine
    /// or this in-memory copy is older than the transcript on disk.
    pub(crate) fn ensure_session_lease(&self) -> Result<()> {
        self.enforce_worker_request()?;
        if self.provider.name() == "serverless" {
            let gateway_model = self.provider_model();
            anyhow::ensure!(
                self.session
                    .model()
                    .is_none_or(|model| model == gateway_model),
                "Serverless gateway could not restore this session's saved model. The saved model and account pins were kept unchanged. Select the model again with /model before retrying. No inference request was sent."
            );
        }
        let account_route = self
            .serving_route_api_method()
            .or(self.serving_provider_key());
        if let Some(expected) = account_route.and_then(jcode_provider_core::oauth_account_label)
            && crate::session_policy::saved_account_mismatch(
                Some(expected),
                self.provider.oauth_account_label().as_deref(),
                self.provider.name() == "serverless-byok",
            )
        {
            anyhow::bail!(
                "Saved account '{}' could not be restored for this session. Select an available account using /model or /login before sending a request.",
                expected
            );
        }
        // If the requested model was rejected, even the correct account
        // might be on a different model or billing method.
        anyhow::ensure!(
            !self.unresolved_relay_route(),
            "Could not restore this serverless session's saved route locally. Select a local model with /model before sending a request."
        );
        match self.session.migration_lease_block() {
            Some(block) => Err(anyhow::anyhow!("Session is not runnable here: {block}")),
            None => Ok(()),
        }
    }

    /// True when a newer migrated transcript replaced this copy on disk.
    pub(crate) fn session_copy_is_stale(&self) -> bool {
        matches!(
            self.session.migration_lease_block(),
            Some(crate::storage::SessionLeaseBlock::StaleCopy { .. })
        )
    }

    /// True when this copy may not run turns on this machine.
    pub(crate) fn session_lease_blocked(&self) -> bool {
        self.session.migration_lease_block().is_some()
    }
}
