use super::*;

#[async_trait]
impl Provider for OpenAIProvider {
    fn api_key_long_context_pricing(
        &self,
    ) -> jcode_provider_core::context_pricing::LongContextPricing {
        use jcode_provider_core::{RuntimeKey, context_pricing};
        context_pricing::long_context_pricing(
            &RuntimeKey::OpenAIApiKey,
            &self.model(),
            Some(&Self::resolve_api_base()),
        )
    }

    async fn begin_turn(&self, turn_id: &str) {
        let changed = {
            let mut current = self.turn_id.write().unwrap_or_else(|p| p.into_inner());
            if current.as_deref() == Some(turn_id) {
                false
            } else {
                *current = Some(turn_id.to_owned());
                true
            }
        };
        if changed {
            self.prewarm.clear();
            *self.turn_state.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
    }

    fn set_session_id(&self, session_id: &str) {
        if session_id.is_empty() {
            return;
        }
        let mut current = self
            .cache_session_id
            .write()
            .unwrap_or_else(|p| p.into_inner());
        if *current != session_id {
            self.ws_reconnect
                .generation
                .fetch_add(1, AtomicOrdering::AcqRel);
            *current = session_id.to_owned();
            drop(current);
            self.canonical_input_cache.clear();
            *self.turn_id.write().unwrap_or_else(|p| p.into_inner()) = None;
            self.reset_active_route_continuation("OpenAI session changed");
            self.reset_responses_effort_timeline("OpenAI session changed");
            self.auto_compaction_suspended
                .store(false, AtomicOrdering::Relaxed);
        }
    }

    fn reset_request_continuation(&self) {
        self.reset_active_route_continuation("active provider changed");
        self.reset_responses_effort_timeline("active provider changed");
    }
    fn set_oauth_account(&self, label: Option<&str>) -> Result<()> {
        let selected = label
            .map(jcode_base::auth::codex::load_credentials_for_account)
            .transpose()?;
        let mut credentials = self.credentials.try_write().map_err(|_| {
            anyhow::anyhow!("Cannot change OpenAI account while credentials are in use")
        })?;
        *self
            .oauth_account
            .write()
            .unwrap_or_else(|p| p.into_inner()) = label.map(str::to_owned);
        if let Some(selected) = selected {
            *credentials = selected;
            self.browser_only.store(false, AtomicOrdering::Release);
        }
        drop(credentials);
        self.reset_responses_effort_timeline("OpenAI account changed");
        self.revalidate_catalog_options();
        Ok(())
    }

    fn oauth_account_label(&self) -> Option<String> {
        self.oauth_account
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn implicit_oauth_account_label(&self) -> Option<String> {
        self.refresh_account_label()
    }

    fn serving_oauth_account_label(&self) -> Option<String> {
        self.oauth_account_label()
            .or_else(|| self.loaded_account_label())
    }

    fn active_oauth_account_email(&self) -> Option<String> {
        self.loaded_account_email()
    }

    fn active_resolved_credential(&self) -> Option<jcode_provider_core::ResolvedCredential> {
        self.loaded_credential_kind()
    }

    fn reload_credentials(&self) {
        self.reload_credentials_now();
    }

    fn credential_mode(&self) -> jcode_provider_core::CredentialMode {
        self.credential_mode_snapshot()
    }

    fn set_credential_mode(&self, mode: jcode_provider_core::CredentialMode) -> anyhow::Result<()> {
        OpenAIProvider::set_credential_mode(self, mode)
    }

    fn set_session_credential_mode(
        &self,
        mode: jcode_provider_core::CredentialMode,
    ) -> anyhow::Result<()> {
        self.set_credential_mode_inner(mode, false)
    }

    async fn prewarm(&self, tools: &[ToolDefinition], system: &str) {
        self.prewarm_request(tools, system).await;
    }

    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        system: &str,
        resume_session_id: Option<&str>,
    ) -> Result<EventStream> {
        if let Some(label) = self.oauth_account_label() {
            jcode_base::auth::codex::load_credentials_for_account(&label)?;
        }
        self.finalize_catalog_default(messages, resume_session_id)
            .await;
        let selected_model = self.model();
        if is_chatgpt_web_model(&selected_model) {
            let messages = jcode_base::message::video::for_provider(messages, self)?;
            return Arc::clone(&self.chatgpt_web)
                .complete(&messages, tools, system, &selected_model)
                .await;
        }
        self.complete_responses(messages, tools, system).await
    }

    fn supports_tool_choice_none(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "openai"
    }

    fn on_auth_changed(&self) {
        self.reload_credentials_now();
    }

    fn model(&self) -> String {
        self.model
            .try_read()
            .map(|m| m.clone())
            .unwrap_or_else(|_| DEFAULT_MODEL.to_string())
    }

    fn supports_image_input(&self) -> bool {
        !is_chatgpt_web_model(&self.model())
    }

    fn supports_video_input(&self) -> bool {
        !self.is_browser_only() && jcode_base::message::video::astra(&self.model())
    }

    fn supports_deferred_tools(&self) -> bool {
        let model = self.model();
        !is_chatgpt_web_model(&model) && model_supports_additional_tools(&model)
    }

    fn set_model(&self, model: &str) -> Result<()> {
        self.select_model(model)
    }

    fn catalog_default_pending(&self) -> bool {
        self.catalog_default.pending()
    }

    fn mark_catalog_default_for(&self, model: &str) {
        if let Ok(current) = self.model.try_read()
            && *current == model
        {
            self.catalog_default.set_pending(true);
        }
    }

    fn available_models(&self) -> Vec<&'static str> {
        if self.is_browser_only() {
            return vec![CHATGPT_WEB_MODEL];
        }
        jcode_provider_core::ALL_OPENAI_MODELS.to_vec()
    }

    fn available_models_for_switching(&self) -> Vec<String> {
        if self.is_browser_only() {
            return vec![CHATGPT_WEB_MODEL.to_string()];
        }
        let mut models =
            jcode_base::provider::cached_openai_model_ids_for_scope(&self.catalog_scope())
                .unwrap_or_else(|| vec![self.model()]);
        if !models.iter().any(|model| model == CHATGPT_WEB_MODEL) {
            models.insert(0, CHATGPT_WEB_MODEL.to_string());
        }
        // Platform-API-only GPT Pro models are absent from the Codex OAuth
        // catalog by design; surface them whenever an OPENAI_API_KEY exists.
        if jcode_base::provider::openai_platform_api_key_configured() {
            for pro in jcode_provider_core::OPENAI_API_ONLY_PRO_MODELS {
                if !models.iter().any(|model| model == pro) {
                    models.push((*pro).to_string());
                }
            }
        }
        models
    }

    fn available_models_display(&self) -> Vec<String> {
        self.available_models_for_switching()
    }

    fn model_capabilities_need_refresh(&self) -> bool {
        let Ok(credentials) = self.credentials.try_read() else {
            return false;
        };
        if self.is_browser_only() || !Self::is_chatgpt_mode(&credentials) {
            return false;
        }
        let model = jcode_provider_core::model_id::canonical(&self.model());
        if is_chatgpt_web_model(&model) {
            return false;
        }
        Self::advertised_service_tiers(&self.scoped_catalog(&credentials), &model).is_none()
    }

    async fn prefetch_models(&self) -> Result<()> {
        self.prefetch_model_catalog(false).await
    }

    async fn refresh_model_catalog(
        &self,
    ) -> Result<jcode_provider_core::ModelCatalogRefreshSummary> {
        let before_models = self.available_models_display();
        let before_routes = self.model_routes();
        self.prefetch_model_catalog(true).await?;
        Ok(jcode_provider_core::summarize_model_catalog_refresh(
            before_models,
            self.available_models_display(),
            before_routes,
            self.model_routes(),
        ))
    }

    fn reasoning_effort(&self) -> Option<String> {
        self.effective_effort_for_model(&self.model())
    }

    fn responses_effort_wire_plan(
        &self,
        messages: &[ChatMessage],
    ) -> jcode_provider_core::EffortWirePlan {
        let model = self.model();
        let model = model.strip_suffix("[1m]").unwrap_or(&model);
        let chatgpt = self
            .credentials
            .try_read()
            .map(|credentials| Self::is_chatgpt_mode(&credentials))
            // Unknown credentials cannot prove the API-key route, so do not
            // claim a cache-preserving update for them.
            .unwrap_or(true);
        let compaction_blocked = self.native_compaction_threshold_for_model(model).is_some()
            || messages.iter().any(|message| {
                message.content.iter().any(|block| {
                    matches!(
                        block,
                        jcode_message_types::ContentBlock::OpenAICompaction { .. }
                    )
                })
            });
        let plan = self.peek_responses_effort(messages, model, chatgpt, compaction_blocked);
        jcode_provider_core::EffortWirePlan {
            top_level: plan.top_level,
            appended_update: plan.appended_update.map(|update| {
                jcode_provider_core::AppendedEffortUpdate {
                    from: update.from,
                    to: update.to,
                }
            }),
        }
    }

    fn set_reasoning_effort(&self, effort: &str) -> Result<()> {
        let requested = effort.trim().to_ascii_lowercase();
        if !requested.is_empty()
            && requested != "persistent"
            && jcode_provider_core::canonical_reasoning_effort(&requested).is_none()
            && !jcode_base::prompt::is_swarm_effort(&requested)
        {
            anyhow::bail!(
                "Unsupported OpenAI reasoning effort '{}'; expected none|minimal|low|medium|high|xhigh|max|persistent|swarm",
                effort
            );
        }
        let normalized = Self::normalize_reasoning_effort(effort);
        if let Some(requested) = normalized.as_deref()
            && !jcode_base::prompt::is_swarm_effort(requested)
        {
            let available = self.available_efforts();
            if !available.contains(&requested) {
                anyhow::bail!(
                    "OpenAI reasoning effort '{}' is not supported by model '{}' (available: {})",
                    requested,
                    self.model(),
                    available
                        .into_iter()
                        .filter(|effort| !jcode_base::prompt::is_swarm_effort(effort))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
        match self.reasoning_effort.write() {
            Ok(mut guard) => {
                *guard = normalized;
                Ok(())
            }
            Err(poisoned) => {
                *poisoned.into_inner() = normalized;
                Ok(())
            }
        }
    }

    fn available_efforts(&self) -> Vec<&'static str> {
        self.efforts_for_model(&self.model())
    }

    fn speed_options(&self, model: &str) -> Vec<jcode_provider_core::SpeedOption> {
        self.credentials
            .try_read()
            .map(|credentials| self.scope_speed_options(model, &credentials))
            .unwrap_or_else(|_| vec![jcode_provider_core::SpeedOption::standard()])
    }

    fn speed_mode(&self) -> jcode_provider_core::SpeedMode {
        self.requested_premium_speed()
            .map_or(jcode_provider_core::SpeedMode::Standard, |choice| {
                choice.mode
            })
    }

    fn set_speed_mode(&self, mode: jcode_provider_core::SpeedMode) -> Result<()> {
        self.apply_speed(mode)
    }

    fn speed_route_identity(&self) -> Option<String> {
        match self.credentials.try_read() {
            Ok(credentials) => Self::speed_route_for(&credentials),
            Err(error) => {
                jcode_base::logging::debug(&format!(
                    "OpenAI speed route deferred while credentials are in use: {error}"
                ));
                None
            }
        }
    }

    fn service_tier(&self) -> Option<String> {
        if let Some(choice) = self.requested_premium_speed() {
            return Some(speed::speed_wire_tier(choice.mode, true).into());
        }
        self.effective_service_tier(&self.model())
    }

    fn native_compaction_mode(&self) -> Option<String> {
        Some(self.native_compaction_mode.as_str().to_string())
    }

    fn native_compaction_threshold_tokens(&self) -> Option<usize> {
        self.native_compaction_threshold_for_model(&self.model())
    }

    fn set_service_tier(&self, service_tier: &str) -> Result<()> {
        let normalized = Self::normalize_service_tier(service_tier)?;
        match normalized.as_deref() {
            None => return self.apply_speed(jcode_provider_core::SpeedMode::Standard),
            Some("priority") => return self.apply_speed(jcode_provider_core::SpeedMode::Fast),
            Some("ultrafast") => {
                return self.apply_speed(jcode_provider_core::SpeedMode::Ultrafast);
            }
            _ => {}
        }
        if normalized
            .as_deref()
            .is_some_and(|tier| !self.supports_service_tier(&self.model(), tier))
        {
            anyhow::bail!(
                "Service tier '{}' is not supported for OpenAI model '{}'. Available tiers: {} (or off)",
                service_tier,
                self.model(),
                self.available_service_tiers().join(", ")
            );
        }
        self.apply_speed(jcode_provider_core::SpeedMode::Standard)?;
        let mut guard = self
            .service_tier
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = normalized;
        Ok(())
    }

    fn available_service_tiers(&self) -> Vec<&'static str> {
        use jcode_provider_core::SpeedMode;
        let Ok(credentials) = self.credentials.try_read() else {
            return vec![];
        };
        let oauth = Self::is_chatgpt_mode(&credentials);
        let mut tiers: Vec<_> = self
            .scope_speed_options(&self.model(), &credentials)
            .into_iter()
            .filter(|option| speed::selectable_speed(option.availability, oauth))
            .filter_map(|option| match option.mode {
                SpeedMode::Standard => None,
                SpeedMode::Fast => Some("priority"),
                SpeedMode::Ultrafast => Some("ultrafast"),
            })
            .collect();
        tiers.push("flex");
        tiers
    }

    fn transport(&self) -> Option<String> {
        if is_chatgpt_web_model(&self.model()) {
            return Some("browser".to_string());
        }
        match self.transport_mode.try_read() {
            Ok(mode) => Some(mode.as_str().to_string()),
            Err(error) => {
                jcode_base::logging::debug(&format!(
                    "OpenAI transport query deferred while settings are in use: {error}"
                ));
                None
            }
        }
    }

    fn set_transport(&self, transport: &str) -> Result<()> {
        if is_chatgpt_web_model(&self.model()) {
            if transport.trim().eq_ignore_ascii_case("browser") {
                return Ok(());
            }
            anyhow::bail!(
                "The '{}' model always uses the browser transport; available transport: browser",
                CHATGPT_WEB_MODEL
            );
        }
        let mode = match transport.trim().to_ascii_lowercase().as_str() {
            "auto" => OpenAITransportMode::Auto,
            "https" | "http" | "sse" => OpenAITransportMode::HTTPS,
            "websocket" | "ws" | "wss" => OpenAITransportMode::WebSocket,
            other => anyhow::bail!(
                "Unknown transport '{}'. Use: auto, https, or websocket.",
                other
            ),
        };
        match self.transport_mode.try_write() {
            Ok(mut guard) => {
                let clears_persistent_chain = matches!(mode, OpenAITransportMode::HTTPS);
                *guard = mode;
                drop(guard);
                if clears_persistent_chain {
                    self.clear_persistent_ws_try(
                        "switching OpenAI transport to HTTPS invalidated the websocket chain",
                    );
                }
                Ok(())
            }
            Err(_) => Err(anyhow::anyhow!(
                "Cannot change transport while a request is in progress"
            )),
        }
    }

    fn available_transports(&self) -> Vec<&'static str> {
        if is_chatgpt_web_model(&self.model()) {
            return vec!["browser"];
        }
        vec!["auto", "https", "websocket"]
    }

    fn supports_compaction(&self) -> bool {
        true
    }

    fn uses_jcode_compaction(&self) -> bool {
        self.native_compaction_threshold_for_model(&self.model())
            .is_none()
            || self.auto_compaction_suspended.load(AtomicOrdering::Relaxed)
    }

    fn supports_explicit_native_compaction(&self) -> bool {
        self.explicit_compaction_enabled()
    }

    async fn native_compact(
        &self,
        messages: &[ChatMessage],
        existing_summary_text: Option<&str>,
        existing_openai_encrypted_content: Option<&str>,
    ) -> Result<jcode_provider_core::NativeCompactionResult> {
        self.native_compact_request(
            messages,
            existing_summary_text,
            existing_openai_encrypted_content,
        )
        .await
    }

    fn context_window(&self) -> usize {
        self.context_window_for_model(&self.model())
    }

    fn fork(&self) -> Arc<dyn Provider> {
        // Settings are snapshots, not shared locks like the transport state.
        fn fork_setting<T: Clone>(source: &StdRwLock<T>) -> StdRwLock<T> {
            let value = source.read().unwrap_or_else(|p| p.into_inner());
            StdRwLock::new(value.clone())
        }

        let model = self.model();
        let mode = self.credential_mode_snapshot();
        let credentials = match self.credentials.try_read() {
            Ok(credentials) => Some(credentials.clone()),
            Err(error) => {
                jcode_base::logging::debug(&format!("OpenAI fork loading credentials from account storage: {error}"));
                match self.load_selected_credentials(mode) {
                    Ok(credentials) => Some(credentials),
                    Err(error) => {
                        jcode_base::logging::warn(&format!("OpenAI fork cannot load credentials, authentication will be required: {error:#}"));
                        None
                    }
                }
            }
        }
            .unwrap_or_else(|| CodexCredentials {
                access_token: String::new(),
                refresh_token: String::new(),
                id_token: None,
                account_id: None,
                expires_at: None,
            });
        Arc::new(OpenAIProvider {
            client: self.client.clone(),
            credentials: Arc::new(RwLock::new(credentials)),
            credential_mode: Arc::new(RwLock::new(mode)),
            oauth_account: StdRwLock::new(self.oauth_account_label()),
            model: Arc::new(RwLock::new(model)),
            catalog_default: self.catalog_default.clone(),
            prompt_cache_key: self.prompt_cache_key.clone(),
            cache_session_id: fork_setting(&self.cache_session_id),
            turn_id: StdRwLock::new(None),
            turn_state: Arc::new(StdMutex::new(None)),
            prompt_cache_retention: self.prompt_cache_retention.clone(),
            max_output_tokens: self.max_output_tokens,
            // Copy the raw stored effort (not the surfaced effective value) so
            // a fork that later switches models does not inherit another
            // model's default as if the user had chosen it.
            reasoning_effort: Arc::new(fork_setting(&self.reasoning_effort)),
            service_tier: Arc::new(fork_setting(&self.service_tier)),
            premium_speed: StdRwLock::new(None),
            native_compaction_mode: self.native_compaction_mode,
            native_compaction_threshold_tokens: self.native_compaction_threshold_tokens,
            auto_compaction_suspended: AtomicBool::new(false),
            transport_mode: Arc::clone(&self.transport_mode),
            websocket_cooldowns: Arc::clone(&self.websocket_cooldowns),
            websocket_failure_streaks: Arc::clone(&self.websocket_failure_streaks),
            persistent_ws: registered_persistent_ws(),
            ws_reconnect: Arc::new(WsReconnectTracker::default()),
            canonical_input_cache: Default::default(),
            responses_effort_timeline: StdMutex::new(Default::default()),
            prewarm: Arc::new(openai_websocket_prewarm::PrewarmSlot::default()),
            chatgpt_web: Arc::new(chatgpt_web::ChatGptWebState::new()),
            browser_only: Arc::new(AtomicBool::new(self.is_browser_only())),
            continuation_reset_pending: AtomicBool::new(false),
        })
    }

    async fn invalidate_credentials(&self) {
        let mode = *self.credential_mode.read().await;
        if let Ok(credentials) = self.load_selected_credentials(mode) {
            let mut guard = self.credentials.write().await;
            *guard = credentials;
            self.browser_only.store(false, AtomicOrdering::Release);
            drop(guard);
            self.revalidate_catalog_options();
        }

        self.clear_persistent_ws("credentials invalidated").await;
    }
}
