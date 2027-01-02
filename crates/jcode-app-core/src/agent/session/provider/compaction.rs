use super::{Agent, Result};

impl Agent {
    pub async fn compaction_mode(&self) -> crate::config::CompactionMode {
        self.registry.compaction().read().await.mode()
    }

    pub async fn set_compaction_mode(&self, mode: crate::config::CompactionMode) -> Result<()> {
        let compaction = self.registry.compaction();
        let mut manager = compaction.write().await;
        manager.set_mode(mode);
        Ok(())
    }

    /// Compaction settings resolved for the active provider/model.
    pub async fn effective_compaction_config(&self) -> crate::config::CompactionConfig {
        let compaction = self.registry.compaction();
        let mut manager = compaction.write().await;
        manager.set_active_model(Some(self.provider.name()), Some(&self.provider.model()));
        manager.set_budget(self.provider.context_window());
        manager.effective_config().clone()
    }

    /// Resolve the current model window and live global/session ceiling.
    pub async fn effective_context_budget(&self) -> usize {
        let compaction = self.registry.compaction();
        let mut manager = compaction.write().await;
        manager.set_active_model(Some(self.provider.name()), Some(&self.provider.model()));
        manager.set_budget(self.provider.context_window());
        manager.token_budget()
    }

    /// Set this session's compaction ceiling without changing daemon config.
    pub async fn set_context_cap(&mut self, max_context_tokens: Option<usize>) -> Result<usize> {
        let cap = max_context_tokens.filter(|cap| *cap > 0);
        let compaction = self.registry.compaction();
        let mut manager = compaction.write().await;
        let previous = self.session.limits();
        self.session.apply_limits(crate::session::Limits {
            context_cap: cap,
            ..previous.clone()
        });
        if let Err(error) = self.persist_session_now() {
            self.session.apply_limits(previous);
            return Err(error);
        }
        manager.set_context_cap_override(cap);
        manager.set_active_model(Some(self.provider.name()), Some(&self.provider.model()));
        manager.set_budget(self.provider.context_window());
        Ok(manager.token_budget())
    }

    /// Set this session's reactive compaction threshold override (tokens).
    /// `None` or zero clears it. Returns the resolved reactive threshold, or
    /// `None` when compaction is not in reactive mode.
    pub async fn set_compaction_threshold(
        &mut self,
        threshold_tokens: Option<usize>,
    ) -> Result<Option<usize>> {
        let threshold = threshold_tokens.filter(|t| *t > 0);
        let compaction = self.registry.compaction();
        let mut manager = compaction.write().await;
        let previous = self.session.limits();
        self.session.apply_limits(crate::session::Limits {
            compaction_threshold: threshold,
            ..previous.clone()
        });
        if let Err(error) = self.persist_session_now() {
            self.session.apply_limits(previous);
            return Err(error);
        }
        manager.set_compaction_threshold_override(threshold);
        manager.set_active_model(Some(self.provider.name()), Some(&self.provider.model()));
        manager.set_budget(self.provider.context_window());
        Ok(manager.reactive_compaction_threshold_tokens())
    }

    pub(super) fn refresh_compaction_budget(&self) {
        let compaction = self.registry.compaction();
        match compaction.try_write() {
            Ok(mut manager) => {
                let model = self.provider.model();
                manager.set_active_model(Some(self.provider.name()), Some(&model));
                manager.set_budget(self.provider.context_window());
                let cfg = manager.effective_config().summary();
                crate::logging::info(&format!(
                    "compaction effective: provider={} model={} mode={} reactive_threshold={} reactive_threshold_tokens={} max_context_tokens={} budget={}",
                    self.provider.name(),
                    model,
                    cfg.mode,
                    cfg.reactive_threshold,
                    cfg.reactive_threshold_tokens,
                    cfg.max_context_tokens,
                    manager.token_budget()
                ));
            }
            Err(_) => crate::logging::warn(
                "Could not refresh compaction token budget after provider change: compaction manager is busy",
            ),
        }
    }

    /// The context window the server resolves for the active route.
    ///
    /// Sent to clients on `ModelChanged` so a remote panel does not have to
    /// derive it from its own inert provider, which carries no model catalog and
    /// therefore always answers the generic default.
    pub fn provider_context_window(&self) -> usize {
        self.provider.context_window()
    }

    #[cfg(test)]
    pub(crate) async fn compaction_token_budget(&self) -> usize {
        self.registry.compaction().read().await.token_budget()
    }
}
