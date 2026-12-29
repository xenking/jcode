use super::*;
use crate::routing_availability as cooldown;

pub(crate) fn legacy_speed_mode(
    provider: &dyn crate::provider::Provider,
    tier: &str,
) -> Option<jcode_provider_core::SpeedMode> {
    use jcode_provider_core::SpeedMode;
    if !["openai", "claude", "anthropic"]
        .iter()
        .any(|name| provider.name().eq_ignore_ascii_case(name))
    {
        return None;
    }
    match tier.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "default" | "standard" | "auto" => Some(SpeedMode::Standard),
        "on" | "fast" | "priority" => Some(SpeedMode::Fast),
        "ultra" | "ultrafast" | "ultra-fast" => Some(SpeedMode::Ultrafast),
        _ => None,
    }
}

pub(crate) fn worker_effort_cap<'a>(
    agents: &'a crate::config::AgentsConfig,
    provider_key: Option<&str>,
    provider_name: &str,
    model: &str,
) -> Option<&'a String> {
    agents
        .worker_effort_caps(provider_key, provider_name, model)
        .into_iter()
        .min_by_key(|cap| jcode_provider_core::reasoning_effort_rank(cap))
}

#[path = "provider/spawn_model_policy.rs"]
pub(crate) mod spawn_model_policy;

/// Whether a worker on `provider_key`/`model` is inside the allowlist. An entry
/// `prefix:model` matches the exact model on that provider or one of its auth
/// variants (`openai` covers `openai-oauth`). An empty list is unrestricted.
pub(super) fn worker_route_allowed(allowed: &[String], provider_key: &str, model: &str) -> bool {
    if allowed.is_empty() {
        return true;
    }
    let model = model
        .split_once('@')
        .map_or(model, |(model, _)| model)
        .trim();
    let provider_key = provider_key.trim();
    allowed
        .iter()
        .any(|entry| match entry.trim().split_once(':') {
            Some((prefix, allowed_model)) => {
                allowed_model == model
                    && (provider_key == prefix
                        || provider_key
                            .strip_prefix(prefix)
                            .is_some_and(|rest| rest.starts_with('-')))
            }
            None => entry.trim() == model,
        })
        || (provider_key.is_empty()
            && allowed.iter().any(|entry| {
                entry
                    .trim()
                    .split_once(':')
                    .is_some_and(|(_, allowed_model)| allowed_model == model)
            }))
}

pub(crate) fn capped_worker_effort(
    agents: &crate::config::AgentsConfig,
    provider_key: Option<&str>,
    provider_name: &str,
    model: &str,
    requested: &str,
    available: &[&str],
) -> Result<String> {
    let capped = capped_worker_effort_by_cap(
        agents,
        provider_key,
        provider_name,
        model,
        requested,
        available,
    )?;
    let pool_key = provider_key
        .filter(|key| !key.trim().is_empty())
        .unwrap_or(provider_name)
        .to_ascii_lowercase();
    let Some(pool) = agents.swarm_pool_efforts(&pool_key, model) else {
        return Ok(capped);
    };
    let capped = crate::prompt::swarm_root_reasoning_effort(&capped).unwrap_or(&capped);
    let cap = worker_effort_cap(agents, provider_key, provider_name, model)
        .and_then(|cap| jcode_provider_core::reasoning_effort_rank(cap));
    pool_effort(pool, capped, available, cap).ok_or_else(|| {
        anyhow::anyhow!("No effort in agents.swarm_pool {pool:?} is supported by {model} within its swarm effort cap")
    })
}

/// Nearest effort the pool allows for `requested`: the request itself, else the
/// closest allowed level above it, else the closest below. Levels the model does
/// not support are skipped.
pub(crate) fn pool_effort(
    pool: &[String],
    requested: &str,
    available: &[&str],
    cap: Option<u8>,
) -> Option<String> {
    let supported = |level: &str| {
        available.is_empty() || available.iter().any(|a| a.eq_ignore_ascii_case(level))
    };
    let allowed: Vec<(u8, String)> = pool
        .iter()
        .map(|level| level.trim().to_ascii_lowercase())
        .filter(|level| supported(level))
        .filter_map(|level| jcode_provider_core::reasoning_effort_rank(&level).map(|r| (r, level)))
        .filter(|(rank, _)| cap.is_none_or(|cap| *rank <= cap))
        .collect();
    let wanted = jcode_provider_core::reasoning_effort_rank(requested)?;
    allowed
        .iter()
        .filter(|(rank, _)| *rank >= wanted)
        .min_by_key(|(rank, _)| *rank)
        .or_else(|| allowed.iter().max_by_key(|(rank, _)| *rank))
        .map(|(_, level)| level.clone())
}

fn capped_worker_effort_by_cap(
    agents: &crate::config::AgentsConfig,
    provider_key: Option<&str>,
    provider_name: &str,
    model: &str,
    requested: &str,
    available: &[&str],
) -> Result<String> {
    let cap = worker_effort_cap(agents, provider_key, provider_name, model);
    let Some(cap) = cap else {
        return Ok(requested.to_string());
    };
    let cap_rank = jcode_provider_core::reasoning_effort_rank(cap)
        .ok_or_else(|| anyhow::anyhow!("Invalid swarm effort cap {cap:?} for {model}"))?;
    let requested_rank = jcode_provider_core::reasoning_effort_rank(requested)
        .or_else(|| crate::prompt::is_swarm_mode_effort(requested).then_some(u8::MAX))
        .ok_or_else(|| anyhow::anyhow!("Invalid reasoning effort {requested:?}"))?;
    if requested_rank <= cap_rank && (available.is_empty() || available.contains(&requested)) {
        return Ok(requested.to_string());
    }
    if available.is_empty() {
        return Ok(cap.trim().to_ascii_lowercase());
    }
    let limit = cap_rank.min(requested_rank);
    available
        .iter()
        .filter_map(|level| {
            jcode_provider_core::reasoning_effort_rank(level)
                .filter(|rank| *rank <= limit)
                .map(|rank| (rank, *level))
        })
        .max_by_key(|(rank, _)| *rank)
        .map(|(_, level)| level.to_string())
        .ok_or_else(|| {
            anyhow::anyhow!("No supported effort at or below swarm cap {cap:?} for {model}")
        })
}

fn speed_rank(mode: jcode_provider_core::SpeedMode) -> u8 {
    use jcode_provider_core::SpeedMode::*;
    match mode {
        Standard => 0,
        Fast => 1,
        Ultrafast => 2,
    }
}

impl Agent {
    fn worker_speed_cap(
        provider: &dyn Provider,
        provider_key: Option<&str>,
    ) -> jcode_provider_core::SpeedMode {
        use jcode_provider_core::{AuthMode, AuthRoute, ResolvedCredential, SpeedMode};
        let agents = &crate::config::config().agents;
        let model = provider.model();
        let provider_name = provider.name().to_ascii_lowercase();
        let credential_route = std::cell::OnceCell::new();
        agents
            .worker_speed_caps(&model)
            .into_iter()
            .filter(|(prefix, _)| {
                let Some(prefix) = *prefix else {
                    return true;
                };
                if prefix == provider_name || Some(prefix) == provider_key {
                    return true;
                }
                let Some(route) = AuthRoute::parse_explicit_credential_prefix(prefix) else {
                    return false;
                };
                *credential_route.get_or_init(|| {
                    let mode = match provider.active_resolved_credential()? {
                        ResolvedCredential::Oauth => AuthMode::Oauth,
                        ResolvedCredential::ApiKey => AuthMode::ApiKey,
                    };
                    match provider_name.as_str() {
                        "openai" => Some(AuthRoute::openai(mode)),
                        "anthropic" | "claude" => Some(AuthRoute::anthropic(mode)),
                        _ => None,
                    }
                }) == Some(route)
            })
            .map(|(_, mode)| mode)
            .min_by_key(|mode| speed_rank(*mode))
            .unwrap_or(SpeedMode::Ultrafast)
    }

    pub(crate) fn cap_worker_speed(
        provider: &dyn Provider,
        provider_key: Option<&str>,
        requested: jcode_provider_core::SpeedMode,
    ) -> jcode_provider_core::SpeedMode {
        if requested == jcode_provider_core::SpeedMode::Standard {
            return requested;
        }
        let cap = Self::worker_speed_cap(provider, provider_key);
        if speed_rank(requested) > speed_rank(cap) {
            cap
        } else {
            requested
        }
    }

    pub(crate) fn worker_effort_for_provider(
        provider: &dyn Provider,
        provider_key: Option<&str>,
        requested: &str,
    ) -> Result<String> {
        let model = provider.model();
        let model = provider
            .explicit_provider_pin_for_current_model()
            .map(|pin| format!("{model}@{pin}"))
            .unwrap_or(model);
        capped_worker_effort(
            &crate::config::config().agents,
            provider_key,
            provider.name(),
            &model,
            requested,
            &provider.available_efforts(),
        )
    }

    pub(crate) fn mark_swarm_worker(&mut self) -> Result<()> {
        if self.session.is_swarm_worker() {
            return Ok(());
        }
        self.session.mark_swarm_worker();
        self.session.save_prepared()
    }

    pub(crate) fn prepare_swarm_worker(
        &mut self,
        provider_key: Option<String>,
        route_api_method: Option<String>,
        setup: crate::session::SwarmWorkerSetup,
    ) -> Result<()> {
        if provider_key.is_some() {
            self.session.apply_route(crate::session::Route {
                provider_key,
                ..self.session.route()
            });
        }
        self.session.apply_route(crate::session::Route {
            route_api_method,
            ..self.session.route()
        });
        self.session.apply_limits(crate::session::Limits {
            reasoning_effort: self.provider.reasoning_effort(),
            ..self.session.limits()
        });
        // The fresh-session constructor clears any inherited provider speed.
        // Reinstall only the selection granted for this new worker.
        self.session.enlist_swarm_worker(setup);
        self.session.pin_granted_modes()?;
        self.restore_pinned_skill();
        self.refresh_profile_tool_policy();
        if let Some(choice) = &self.session.speed_state().selection {
            self.ensure_worker_speed_allowed(choice.mode)?;
            Self::apply_speed_to_provider(self.provider.as_ref(), choice.mode)?;
        }
        self.ensure_session_speed()?;
        crate::session_effort::record_session_effort(
            self.session.id(),
            self.session.reasoning_effort(),
        );
        self.session.save_prepared()
    }

    pub(crate) fn worker_speed_status(&self) -> Option<jcode_message_types::WorkerSpeedStatus> {
        self.session.speed_state().worker
    }

    pub(crate) fn has_worker_effort_cap(&self) -> bool {
        self.session.is_swarm_worker()
            && Self::worker_effort_is_constrained(
                self.provider.as_ref(),
                self.serving_provider_key(),
                &self.provider_model(),
            )
    }

    pub(crate) fn worker_effort_is_constrained(
        provider: &dyn Provider,
        provider_key: Option<&str>,
        model: &str,
    ) -> bool {
        let agents = &crate::config::config().agents;
        worker_effort_cap(agents, provider_key, provider.name(), model).is_some()
            || agents
                .swarm_pool_efforts(
                    &provider_key
                        .unwrap_or_else(|| provider.name())
                        .to_ascii_lowercase(),
                    model,
                )
                .is_some()
    }

    fn worker_effort(&self, requested: &str) -> Result<String> {
        if !self.session.is_swarm_worker() {
            return Ok(requested.to_string());
        }
        capped_worker_effort(
            &crate::config::config().agents,
            self.serving_provider_key(),
            self.provider.name(),
            &self.provider_model(),
            requested,
            &self.provider.available_efforts(),
        )
    }

    fn ensure_worker_speed_allowed(&self, mode: jcode_provider_core::SpeedMode) -> Result<()> {
        use jcode_provider_core::SpeedMode;
        if !self.session.is_swarm_worker() || mode == SpeedMode::Standard {
            return Ok(());
        }
        anyhow::ensure!(
            Self::cap_worker_speed(self.provider.as_ref(), self.session.provider_key(), mode)
                == mode,
            "Worker speed {mode:?} exceeds the configured swarm speed cap. Select Standard."
        );
        anyhow::ensure!(
            self.session.speed_state().selection.is_some_and(|speed| {
                speed.mode == mode
                    && self.speed_selection_matches(&speed)
                    && self.session.is_worker_speed_approved(&speed)
            }),
            "Worker speed {mode:?} has no owner approval for this session and route. Select Standard or request a new worker."
        );
        Ok(())
    }

    pub(super) fn enforce_worker_effort(&self) -> Result<()> {
        if !self.session.is_swarm_worker() {
            return Ok(());
        }
        if let Some(current) = self.provider.reasoning_effort() {
            let clamped = self.worker_effort(&current)?;
            if clamped != current {
                self.provider.set_reasoning_effort(&clamped)?;
                anyhow::ensure!(
                    self.provider.reasoning_effort().as_deref() == Some(clamped.as_str()),
                    "Provider did not apply the required swarm effort {clamped}"
                );
                if self.turn_failover.is_none() {
                    crate::session_effort::record_session_effort(self.session.id(), Some(&clamped));
                }
            }
        } else {
            anyhow::ensure!(
                !self.has_worker_effort_cap(),
                "Provider did not report its effort, so the swarm effort cap cannot be enforced"
            );
        }
        Ok(())
    }

    fn clamp_worker_effort_after_model_switch(&mut self, previous: Option<String>) -> Result<()> {
        if !self.session.is_swarm_worker() {
            return Ok(());
        }
        if !self.has_worker_effort_cap() {
            return Ok(());
        }
        if let Some(requested) = previous.or_else(|| self.provider.reasoning_effort()) {
            let effort = self.worker_effort(&requested)?;
            if effort != requested
                || self.provider.reasoning_effort().as_deref() != Some(effort.as_str())
            {
                self.provider.set_reasoning_effort(&effort)?;
            }
            if self.turn_failover.is_none() {
                self.session.apply_limits(crate::session::Limits {
                    reasoning_effort: self.provider.reasoning_effort(),
                    ..self.session.limits()
                });
                crate::session_effort::record_session_effort(
                    self.session.id(),
                    self.session.reasoning_effort(),
                );
            }
        }
        Ok(())
    }
    pub fn set_premium_mode(&self, mode: crate::provider::copilot::PremiumMode) {
        self.provider.set_premium_mode(mode);
    }

    pub fn premium_mode(&self) -> crate::provider::copilot::PremiumMode {
        self.provider.premium_mode()
    }

    pub fn provider_fork(&self) -> Arc<dyn Provider> {
        self.provider.fork()
    }

    pub fn provider_handle(&self) -> Arc<dyn Provider> {
        Arc::clone(&self.provider)
    }

    pub fn available_models(&self) -> Vec<&'static str> {
        self.provider.available_models()
    }

    pub fn available_models_for_switching(&self) -> Vec<String> {
        crate::provider::model_subset::offered_switching_models(self.provider.as_ref())
    }

    pub fn available_models_display(&self) -> Vec<String> {
        crate::provider::model_subset::offered_model_names(self.provider.as_ref())
    }

    pub fn model_routes(&self) -> Vec<crate::provider::ModelRoute> {
        let mut routes =
            crate::provider::model_subset::offered_routes(self.provider.model_routes());
        crate::model_usage::enrich_routes(&mut routes);
        routes
    }

    pub(super) fn begin_model_usage_turn(&mut self, message_id: &str) {
        self.session.begin_model_usage_turn(message_id);
    }

    pub(super) fn model_usage_turn_id(&mut self) -> String {
        if let Some(id) = self.session.model_usage_turn_id() {
            return id.to_owned();
        }
        let message_id = self
            .session
            .visible_conversation_messages()
            .into_iter()
            .rev()
            .find(|message| {
                message.role == Role::User
                    && message.content.iter().any(|block| {
                        matches!(block, ContentBlock::Text { text, .. }
                    if !text.trim().is_empty() && !text.starts_with("[System reminder:"))
                            || matches!(block, ContentBlock::Image { .. })
                    })
            })
            .map(|message| message.id.clone())
            .unwrap_or_else(|| "initial".to_string());
        self.begin_model_usage_turn(&message_id);
        self.session
            .model_usage_turn_id()
            .map(str::to_owned)
            .unwrap()
    }

    pub(super) fn sync_bound_account_route(&mut self) {
        if self.turn_failover.is_some() {
            return;
        }
        let Some(label) = self.provider.oauth_account_label() else {
            return;
        };
        if self
            .session
            .route_api_method()
            .and_then(jcode_provider_core::oauth_account_label)
            .is_some_and(|selected| selected != label)
        {
            logging::warn(
                "Refusing to replace an explicit saved-account route with a different observed account",
            );
            return;
        }
        let method = match self.provider.name().to_ascii_lowercase().as_str() {
            "openai" => "openai-oauth",
            "claude" | "anthropic" => "claude-oauth",
            _ => return,
        };
        let route = format!("{method}@{label}");
        if self.session.route_api_method() == Some(route.as_str()) {
            return;
        }
        self.session.apply_route(crate::session::Route {
            model: Some(self.provider_model()),
            provider_key: Some(method.to_string()),
            route_api_method: Some(route),
            ..self.session.route()
        });
        self.persist_session_best_effort("observed saved account route");
    }

    pub(super) fn record_failed_account_route(&mut self, error: &str) {
        if crate::tool::remote_exec::reserved_worker_scope(self.session.id())
            || self.provider.owns_agent_loop()
            || crate::network_retry::hosted_turn_stop(error).is_some()
        {
            return;
        }
        self.sync_bound_account_route();
        if !jcode_provider_core::classify_failover_error_message(error)
            .should_mark_provider_unavailable()
        {
            return;
        }
        let provider = self.provider.name().to_ascii_lowercase();
        let provider = match provider.as_str() {
            "openai" => "openai",
            "claude" | "anthropic" => "claude",
            "antigravity" => "antigravity",
            "copilot" => "copilot",
            "gemini" => "gemini",
            "cursor" => "cursor",
            "bedrock" => "bedrock",
            "openrouter" => "openrouter",
            _ => return,
        };
        let label = self.provider.oauth_account_label();
        use jcode_provider_core::ResolvedCredential::{ApiKey, Oauth};
        let (key, label) = match (
            provider,
            self.provider.active_resolved_credential(),
            label.as_deref(),
        ) {
            ("openai" | "claude", Some(Oauth), Some(label)) => (provider, Some(label)),
            ("openai", Some(ApiKey), _) => ("openai-api", None),
            ("claude", Some(ApiKey), _) => ("anthropic-api", None),
            ("openai" | "claude", _, _) => return,
            (single, _, _) => (single, None),
        };
        if cooldown::provider_unavailability_detail_for_account_label(key, label).is_none() {
            cooldown::record_provider_unavailable_for_account_label(key, label, error);
        }
    }

    pub(super) fn record_model_turn_usage(&mut self, turn_id: &str) {
        if crate::tool::remote_exec::reserved_worker_scope(self.session.id()) {
            return;
        }
        self.sync_bound_account_route();
        if self.session.is_debug() {
            return;
        }
        let Some(mut route) = crate::model_usage::serving_route(
            self.provider.as_ref(),
            self.serving_route_api_method(),
        ) else {
            return;
        };
        match crate::model_usage::record_turn(turn_id, &route) {
            Ok(usage) => {
                route.usage = Some(usage);
                Bus::global().publish(BusEvent::ModelUsageUpdated(route));
            }
            Err(error) => logging::warn(&format!("Could not record model turn usage: {error}")),
        }
    }

    pub fn model_catalog_snapshot(&self) -> jcode_provider_core::ModelCatalogSnapshot {
        jcode_provider_core::ModelCatalogSnapshot::new(
            Some(self.provider_name()),
            Some(self.provider_model()),
            self.available_models_display(),
            self.model_routes(),
        )
    }

    pub fn registry(&self) -> Registry {
        self.registry.clone()
    }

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

    fn refresh_compaction_budget(&self) {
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

    pub fn provider_messages(&mut self) -> Vec<Message> {
        self.session.messages_for_provider()
    }

    /// Bind an automatic fallback to this turn without changing the saved route.
    pub(crate) fn set_turn_failover(
        &mut self,
        model: &str,
        selection: Option<&crate::provider::RouteSelection>,
    ) -> Result<()> {
        let selected = Arc::clone(
            self.turn_failover
                .as_ref()
                .map_or(&self.provider, |state| &state.selected_provider),
        );
        let candidate = selected.fork();
        anyhow::ensure!(
            !Arc::ptr_eq(&selected, &candidate),
            "Cannot isolate fallback provider"
        );
        match selection {
            Some(selection) => candidate.set_route_selection(selection)?,
            None => crate::provider::set_model_with_auth_refresh(candidate.as_ref(), model)?,
        }
        // Selecting a qualified relay route looks like a manual pin. Carry
        // the opt-in to the exact retry route without changing the saved one.
        if selected.name() == "serverless"
            && selected.automatic_account_failover()
            && let Some((method, target)) = model.split_once(':')
            && jcode_provider_core::oauth_account_label(method).is_some()
        {
            candidate.set_account_failover_for(target, method, true);
        }
        candidate.set_speed_mode(jcode_provider_core::SpeedMode::Standard)?;
        let (provider_key, route_api_method) = match selection {
            Some(selection) => (
                Some(selection.runtime_key.stable_id()),
                Some(selection.api_method.clone()),
            ),
            None => {
                let route =
                    Self::resolved_model_route(candidate.as_ref(), model, self.session.route());
                (route.provider_key, route.route_api_method)
            }
        };
        self.install_turn_provider(
            candidate,
            selected,
            provider_key,
            route_api_method,
            super::TurnProviderSession::Reset,
        )
    }

    pub(crate) fn enable_account_failover_from_phone(&mut self) -> Result<()> {
        self.ensure_session_lease()?;
        self.session
            .enable_account_failover_from_phone(self.provider.as_ref())
    }

    pub(crate) fn pinned_provider(
        &mut self,
        pin: &jcode_session_types::routing::RoutingRoutePin,
        build: impl FnOnce(&dyn crate::provider::Provider) -> Result<Arc<dyn crate::provider::Provider>>,
    ) -> Result<Arc<dyn crate::provider::Provider>> {
        let provider = if let Some(cached) = self
            .pinned_provider
            .as_ref()
            .filter(|cached| &cached.pin == pin)
        {
            Arc::clone(&cached.provider)
        } else {
            self.pinned_provider = None;
            let provider = build(self.provider.as_ref())?;
            self.pinned_provider = Some(super::PinnedProvider {
                pin: pin.clone(),
                provider: Arc::clone(&provider),
            });
            provider
        };
        if pin.scope == jcode_session_types::routing::RoutingRoutePinScope::Session {
            self.sync_pinned_settings(provider.as_ref())?;
        }
        Ok(provider)
    }

    /// Re-read session choices even for a cached fork. A pin to another
    /// credential must never inherit the selected login's premium speed.
    fn sync_pinned_settings(&self, pinned: &dyn Provider) -> Result<()> {
        use jcode_provider_core::SpeedMode;
        let selected = self.provider.as_ref();
        let api_account = selected.serving_api_key_account();
        let same_route = selected.model() == pinned.model()
            && api_account == pinned.serving_api_key_account()
            && selected.serving_oauth_account_label() == pinned.serving_oauth_account_label()
            && (api_account.is_some()
                || selected
                    .speed_route_identity()
                    .is_some_and(|id| pinned.speed_route_identity() == Some(id)));
        if !same_route {
            if pinned.speed_mode() != SpeedMode::Standard {
                Self::apply_speed_to_provider(pinned, SpeedMode::Standard)?;
            }
            return Ok(());
        }
        if let Some(effort) = self.session.reasoning_effort()
            && pinned.reasoning_effort().as_deref() != Some(effort)
        {
            pinned.set_reasoning_effort(effort)?;
            anyhow::ensure!(
                pinned.reasoning_effort().as_deref() == Some(effort)
                    && pinned.model() == selected.model(),
                "The pinned route did not apply the session reasoning effort"
            );
        }
        let mode = if let Some(choice) = self.session.speed_state().selection {
            anyhow::ensure!(
                self.speed_selection_matches(&choice)
                    && pinned.speed_route_identity().as_deref() == Some(choice.route.as_str()),
                "The saved speed belongs to a different credential route"
            );
            self.ensure_worker_speed_allowed(choice.mode)?;
            choice.mode
        } else {
            SpeedMode::Standard
        };
        if pinned.speed_mode() != mode {
            Self::apply_speed_to_provider(pinned, mode)?;
        }
        Ok(())
    }

    pub(crate) fn clear_pinned_provider(&mut self) {
        self.pinned_provider = None;
    }

    pub(crate) fn set_pinned_turn_route(
        &mut self,
        candidate: Arc<dyn crate::provider::Provider>,
        selection: &crate::provider::RouteSelection,
    ) -> Result<()> {
        anyhow::ensure!(
            self.turn_failover.is_none(),
            "A turn already has a serving override"
        );
        anyhow::ensure!(
            !Arc::ptr_eq(&self.provider, &candidate),
            "Cannot isolate pinned provider"
        );
        self.install_turn_provider(
            candidate,
            Arc::clone(&self.provider),
            Some(selection.runtime_key.stable_id()),
            Some(selection.api_method.clone()),
            super::TurnProviderSession::Restore(self.provider_session_id.clone()),
        )?;
        self.fail_fast_on_limits();
        Ok(())
    }

    fn install_turn_provider(
        &mut self,
        candidate: Arc<dyn crate::provider::Provider>,
        selected: Arc<dyn crate::provider::Provider>,
        provider_key: Option<String>,
        route_api_method: Option<String>,
        provider_session: super::TurnProviderSession,
    ) -> Result<()> {
        let previous_effort = selected.reasoning_effort();
        self.begin_setting_change();
        let previous_provider = std::mem::replace(&mut self.provider, candidate);
        let previous_state = self.turn_failover.replace(super::TurnFailover {
            selected_provider: selected,
            provider_key,
            route_api_method,
            provider_session,
        });
        if let Err(error) = self.clamp_worker_effort_after_model_switch(previous_effort) {
            self.provider = previous_provider;
            self.turn_failover = previous_state;
            return Err(error);
        }
        self.publish_serving_provider(&previous_provider);
        if self.turn_failover.as_ref().is_some_and(|state| {
            matches!(
                state.provider_session,
                super::TurnProviderSession::Restore(_)
            )
        }) {
            self.provider_session_id = None;
        } else {
            self.reset_provider_session();
        }
        crate::cache_keepalive::invalidate(self.session.id());
        self.refresh_compaction_budget();
        Ok(())
    }

    pub(crate) fn finish_turn_failover(&mut self) -> bool {
        let Some(state) = self.turn_failover.take() else {
            return false;
        };
        crate::cache_keepalive::invalidate(self.session.id());
        let fallback = std::mem::replace(&mut self.provider, state.selected_provider);
        self.turn_serving_model = Some(crate::provider_identity::model_label(fallback.as_ref()));
        self.publish_serving_provider(&fallback);
        self.retry_limits_in_place();
        match state.provider_session {
            super::TurnProviderSession::Reset => self.reset_provider_session(),
            super::TurnProviderSession::Restore(id) => self.provider_session_id = id,
        }
        self.refresh_compaction_budget();
        self.log_setting_changes("returning to the selected model for the next turn");
        true
    }
    fn publish_serving_provider(&self, previous: &Arc<dyn crate::provider::Provider>) {
        crate::server::session_manager::replace_session_provider_if_current(
            self.session.id(),
            previous,
            &self.provider,
        );
        self.publish_provider_change();
    }

    pub(super) fn observe_provider_session_id(&mut self, id: String) {
        self.provider_session_id = Some(id.clone());
        if self.turn_failover.is_none() {
            self.session.apply_route(crate::session::Route {
                provider_session_id: Some(id),
                ..self.session.route()
            });
        }
    }

    pub(crate) fn enable_account_failover(&mut self) -> Result<()> {
        self.session.enable_account_failover(self.provider.as_ref())
    }

    pub fn set_model(&mut self, model: &str) -> Result<()> {
        self.set_model_from_provider_state_event(
            model,
            crate::provider::ProviderModelSelectionSource::User,
        )
    }

    pub fn set_route_selection(
        &mut self,
        selection: &crate::provider::RouteSelection,
    ) -> Result<()> {
        self.set_route_selection_from_provider_state_event(
            selection,
            crate::provider::ProviderModelSelectionSource::User,
        )
    }

    pub(crate) fn bind_routed_account_selection(
        &mut self,
        selection: &crate::provider::RouteSelection,
    ) -> Result<()> {
        if self.turn_failover.is_none() {
            return self.set_route_selection(selection);
        }
        let previous_effort = self.provider.reasoning_effort();
        self.provider.set_route_selection(selection)?;
        if let Some(state) = self.turn_failover.as_mut() {
            state.provider_key = Some(selection.runtime_key.stable_id());
            state.route_api_method = Some(selection.api_method.clone());
        }
        self.clamp_worker_effort_after_model_switch(previous_effort)?;
        self.refresh_compaction_budget();
        Ok(())
    }

    pub(crate) fn set_hosted_automatic_failover_model(
        &mut self,
        spec: &str,
        method: &str,
    ) -> Result<()> {
        self.set_model(spec)?;
        if let Some((_, target)) = spec.split_once(':') {
            self.provider.set_account_failover_for(target, method, true);
        }
        self.session.apply_route(crate::session::Route {
            route_api_method: Some(method.to_owned()),
            ..self.session.route()
        });
        self.session
            .sync_account_failover_from(self.provider.as_ref());
        self.persist_session_best_effort("automatic hosted account switch");
        Ok(())
    }

    pub(crate) fn set_route_selection_from_auth(
        &mut self,
        selection: &crate::provider::RouteSelection,
    ) -> Result<()> {
        self.set_route_selection_from_provider_state_event(
            selection,
            crate::provider::ProviderModelSelectionSource::Auth,
        )
    }

    fn set_route_selection_from_provider_state_event(
        &mut self,
        selection: &crate::provider::RouteSelection,
        source: crate::provider::ProviderModelSelectionSource,
    ) -> Result<()> {
        self.finish_turn_failover();
        self.begin_setting_change();
        let previous_effort = self.provider.reasoning_effort();
        crate::cache_keepalive::invalidate(self.session.id());
        if matches!(source, crate::provider::ProviderModelSelectionSource::Auth) {
            self.provider.set_onboarding_route(selection)?;
        } else {
            self.provider.set_route_selection(selection)?;
        }
        if let Some(receipts) = self.mobile_receipts.get() {
            receipts.clear_model();
        }
        self.reset_speed_after_route_change()?;
        let resolved_model = self.provider.model();
        self.unavailable_model = None;
        self.session.apply_route(crate::session::Route {
            model: Some(self.provider_model()),
            provider_key: Some(selection.runtime_key.stable_id()),
            ..self.session.route()
        });
        if self.provider.name() == "serverless" && self.provider.automatic_account_failover() {
            // An implicit OAuth choice can resolve to a named vault login.
            // Keep that source and its policy together for splits and resumes.
            self.session.capture_route(self.provider.as_ref());
        } else {
            self.session.pin_route(selection.api_method.clone());
        }
        self.clamp_worker_effort_after_model_switch(previous_effort)?;
        if matches!(source, crate::provider::ProviderModelSelectionSource::Auth) {
            self.session
                .sync_account_failover_from(self.provider.as_ref());
        }
        let event = crate::provider::ProviderStateEvent::selected_model(source, resolved_model);
        self.provider_runtime_state.apply(event);
        self.refresh_compaction_budget();
        self.log_setting_changes(source_cause(source));
        self.persist_session_best_effort("route selection");
        self.publish_provider_change();
        self.log_env_snapshot("set_route_selection");
        Ok(())
    }

    pub(crate) fn set_model_from_auth(&mut self, model: &str) -> Result<()> {
        self.set_model_from_provider_state_event(
            model,
            crate::provider::ProviderModelSelectionSource::Auth,
        )
    }

    fn set_model_from_provider_state_event(
        &mut self,
        model: &str,
        source: crate::provider::ProviderModelSelectionSource,
    ) -> Result<()> {
        self.begin_setting_change();
        let previous_effort = self.provider.reasoning_effort();
        crate::cache_keepalive::invalidate(self.session.id());
        crate::provider::set_model_with_auth_refresh(self.provider.as_ref(), model)?;
        if let Some(receipts) = self.mobile_receipts.get() {
            receipts.clear_model();
        }
        self.reset_speed_after_route_change()?;
        if self.unresolved_relay_route() {
            // A successful manual choice replaces the unavailable relay pin,
            // even when the local provider does not expose an active method.
            self.session.apply_route(crate::session::Route {
                route_api_method: None,
                ..self.session.route()
            });
        }
        let resolved_model = self.provider.model();
        let route = Self::resolved_model_route(self.provider.as_ref(), model, self.session.route());
        self.unavailable_model = None;
        if self.provider.name() == "serverless" {
            self.session.apply_route(route);
            self.session
                .record_model_switch(self.provider.as_ref(), model);
        } else {
            self.session.apply_route_with_failover(route, false);
        }
        self.clamp_worker_effort_after_model_switch(previous_effort)?;
        let event = crate::provider::ProviderStateEvent::selected_model(source, resolved_model);
        self.provider_runtime_state.apply(event);
        self.refresh_compaction_budget();
        self.log_setting_changes(source_cause(source));
        self.persist_session_best_effort("model selection");
        self.publish_provider_change();
        self.log_env_snapshot("set_model");
        Ok(())
    }

    fn resolved_model_route(
        provider: &dyn crate::provider::Provider,
        requested: &str,
        previous: crate::session::Route,
    ) -> crate::session::Route {
        let provider_key = crate::provider::MultiProvider::session_provider_key_after_model_switch(
            requested,
            provider.name(),
            previous.provider_key.as_deref(),
        );
        let route_api_method = if provider.name().eq_ignore_ascii_case("antigravity") {
            Some("acp".to_owned())
        } else if let Some(method) = provider.active_route_api_method() {
            Some(method)
        } else if let Some(label) = provider.oauth_account_label() {
            let method = if provider.name().eq_ignore_ascii_case("openai") {
                "openai-oauth"
            } else {
                "claude-oauth"
            };
            Some(format!("{method}@{label}"))
        } else if let Some((_, method, _)) = provider.direct_openai_compatible_route_parts() {
            Some(method)
        } else {
            previous
                .route_api_method
                .as_ref()
                .filter(|method| {
                    provider_key == previous.provider_key
                        && jcode_provider_core::oauth_account_label(method).is_none()
                })
                .cloned()
        };
        crate::session::Route {
            model: Some(crate::provider_identity::model_label(provider)),
            provider_key,
            route_api_method,
            ..previous
        }
    }

    fn publish_provider_change(&self) {
        if self.is_swarm_worker() {
            crate::bus::Bus::global().publish(crate::bus::BusEvent::SessionProviderChanged {
                session_id: self.session_id().to_owned(),
            });
        }
    }

    pub(crate) fn provider_model_selection_generation(&self) -> u64 {
        self.provider_runtime_state.selection_generation()
    }

    pub(crate) fn user_selected_provider_model_after(&self, generation: u64) -> bool {
        self.provider_runtime_state.user_selected_after(generation)
    }

    pub(crate) fn restore_speed_from_session(&mut self) {
        let Some(choice) = self.session.speed_state().selection else {
            if self.provider.speed_mode() != jcode_provider_core::SpeedMode::Standard {
                let _ = self
                    .provider
                    .set_speed_mode(jcode_provider_core::SpeedMode::Standard);
            }
            return;
        };
        if !self.speed_selection_matches(&choice) {
            self.session.clear_speed_selection();
            self.session
                .record_worker_standard_speed("The credential route changed");
            let _ = self
                .provider
                .set_speed_mode(jcode_provider_core::SpeedMode::Standard);
        } else if let Err(error) = self
            .ensure_worker_speed_allowed(choice.mode)
            .and_then(|_| Self::apply_speed_to_provider(self.provider.as_ref(), choice.mode))
        {
            crate::logging::warn(&format!("Could not restore session speed: {error}"));
            if self.session.is_swarm_worker() {
                let _ = self
                    .provider
                    .set_speed_mode(jcode_provider_core::SpeedMode::Standard);
                self.session.clear_speed_selection();
                self.session.record_worker_standard_speed(&format!(
                    "Saved worker speed unavailable: {error}"
                ));
            }
        }
    }

    pub(super) fn ensure_session_speed(&self) -> Result<()> {
        if self.turn_failover.is_some() {
            return Ok(());
        }
        if let Some(choice) = &self.session.speed_state().selection {
            anyhow::ensure!(
                self.speed_selection_matches(choice) && self.provider.speed_mode() == choice.mode,
                "The saved {:?} speed is unavailable on this route. Select Standard or choose a supported speed before retrying.",
                choice.mode,
            );
        }
        Ok(())
    }

    fn speed_selection_matches(&self, choice: &crate::session::StoredSpeedSelection) -> bool {
        choice.model == self.provider.model()
            && self.provider.speed_route_identity().as_deref() == Some(choice.route.as_str())
    }

    fn reset_speed_after_route_change(&mut self) -> Result<()> {
        if self
            .session
            .speed_state()
            .selection
            .is_some_and(|choice| !self.speed_selection_matches(&choice))
        {
            self.provider
                .set_speed_mode(jcode_provider_core::SpeedMode::Standard)?;
            self.session.clear_speed_selection();
            self.session
                .record_worker_standard_speed("The credential route changed");
        } else if self.session.is_swarm_worker() && self.session.speed_state().selection.is_none() {
            self.provider
                .set_speed_mode(jcode_provider_core::SpeedMode::Standard)?;
        }
        Ok(())
    }

    pub(crate) fn apply_speed_to_provider(
        provider: &dyn crate::provider::Provider,
        mode: jcode_provider_core::SpeedMode,
    ) -> Result<Option<crate::session::StoredSpeedSelection>> {
        use jcode_provider_core::SpeedMode;
        let next = if mode == SpeedMode::Standard {
            None
        } else {
            let model = provider.model();
            let availability = provider
                .speed_options(&model)
                .into_iter()
                .find(|option| option.mode == mode);
            if availability.as_ref().is_some_and(|option| {
                option.availability == jcode_provider_core::SpeedAvailability::Unavailable
            }) {
                anyhow::bail!(
                    "{}",
                    availability
                        .and_then(|option| option.reason)
                        .unwrap_or_else(|| format!(
                            "{mode:?} speed is unavailable on the selected route"
                        ))
                );
            }
            Some(crate::session::StoredSpeedSelection {
                mode,
                model,
                route: provider.speed_route_identity().ok_or_else(|| {
                    anyhow::anyhow!("The active credential route could not be identified")
                })?,
            })
        };
        let previous_mode = provider.speed_mode();
        provider.set_speed_mode(mode)?;
        let route_changed = next.as_ref().is_some_and(|choice| {
            provider.model() != choice.model
                || provider.speed_route_identity().as_deref() != Some(choice.route.as_str())
        });
        if provider.speed_mode() != mode || route_changed {
            let _ = provider.set_speed_mode(if route_changed {
                SpeedMode::Standard
            } else {
                previous_mode
            });
            anyhow::bail!("The provider did not apply {mode:?} speed to the selected route");
        }
        Ok(next)
    }

    pub(crate) fn set_speed_mode(
        &mut self,
        mode: jcode_provider_core::SpeedMode,
    ) -> Result<jcode_provider_core::SpeedMode> {
        use jcode_provider_core::SpeedMode;
        self.ensure_worker_speed_allowed(mode)?;
        let previous_mode = self.provider.speed_mode();
        crate::cache_keepalive::invalidate(self.session.id());
        let next = Self::apply_speed_to_provider(self.provider.as_ref(), mode)?;
        let previous = self.session.speed_state();
        self.session.apply_speed_state(crate::session::SpeedState {
            selection: next,
            ..previous.clone()
        });
        if mode == SpeedMode::Standard {
            self.session
                .record_worker_standard_speed("Standard selected for this worker");
        }
        if let Err(error) = self.session.save_prepared() {
            self.session.apply_speed_state(previous);
            let _ = self.provider.set_speed_mode(previous_mode);
            return Err(error);
        }
        Ok(self.provider.speed_mode())
    }

    pub(crate) fn set_legacy_session_speed(&mut self, tier: &str) -> Result<()> {
        if let Some(mode) = legacy_speed_mode(self.provider.as_ref(), tier) {
            self.set_speed_mode(mode)?;
        } else {
            anyhow::ensure!(
                !self.session.is_swarm_worker(),
                "Workers must use an approved speed mode, not a service tier override"
            );
            crate::cache_keepalive::invalidate(self.session.id());
            self.provider.set_service_tier(tier)?;
        }
        Ok(())
    }

    pub fn restore_reasoning_effort_from_session(&mut self) {
        if let Some(pending) = crate::session_effort::take_pending_effort(self.session.id()) {
            crate::logging::info(&format!(
                "Adopting reasoning effort '{pending}' chosen before the restart for {}",
                self.session.id()
            ));
            self.session.apply_limits(crate::session::Limits {
                reasoning_effort: Some(pending),
                ..self.session.limits()
            });
            self.restore_saved_reasoning_effort();
            if let Err(error) = self.session.save_prepared() {
                crate::logging::warn(&format!(
                    "Could not persist adopted reasoning effort: {error}"
                ));
            }
            return;
        }
        self.restore_saved_reasoning_effort();
    }

    fn restore_saved_reasoning_effort(&mut self) {
        if let Some(effort) = self.session.reasoning_effort().map(str::to_owned) {
            self.reasoning_effort_user_override = true;
            match self
                .worker_effort(&effort)
                .and_then(|effort| self.provider.set_reasoning_effort(&effort))
            {
                Ok(()) => self.session.apply_limits(crate::session::Limits {
                    reasoning_effort: self.provider.reasoning_effort(),
                    ..self.session.limits()
                }),
                Err(e) => crate::logging::error(&format!(
                    "Failed to restore session reasoning effort '{}': {}",
                    effort, e
                )),
            }
        } else {
            self.reasoning_effort_user_override = false;
            self.session.apply_limits(crate::session::Limits {
                reasoning_effort: self.provider.reasoning_effort(),
                ..self.session.limits()
            });
            if let Some(effort) = self.session.reasoning_effort().map(str::to_owned)
                && let Ok(clamped) = self.worker_effort(&effort)
                && clamped != effort
                && self.provider.set_reasoning_effort(&clamped).is_ok()
            {
                self.session.apply_limits(crate::session::Limits {
                    reasoning_effort: self.provider.reasoning_effort(),
                    ..self.session.limits()
                });
            }
        }
        self.jarvis_default_effort_applied = false;
        // Mirror the effort into the deadlock-free side-table so server handlers
        // (e.g. the swarm seed handler) can learn this session's effort without
        // taking the agent lock.
        crate::session_effort::record_session_effort(
            self.session.id(),
            self.session.reasoning_effort(),
        );
    }

    /// Default Jarvis root sessions to `none` reasoning effort for low-latency
    /// voice interaction, while preserving any explicit user or session override.
    pub(crate) fn apply_jarvis_default_reasoning_effort(&mut self) -> Option<Option<String>> {
        if self.reasoning_effort_user_override || self.jarvis_default_effort_applied {
            return None;
        }
        let config = crate::tool::sdk::config(self.session_id())?;
        if !self.is_jarvis_root(&config) {
            return None;
        }
        self.jarvis_default_effort_applied = true;
        if self.provider.reasoning_effort().as_deref() == Some("none") {
            return None;
        }
        match self.provider.set_reasoning_effort("none") {
            Ok(()) => {
                let current = self.provider.reasoning_effort();
                self.session.apply_limits(crate::session::Limits {
                    reasoning_effort: current.clone(),
                    ..self.session.limits()
                });
                crate::session_effort::record_session_effort(self.session.id(), current.as_deref());
                self.log_env_snapshot("jarvis_default_reasoning_effort");
                Some(current)
            }
            Err(e) => {
                crate::logging::debug(&format!(
                    "Skipping Jarvis default reasoning effort 'none' for {}: {}",
                    self.provider.model(),
                    e
                ));
                None
            }
        }
    }

    pub fn set_reasoning_effort(&mut self, effort: &str) -> Result<Option<String>> {
        self.begin_setting_change();
        let prev_model = self.provider.model();
        let effort = self.worker_effort(effort)?;
        crate::cache_keepalive::invalidate(self.session.id());
        self.provider.set_reasoning_effort(&effort)?;
        self.reasoning_effort_user_override = true;
        crate::session_effort::clear_pending_effort(self.session.id());
        let current = self.provider.reasoning_effort();
        self.session.apply_limits(crate::session::Limits {
            reasoning_effort: current.clone(),
            ..self.session.limits()
        });
        let new_model = self.provider.model();
        if new_model != prev_model {
            self.session.apply_route(crate::session::Route {
                model: Some(self.provider_model()),
                ..self.session.route()
            });
            let event = crate::provider::ProviderStateEvent::selected_model(
                crate::provider::ProviderModelSelectionSource::User,
                new_model,
            );
            self.provider_runtime_state.apply(event);
            self.refresh_compaction_budget();
        }
        crate::session_effort::record_session_effort(self.session.id(), current.as_deref());
        self.log_setting_changes(SettingCause::User);
        self.log_env_snapshot("set_reasoning_effort");
        // Effort is explicit session state: persist it even before the first
        // visible message, like the model and title. `save()` skips that case,
        // which silently dropped an effort chosen during a new session's first
        // turn (the deferred busy-turn path has no other way to persist it).
        self.session.save_prepared()?;
        Ok(current)
    }

    /// Apply an effort a client chose while this turn held the agent, so it
    /// governs the next provider request instead of waiting for the turn to
    /// end. Called at each request boundary.
    pub(crate) fn apply_pending_reasoning_effort(&mut self) {
        let Some(effort) = crate::session_effort::take_pending_effort(self.session.id()) else {
            return;
        };
        self.set_setting_cause(SettingCause::User);
        match self.set_reasoning_effort(&effort) {
            Ok(current) => crate::logging::info(&format!(
                "Applied reasoning effort '{}' chosen during the turn",
                current.as_deref().unwrap_or(&effort)
            )),
            Err(error) => crate::logging::warn(&format!(
                "Could not apply reasoning effort '{effort}' chosen during the turn: {error}"
            )),
        }
    }

    /// Persist a setting already applied through the live provider handle.
    /// Read the latest value rather than replaying a stale queued request.
    pub(crate) fn persist_current_reasoning_effort(&mut self) -> Result<()> {
        self.session.apply_limits(crate::session::Limits {
            reasoning_effort: self.provider.reasoning_effort(),
            ..self.session.limits()
        });
        crate::session_effort::record_session_effort(
            self.session.id(),
            self.session.reasoning_effort(),
        );
        self.session.save_prepared()?;
        Ok(())
    }

    pub fn set_agent_model_override(&mut self, target: &str, model: Option<String>) -> Result<()> {
        self.session.save_prepared()?;
        self.session.set_agent_model_override(target, model)
    }

    pub fn subagent_model(&self) -> Option<String> {
        self.session.subagent_model().map(str::to_owned)
    }

    pub fn set_subagent_model(&mut self, model: Option<String>) -> Result<()> {
        self.session
            .apply_worker_routing(crate::session::WorkerRouting {
                subagent_model: model,
                ..self.session.worker_routing()
            });
        self.log_env_snapshot("set_subagent_model");
        self.session.save()?;
        Ok(())
    }

    pub fn session_provider_key(&self) -> Option<String> {
        self.serving_provider_key().map(str::to_owned)
    }

    pub(super) fn serving_provider_key(&self) -> Option<&str> {
        match self.turn_failover.as_ref() {
            Some(state) => state.provider_key.as_deref(),
            None => self.session.provider_key(),
        }
    }

    pub(super) fn serving_route_api_method(&self) -> Option<&str> {
        match self.turn_failover.as_ref() {
            Some(state) => state.route_api_method.as_deref(),
            None => self.session.route_api_method(),
        }
    }

    /// API method/runtime route used to select the active model (e.g.
    /// "openai-api", "claude-oauth", "openai-compatible:nvidia-nim"). Spawned
    /// swarm agents inherit this so they reconstruct the coordinator's exact
    /// auth route instead of falling back to the config default.
    pub fn session_route_api_method(&self) -> Option<String> {
        if self.provider.name().eq_ignore_ascii_case("antigravity") {
            return Some("acp".to_owned());
        }
        if let Some(method) = self.provider.active_route_api_method() {
            return Some(method);
        }
        if let Some(label) = self.provider.oauth_account_label() {
            let method = if self.provider.name().eq_ignore_ascii_case("openai") {
                "openai-oauth"
            } else {
                "claude-oauth"
            };
            return Some(format!("{method}@{label}"));
        }
        self.serving_route_api_method().map(str::to_owned)
    }

    /// The credential the active provider will use for the next request, when
    /// the provider distinguishes OAuth (subscription) from API key (cost).
    /// Resolved authoritatively here so remote clients can render billing/usage
    /// without re-deriving it from the provider name.
    pub fn active_resolved_credential(&self) -> Option<jcode_provider_core::ResolvedCredential> {
        self.provider.active_resolved_credential()
    }

    pub fn set_session_provider_key(&mut self, provider_key: Option<String>) {
        self.session.apply_route(crate::session::Route {
            provider_key,
            ..self.session.route()
        });
    }

    /// Persist the session immediately, including a fresh one with no
    /// messages, so other processes can load it by id.
    pub fn persist_session_now(&mut self) -> Result<()> {
        self.session.save_prepared()
    }

    /// Bookmark or unbookmark the session, returning the effective label.
    pub fn set_session_saved(
        &mut self,
        saved: bool,
        label: Option<String>,
    ) -> Result<Option<String>> {
        if saved {
            self.session.mark_saved(label);
        } else {
            self.session.unmark_saved();
        }
        self.session.save()?;
        Ok(self.session.save_label().map(str::to_owned))
    }

    pub fn rename_session_title(&mut self, title: Option<String>) -> Result<String> {
        self.session.rename_title(title);
        self.log_env_snapshot("rename_session");
        self.session.save()?;
        Ok(self.session.display_title_or_name().to_string())
    }

    pub fn session_display_title_or_name(&self) -> String {
        self.session.display_title_or_name().to_string()
    }

    pub fn autoreview_enabled(&self) -> Option<bool> {
        self.session.autoreview_enabled()
    }

    pub fn set_autoreview_enabled(&mut self, enabled: bool) -> Result<()> {
        self.session.apply_autonomy(crate::session::Autonomy {
            autoreview_enabled: Some(enabled),
            ..self.session.autonomy()
        });
        self.log_env_snapshot("set_autoreview_enabled");
        self.session.save()?;
        Ok(())
    }

    pub fn autojudge_enabled(&self) -> Option<bool> {
        self.session.autojudge_enabled()
    }

    pub fn set_autojudge_enabled(&mut self, enabled: bool) -> Result<()> {
        self.session.apply_autonomy(crate::session::Autonomy {
            autojudge_enabled: Some(enabled),
            ..self.session.autonomy()
        });
        self.log_env_snapshot("set_autojudge_enabled");
        self.session.save()?;
        Ok(())
    }

    /// Set the working directory for this session
    pub fn set_working_dir(&mut self, dir: &str) {
        if self.session.working_dir() == Some(dir) {
            return;
        }
        self.session.move_working_dir(Some(dir.to_string()));
        self.refresh_agents_md_snapshot();
        self.session.refresh_initial_session_context_message();
        self.log_env_snapshot("working_dir");
    }

    pub fn iter_messages(&self) -> std::slice::Iter<'_, StoredMessage> {
        self.session.iter_messages()
    }

    pub fn iter_messages_from(&self, start: usize) -> std::slice::Iter<'_, StoredMessage> {
        self.session.iter_messages_from(start)
    }

    pub fn iter_messages_since(
        &self,
        before: usize,
    ) -> Option<std::slice::Iter<'_, StoredMessage>> {
        self.session.iter_messages_since(before)
    }

    pub fn last_message(&self) -> Option<&StoredMessage> {
        self.session.last_message()
    }

    pub fn message_at(&self, index: usize) -> Option<&StoredMessage> {
        self.session.message_at(index)
    }
}

impl Agent {
    pub(super) fn is_jarvis_root(&self, config: &crate::protocol::SessionToolConfig) -> bool {
        self.session.parent_id().is_none()
            && config.custom.iter().any(|tool| tool.name == "speak")
            && config
                .system_prompt_append
                .as_deref()
                .is_some_and(|p| p.lines().any(|line| line == "## Jarvis voice interaction"))
    }
}

fn source_cause(source: crate::provider::ProviderModelSelectionSource) -> SettingCause {
    match source {
        crate::provider::ProviderModelSelectionSource::Auth => {
            "account login or token refresh re-selected the route".into()
        }
        _ => SettingCause::User,
    }
}

#[cfg(test)]
#[path = "provider_worker_effort_tests.rs"]
mod worker_effort_cap_tests;
