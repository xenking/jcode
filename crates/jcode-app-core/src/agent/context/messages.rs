use super::*;
use crate::protocol::UsagePricingStatus;

impl TokenUsage {
    pub(crate) fn debug_json(&self) -> serde_json::Value {
        serde_json::json!({
            "input": self.input_tokens, "output": self.output_tokens,
            "cache_read": self.cache_read_input_tokens, "cache_write": self.cache_creation_input_tokens,
            "prompt_tokens": self.prompt_tokens, "pricing": self.pricing,
        })
    }
}

/// One provider attempt, not a whole turn. A terminal receipt can arrive on
/// either side of the counters, so only assess coverage when taking a snapshot.
pub(super) struct AttemptUsage {
    mobile: Option<MobileReceipts>,
    provider: String,
    requested_model: String,
    reported_model: Option<String>,
    request_id: Option<String>,
    pub(super) mirror: bool,
    counters: jcode_provider_core::SimpleCompletionUsage,
    pub(super) prompt_tokens: Option<u64>,
    receipt: Option<UsagePricingStatus>,
}

impl AttemptUsage {
    pub(super) fn live_event(
        &self,
        budget: usize,
        output_tps_milli: Option<u64>,
        cache_write_ttls: Option<jcode_message_types::CacheWriteTtls>,
    ) -> ServerEvent {
        let [input, output, cache_read_input, cache_creation_input] = self.counters();
        ServerEvent::TokenUsage {
            input: input.unwrap_or(0),
            output: output.unwrap_or(0),
            response_only: self.mirror,
            output_tps_milli,
            prompt_tokens: self.prompt_tokens,
            cache_read_input,
            cache_creation_input,
            cache_write_ttls,
            effective_budget: Some(budget),
            pricing: self.pricing(),
        }
    }
}

impl AttemptUsage {
    pub(super) fn for_request(agent: &Agent, id: Option<&str>) -> Self {
        let mut usage = Self::for_agent(agent);
        usage.request_id = Some(
            id.map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        );
        usage
    }

    pub(super) fn resolve_model(&mut self, model: &str) {
        self.reported_model = jcode_provider_core::display_response_model(model).map(str::to_owned);
    }

    pub(super) fn request_event(
        &self,
        agent: &Agent,
        start: Instant,
        timing: &jcode_session_types::AttemptTiming,
        completed: bool,
        stop_reason: Option<&str>,
    ) -> Option<ServerEvent> {
        let [input, output, cache_read_input, cache_creation_input] = self.counters();
        Agent::log_agent_provider_stream_lifecycle(
            logging::LogLevel::Info,
            agent,
            "stream_complete",
            start,
            || {
                vec![
                    ("mode", "mpsc".to_owned()),
                    ("saw_message_end", completed.to_string()),
                    ("stop_reason", stop_reason.unwrap_or("none").to_owned()),
                    ("input", input.unwrap_or(0).to_string()),
                    ("output", output.unwrap_or(0).to_string()),
                    ("cache_read", cache_read_input.unwrap_or(0).to_string()),
                    ("cache_write", cache_creation_input.unwrap_or(0).to_string()),
                ]
            },
        );
        if !completed && timing.cancel_accepted_ms.is_none() {
            return None;
        }
        Some(ServerEvent::RequestUsage {
            session_id: agent.session.id().to_owned(),
            request_id: self.request_id.clone()?,
            attempt_timing: Some(timing.clone()),
            provider: self.provider.clone(),
            model: self
                .reported_model
                .clone()
                .unwrap_or_else(|| self.requested_model.clone()),
            input,
            output,
            cache_read_input,
            cache_creation_input,
        })
    }

    pub(super) fn for_agent(agent: &Agent) -> Self {
        let provider = agent.provider.as_ref();
        let mobile = agent.mobile_receipts.get().cloned();
        if let Some(receipts) = &mobile {
            receipts.clear_model();
        }
        Self {
            mobile,
            provider: provider.name().to_owned(),
            requested_model: provider.model(),
            reported_model: None,
            request_id: None,
            mirror: provider.relays_remote_agent_activity(),
            counters: Default::default(),
            prompt_tokens: None,
            receipt: None,
        }
    }

    pub(super) fn rollback(&mut self) {
        if let Some(receipts) = &self.mobile {
            receipts.clear_model();
        }
        self.counters = Default::default();
        self.prompt_tokens = None;
        self.receipt = None;
        self.reported_model = None;
    }

    pub(super) fn observe_mobile_model(
        &self,
        model: &str,
        auth: Option<jcode_provider_core::ServingAuth>,
    ) {
        // A relay's own serving state also handles account switches and
        // handoffs. Never revive a stale progress model from a local copy.
        if !self.mirror
            && let Some(receipts) = &self.mobile
        {
            receipts.observe_model(&self.provider, &self.requested_model, model, auth);
        }
    }

    pub(super) fn observe(
        &mut self,
        recorder: &mut super::streaming::StreamUsageRecorder,
        input: Option<u64>,
        output: Option<u64>,
        read: Option<u64>,
        write: Option<u64>,
    ) -> bool {
        if !self.counters.observe_cumulative(input, output, read, write) {
            return false;
        }
        let provider = &self.provider;
        // A hosted client's mirror isn't another provider response. The
        // gateway agent already observes each underlying attempt separately.
        if !self.mirror {
            recorder.observe_with_layout(
                provider,
                &self.requested_model,
                self.counters(),
                self.counters.input_includes_cache,
            );
        }
        self.prompt_tokens = self
            .counters
            .prompt(provider)
            .and_then(|p| p.checked_tokens());
        true
    }

    pub(super) fn observe_layout(&mut self, inclusive: bool) {
        self.counters.input_includes_cache.get_or_insert(inclusive);
    }

    pub(super) fn reusable_tokens(&self) -> u64 {
        if let Some(prompt) = self.counters.prompt(&self.provider) {
            prompt.reusable()
        } else {
            self.counters
                .cache_read_input_tokens
                .unwrap_or(0)
                .saturating_add(self.counters.cache_creation_input_tokens.unwrap_or(0))
        }
    }

    pub(super) fn counters(&self) -> [Option<u64>; 4] {
        self.counters.counters()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.counters.is_empty()
    }

    pub(super) fn has_output(&self) -> bool {
        self.counters.output_tokens.is_some()
    }

    pub(super) fn observe_cost(&mut self, nanos: Option<u64>) {
        self.receipt = Some(UsagePricingStatus::observe_receipt(self.receipt, nanos));
    }

    pub(super) fn pricing(&self) -> Option<UsagePricingStatus> {
        if self.prompt_tokens.is_none() || !self.has_output() {
            Some(UsagePricingStatus::Partial)
        } else {
            self.receipt
        }
    }

    /// Keep legacy numeric counters for CLI/debug clients. Partial marks
    /// placeholders even if this request never emitted a token event.
    pub(super) fn snapshot(&self) -> TokenUsage {
        let [input, output, read, write] = self.counters();
        TokenUsage {
            input_tokens: input.unwrap_or(0),
            output_tokens: output.unwrap_or(0),
            cache_read_input_tokens: read,
            cache_creation_input_tokens: write,
            prompt_tokens: self.prompt_tokens,
            pricing: self.pricing(),
        }
    }

    pub(super) fn counter_labels(&self) -> [String; 4] {
        self.counters()
            .map(|n| n.map_or_else(|| "unknown".to_string(), |n| n.to_string()))
    }

    pub(super) fn token_summary(&self) -> String {
        let [input, output, read, write] = self.counter_labels();
        let mut summary = format!("[Tokens] upload: {input} download: {output}");
        if self.counters.cache_read_input_tokens.is_some()
            || self.counters.cache_creation_input_tokens.is_some()
        {
            summary.push_str(&format!(" cache_read: {read} cache_write: {write}"));
        }
        if self.pricing() == Some(UsagePricingStatus::Partial) {
            summary.push_str(" (partial)");
        }
        summary
    }
}

impl Agent {
    pub(super) async fn record_attempt_metrics(&mut self, usage: &AttemptUsage, completed: bool) {
        if !completed {
            return;
        }
        if let Some(receipts) = &usage.mobile {
            let nanos = match usage.pricing() {
                Some(UsagePricingStatus::Metered { nanos }) => Some(nanos),
                _ => None,
            };
            receipts.record(nanos, usage.mirror);
        }
        crate::session_metrics::record_token_usage(
            self.session.id(),
            usage.prompt_tokens,
            usage.counters.output_tokens,
            usage.mirror,
        );
        self.update_measured_compaction_usage(
            usage
                .counters
                .prompt(&usage.provider)
                .map(|prompt| prompt.context()),
        )
        .await;
        if let Some(prompt) = usage.prompt_tokens {
            self.record_completed_context_observation(prompt).await;
        } else {
            crate::session_telemetry::clear_context(self.session.id());
        }
    }

    pub(super) fn add_model_response(
        &mut self,
        content: Vec<ContentBlock>,
        usage: &AttemptUsage,
        elapsed: Duration,
        mut attempts: Vec<jcode_session_types::AttemptTiming>,
    ) -> String {
        let stored = crate::session::stored_token_usage(
            &usage.counters,
            usage.prompt_tokens,
            elapsed,
            usage.pricing(),
            usage.mirror,
        );
        if usage.mirror && stored.is_none() {
            attempts.clear();
        }
        // These counters belong only to the final response in this round.
        // Never distribute them over rolled-back attempts or a remote mirror.
        if !usage.mirror
            && let Some(last) = attempts.last_mut()
            && let Some(model) = jcode_provider_core::display_response_model(
                usage
                    .reported_model
                    .as_deref()
                    .unwrap_or(&usage.requested_model),
            )
        {
            last.identity = Some(Box::new(jcode_session_types::AttemptIdentity {
                provider: usage.provider.clone(),
                model: model.to_owned(),
                request_id: usage.request_id.clone(),
            }));
        }
        let id = self.session.add_model_response(content, stored, attempts);
        self.note_session_message_added();
        id
    }

    /// Called by the continuation owner, not by individual model retries.
    pub fn start_auto_poke_tracking(&mut self, automatic: bool) {
        if automatic {
            self.auto_poke_guard
                .begin(self.session.iter_messages().as_slice());
        } else {
            self.auto_poke_guard = Default::default();
        }
    }

    pub fn auto_poke_stopped(&mut self) -> bool {
        self.auto_poke_guard
            .stopped(self.session.iter_messages().as_slice())
    }
}

impl Agent {
    pub(super) fn log_provider_message_count(source: &str, messages: &[Message]) {
        logging::debug_lazy(|| {
            let users = messages.iter().filter(|msg| msg.role == Role::User).count();
            format!(
                "messages_for_provider ({source}): returning {} messages (user={users}, other={})",
                messages.len(),
                messages.len() - users,
            )
        });
    }

    /// Trim only the outbound copy and only near the provider body limit.
    pub(super) fn bounded_outbound_images(mut messages: Vec<Message>) -> Vec<Message> {
        let total: usize = messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::Image { data, .. } => Some(data.len()),
                _ => None,
            })
            .sum();
        let budget = crate::compaction::TOOL_IMAGE_DECAY_KEEP_CHARS;
        if total <= budget {
            return messages;
        }
        let mut contents: Vec<&mut jcode_message_types::SharedContent> = messages
            .iter_mut()
            .map(|message| &mut message.content)
            .collect();
        // A cut following every new screenshot would rebuild the prompt cache.
        let stripped = crate::compaction::strip_oldest_images_in_steps(
            &mut contents,
            budget,
            crate::compaction::OUTBOUND_IMAGE_TRIM_STEP_CHARS,
        );
        if stripped > 0 {
            logging::warn(&format!(
                "Outbound image payload {total} chars exceeds the {budget} char budget; stripped {stripped} older screenshot(s) from this request only"
            ));
        }
        messages
    }

    pub(crate) fn record_swarm_worker_notice(&mut self, message: &str) {
        self.session
            .record_replay_display_message("swarm_worker_notice", None, message);
        self.persist_session_best_effort("swarm worker control notice");
    }
    pub(super) fn refresh_tool_call_snapshot(&self) {
        self.turn_ownership.replace_tool_call_snapshot(
            self.session.id(),
            crate::session::summarize_tool_calls(
                &self.session,
                crate::protocol::MAX_COMM_SUMMARY_TOOL_CALLS,
            ),
        );
    }

    /// Keep failed turns visible after reconnect without adding diagnostic text
    /// to the provider's conversation context.
    pub(crate) fn persist_turn_error(&mut self, message: &str) -> anyhow::Result<()> {
        self.session
            .record_replay_display_message("error", None, message);
        self.persist_session_now()
    }

    pub(crate) fn add_message(
        &mut self,
        role: Role,
        content: impl Into<crate::message::SharedContent>,
    ) -> String {
        let id = self.session.add_message(role, content);
        self.note_session_message_added();
        id
    }

    pub(crate) fn add_message_with_display_role(
        &mut self,
        role: Role,
        content: impl Into<crate::message::SharedContent>,
        display_role: Option<StoredDisplayRole>,
    ) -> String {
        let id = self
            .session
            .add_message_with_display_role(role, content, display_role);
        self.note_session_message_added();
        id
    }

    /// Store a context-only message without opening a transcript turn.
    pub(crate) fn add_message_with_display_role_context(
        &mut self,
        role: Role,
        content: impl Into<crate::message::SharedContent>,
        display_role: Option<StoredDisplayRole>,
    ) -> String {
        let id = self
            .session
            .add_message_with_display_role(role, content, display_role);
        self.note_context_message_added();
        id
    }

    /// Store the record of a client-opened ask a person answered, and persist
    /// it before anyone is told, so the record outlives a daemon restart.
    pub(crate) fn append_client_ask_record(
        &mut self,
        record: jcode_session_types::AskRecord,
    ) -> anyhow::Result<()> {
        self.session.add_client_ask_record(record);
        self.note_context_message_added();
        self.session.save()
    }

    pub(crate) fn add_message_with_duration(
        &mut self,
        role: Role,
        content: impl Into<crate::message::SharedContent>,
        duration_ms: Option<u64>,
    ) -> String {
        let id = self
            .session
            .add_message_with_duration(role, content, duration_ms);
        self.note_session_message_added();
        id
    }

    pub(super) fn add_tool_result(
        &mut self,
        content: Vec<ContentBlock>,
        duration_ms: u64,
        started_at_ms: Option<i64>,
        codemode: Option<Box<jcode_session_types::CodemodeSummary>>,
        ask: Option<Box<jcode_session_types::AskRecord>>,
        memory: Option<Box<jcode_session_types::MemoryDisplay>>,
    ) -> String {
        let id = self.session.add_tool_result_with_start(
            content,
            duration_ms,
            started_at_ms,
            codemode,
            ask,
            memory,
        );
        self.note_session_message_added();
        id
    }

    pub(super) fn emit_tool_token_usage(
        &self,
        events: &crate::stream_batching::BatchingSender,
        call_id: &str,
    ) {
        let mut blocks = self
            .session
            .iter_messages()
            .rev()
            .flat_map(|m| m.content.iter().rev());
        let Some(result) = blocks.find(|block| matches!(block, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == call_id)) else {
            return;
        };
        let Some(call) =
            blocks.find(|block| matches!(block, ContentBlock::ToolUse { id, .. } if id == call_id))
        else {
            return;
        };
        let family = crate::message::TokenFamily::from_model(&self.provider_model());
        let (_, argument_tokens) =
            crate::compaction::conversation_block_tokens(family, Role::Assistant, call, false);
        let (_, result_tokens) =
            crate::compaction::conversation_block_tokens(family, Role::User, result, false);
        if events
            .send(ServerEvent::ToolTokenUsage {
                call_id: call_id.to_owned(),
                argument_tokens,
                result_tokens,
            })
            .is_err()
        {
            crate::logging::info("Tool token usage has no active event receiver");
        }
    }

    #[cfg(test)]
    pub(crate) fn add_message_ext(
        &mut self,
        role: Role,
        content: impl Into<crate::message::SharedContent>,
        duration_ms: Option<u64>,
        token_usage: Option<crate::session::StoredTokenUsage>,
    ) -> String {
        let id = self
            .session
            .add_message_ext(role, content, duration_ms, token_usage);
        self.note_session_message_added();
        id
    }

    fn note_session_message_added(&self) {
        self.note_message_added(true);
    }

    /// A client-opened ask record is stored into the context without a turn.
    fn note_context_message_added(&self) {
        self.note_message_added(false);
    }

    fn note_message_added(&self, turn_message: bool) {
        if turn_message {
            crate::server::harness_listener::federation::governance::message_stored(&self.session);
        } else {
            crate::server::harness_listener::federation::governance::context_stored(&self.session);
        }
        let message = self.session.last_message();
        if let Some(message) = message.filter(|message| message.role == Role::Assistant) {
            self.turn_ownership.append_tool_call_snapshot(
                self.session.id(),
                crate::session::summarize_message_tool_calls(
                    message,
                    crate::protocol::MAX_COMM_SUMMARY_TOOL_CALLS,
                ),
            );
        }
        let compaction = self.registry.compaction();
        if let Ok(mut manager) = compaction.try_write() {
            if let Some(message) = message {
                manager.notify_message_added_blocks(&message.content);
            } else {
                manager.notify_message_added();
            }
        }
    }
}

impl Agent {
    /// Export the full conversation as a markdown transcript.
    pub fn export_conversation_markdown(&self) -> String {
        let mut md = String::new();
        for msg in self.session.iter_messages() {
            let role_label = match msg.role {
                Role::User => "User",
                Role::Assistant => "Assistant",
            };
            md.push_str(&format!("### {}\n\n", role_label));
            for block in &msg.content {
                match block {
                    ContentBlock::Text { text, .. } => {
                        md.push_str(text);
                        md.push_str("\n\n");
                    }
                    ContentBlock::Reasoning { text } => {
                        md.push_str(&format!("*Thinking:* {}\n\n", text));
                    }
                    ContentBlock::ReasoningTrace { text } => {
                        md.push_str(&format!("*Thinking:* {}\n\n", text));
                    }
                    ContentBlock::AnthropicThinking { thinking, .. } => {
                        md.push_str(&format!("*Thinking:* {}\n\n", thinking));
                    }
                    ContentBlock::OpenAIReasoning { summary, .. } => {
                        if !summary.is_empty() {
                            md.push_str(&format!("*Thinking:* {}\n\n", summary.join("\n")));
                        }
                    }
                    ContentBlock::ToolUse { name, input, .. } => {
                        let input_str = serde_json::to_string_pretty(input)
                            .unwrap_or_else(|_| input.to_string());
                        md.push_str(&format!(
                            "**Tool: `{}`**\n```json\n{}\n```\n\n",
                            name, input_str
                        ));
                    }
                    ContentBlock::ToolResult {
                        content, is_error, ..
                    } => {
                        let label = if is_error == &Some(true) {
                            "Error"
                        } else {
                            "Result"
                        };
                        let display = if content.len() > 2000 {
                            format!(
                                "{}... (truncated, {} chars total)",
                                crate::util::truncate_str(content, 2000),
                                content.len()
                            )
                        } else {
                            content.clone()
                        };
                        md.push_str(&format!("**{}:**\n```\n{}\n```\n\n", label, display));
                    }
                    ContentBlock::Video { .. } => md.push_str("[Video]\n\n"),
                    ContentBlock::Image { .. } => {
                        md.push_str("[Image]\n\n");
                    }
                    ContentBlock::OpenAICompaction { .. } => {
                        md.push_str("[OpenAI native compaction]\n\n");
                    }
                    ContentBlock::ToolReference { .. }
                    | ContentBlock::ProviderNative { .. }
                    | ContentBlock::Unknown => {}
                }
            }
        }
        md
    }
}

impl Agent {
    pub(super) fn messages_end_with_tool_result(messages: &[Message]) -> bool {
        messages.iter().rev().any(|message| {
            if !matches!(message.role, Role::User) {
                return false;
            }
            if message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
            {
                return true;
            }
            message.content.iter().any(|block| match block {
                ContentBlock::Text { text, .. } => {
                    let trimmed = text.trim();
                    trimmed.starts_with("<system-reminder>")
                        && !trimmed.starts_with(Self::EMPTY_POST_TOOL_CONTINUATION_PREFIX)
                }
                _ => false,
            })
        })
    }
}

/// A resumed request can end on the assistant's own interrupted text. Some
/// providers reject a trailing assistant message and others treat it as a
/// prefill; an unsaved "Continue." user turn works on all of them and keeps the
/// cached prefix. A turn paused mid server-tool use is resent as-is.
pub(crate) fn trailing_assistant_nudge(messages: &[Message]) -> Option<Message> {
    let last = messages.last()?;
    (last.role == Role::Assistant
        && !matches!(
            last.content.iter().last(),
            Some(ContentBlock::ProviderNative { .. })
        ))
    .then(|| Message::user("Continue."))
}

#[cfg(test)]
mod durable_error_tests {
    use super::*;

    struct NoNetworkProvider;

    #[async_trait::async_trait]
    impl crate::provider::Provider for NoNetworkProvider {
        async fn complete(
            &self,
            _: &[crate::message::Message],
            _: &[crate::message::ToolDefinition],
            _: &str,
            _: Option<&str>,
        ) -> anyhow::Result<crate::provider::EventStream> {
            anyhow::bail!("test must not call provider")
        }

        fn name(&self) -> &str {
            "mock"
        }

        fn fork(&self) -> Arc<dyn crate::provider::Provider> {
            Arc::new(Self)
        }
    }

    #[test]
    fn timing_without_counters_preserves_the_serving_model_and_single_unknown_attempt() {
        use jcode_session_types::{AttemptClock, UnknownSpendReason};

        let _lock = crate::storage::lock_test_env();
        let _home = TestHome::new();
        let mut agent = Agent::new(Arc::new(NoNetworkProvider), Registry::empty());
        agent.add_message(Role::User, Message::user("Check the build").content);
        let mut usage = AttemptUsage::for_request(&agent, Some("request-local"));
        usage.resolve_model("actual-model");
        let timing =
            AttemptClock::new(Instant::now(), chrono::Utc::now()).finish(Instant::now(), None);
        let add = |agent: &mut Agent, usage: &AttemptUsage| {
            agent.add_model_response(
                vec![ContentBlock::Text {
                    text: "Done".into(),
                    cache_control: None,
                }],
                usage,
                Duration::from_millis(12),
                vec![timing.clone()],
            )
        };

        agent
            .session
            .record_unknown_spend(UnknownSpendReason::NoUsageReported, 9);
        let id = add(&mut agent, &usage);
        agent.session.save().unwrap();
        let session = Session::load(agent.session_id()).unwrap();
        let message = session.last_message().unwrap();
        assert_eq!(message.id, id);
        assert!(message.token_usage.is_none());
        let attempts = message.attempts_without_usage.as_deref().unwrap();
        let identity = attempts[0].identity.as_deref().unwrap();
        assert_eq!(identity.request_id.as_deref(), Some("request-local"));
        assert_eq!(identity.model, "actual-model");
        assert_eq!(identity.provider, "mock");
        let totals = session.token_usage_totals();
        assert!(totals.partial);
        assert_eq!(totals.messages_with_token_usage, 0);
        assert_eq!(totals.metered_cost_nanos, None);
        let charges = session.historical_spawn_usage();
        assert_eq!((charges.requests, charges.unknown_cost_attempts), (1, 1));

        let mut recovered = Session::create_with_id("recovered".into(), None, None);
        recovered.add_recovered_message(&session, message.clone());
        let restored = recovered.last_message().unwrap();
        assert_ne!(restored.id, id);
        assert_eq!(restored.attempts_without_usage.as_deref(), Some(attempts));
        usage.mirror = true;
        add(&mut agent, &usage);
        let mirror = agent.session.last_message().unwrap();
        assert!(mirror.token_usage.is_none() && mirror.attempts_without_usage.is_none());
    }

    #[test]
    fn message_insertion_retains_shared_payload_storage() {
        let _lock = crate::storage::lock_test_env();
        let mut agent = Agent::new_provisional_with_initial_working_dir(
            Arc::new(NoNetworkProvider),
            Registry::empty(),
            None,
        );
        let message = Message::user("shared payload");
        agent.add_message(Role::User, message.content.clone());
        assert!(
            agent
                .session
                .last_message()
                .unwrap()
                .content
                .shares_storage_with(&message.content)
        );
    }

    struct TestHome {
        previous: Option<std::ffi::OsString>,
        _directory: tempfile::TempDir,
    }

    impl TestHome {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let old = jcode_env::var_os("JCODE_HOME");
            crate::env::set_var("JCODE_HOME", home.path());
            Self {
                previous: old,
                _directory: home,
            }
        }
    }

    impl Drop for TestHome {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => crate::env::set_var("JCODE_HOME", value),
                None => crate::env::remove_var("JCODE_HOME"),
            }
        }
    }

    #[test]
    fn rewind_transcript_keeps_selected_assistant_and_undo_restores_suffix() {
        use jcode_session_types::{RewindAnchor, RewindMessageKey};

        let _lock = crate::storage::lock_test_env();
        let _home = TestHome::new();
        let mut agent = Agent::new(Arc::new(NoNetworkProvider), Registry::empty());
        for (role, text) in [
            (Role::User, "first question"),
            (Role::Assistant, "repeated answer"),
            (Role::User, "second question"),
            (Role::Assistant, "repeated answer"),
        ] {
            agent.add_message(role, Message::user(text).content);
        }
        let selected = RewindMessageKey::new("assistant", "repeated answer").unwrap();
        let mut target = RewindAnchor {
            selected,
            before: None,
            after: None,
        };
        assert!(agent.rewind_transcript(&target).is_err());
        target.after = RewindMessageKey::new("user", "second question");
        assert_eq!(agent.rewind_transcript(&target), Ok(2));
        let session_id = agent.session_id().to_owned();
        let load_conversation = || {
            crate::session::render_messages(&Session::load(&session_id).unwrap())
                .into_iter()
                .filter(|row| matches!(row.role.as_str(), "user" | "assistant"))
                .map(|row| row.content)
                .collect::<Vec<_>>()
        };
        assert_eq!(load_conversation(), ["first question", "repeated answer"]);
        assert_eq!(agent.undo_rewind(), Ok(2));
        assert_eq!(
            load_conversation(),
            [
                "first question",
                "repeated answer",
                "second question",
                "repeated answer"
            ]
        );
    }

    #[tokio::test]
    async fn rewind_discards_the_todo_receipt_baseline() {
        use crate::tool::{Tool, ToolContext, ToolExecutionMode, todo::TodoTool};
        use serde_json::json;

        let _lock = crate::storage::lock_test_env();
        let _home = TestHome::new();
        let mut agent = Agent::new(Arc::new(NoNetworkProvider), Registry::empty());
        let tool = TodoTool::new();
        let context = ToolContext {
            session_id: agent.session_id().to_owned(),
            execution_mode: ToolExecutionMode::AgentTurn,
            message_id: "todo-test".into(),
            tool_call_id: "todo-test".into(),
            working_dir: None,
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
        };
        let rows = (0..12)
            .map(|i| {
                json!({
                    "name": format!("task {i}"), "status": "pending", "priority": "high",
                })
            })
            .collect::<Vec<_>>();
        agent.add_message(Role::User, Message::user("Seed the plan").content);
        let seed = tool
            .execute(json!({"add": rows}), context.clone())
            .await
            .unwrap();
        agent.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "seed".into(),
                content: seed.output,
                is_error: None,
            }],
        );
        agent.add_message(Role::Assistant, Message::user("Plan seeded").content);
        let keep = agent.session.rewind_target_count();
        agent.add_message(Role::User, Message::user("Remove the last task").content);
        let removed = tool
            .execute(json!({"remove":["task 11"]}), context.clone())
            .await
            .unwrap();
        assert!(
            removed.output.starts_with("Todo delta:\n"),
            "{}",
            removed.output
        );
        agent.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "removed".into(),
                content: removed.output,
                is_error: None,
            }],
        );
        agent.add_message(Role::Assistant, Message::user("Task removed").content);
        assert_eq!(agent.rewind_to_message(keep), Ok(2));

        let updated = tool
            .execute(
                json!({"update":[{"name":"task 0", "status":"in_progress"}]}),
                context.clone(),
            )
            .await
            .unwrap();
        assert!(
            updated.output.starts_with('['),
            "expected a full echo after rewind: {}",
            updated.output
        );
        assert!(updated.output.contains("\"task 0\""));
        assert!(!updated.output.contains("\"task 11\""));

        assert_eq!(agent.undo_rewind(), Ok(2));
        let updated = tool
            .execute(
                json!({"update":[{"name":"task 1", "status":"in_progress"}]}),
                context,
            )
            .await
            .unwrap();
        assert!(
            updated.output.starts_with('['),
            "expected a full echo after undo: {}",
            updated.output
        );
    }

    #[test]
    fn rewind_inside_compacted_prefix_removes_the_future_summary_until_undo() {
        use jcode_session_types::{RewindAnchor, RewindMessageKey};

        let _lock = crate::storage::lock_test_env();
        let _home = TestHome::new();
        let mut agent = Agent::new(Arc::new(NoNetworkProvider), Registry::empty());
        agent.add_message(Role::User, Message::user("keep this prompt").content);
        agent.add_message(
            Role::Assistant,
            Message::user("discard this answer").content,
        );
        let summary_text = "summary of the discarded answer";
        let folded_count = agent.session.message_count();
        agent
            .session
            .adopt_compaction(Some(crate::session::StoredCompactionState {
                summary_text: summary_text.into(),
                plan_context: None,
                openai_encrypted_content: None,
                snapcompact: None,
                covers_up_to_turn: 1,
                original_turn_count: 1,
                compacted_count: folded_count,
            }));
        agent.seed_compaction_from_session();
        agent.session.record_compaction_event(
            &CompactionEvent {
                trigger: "manual".into(),
                method: Some("summary".into()),
                pre_tokens: Some(5000),
                post_tokens: Some(4321),
                tokens_saved: Some(679),
                duration_ms: None,
                messages_dropped: None,
                messages_compacted: Some(folded_count),
                summary_chars: Some(summary_text.len()),
                active_messages: None,
            },
            Some("summary"),
            Some(summary_text),
        );
        agent
            .session
            .record_replay_display_message("system", None, "unrelated notice");
        agent.persist_session_best_effort("compacted rewind fixture");
        let session_id = agent.session_id().to_owned();
        agent
            .rewind_transcript(&RewindAnchor {
                selected: RewindMessageKey::new("user", "keep this prompt").unwrap(),
                before: None,
                after: None,
            })
            .unwrap();

        let saved = Session::load(&session_id).unwrap();
        assert!(
            saved.compaction().is_none(),
            "rewind retained a summary of discarded turns"
        );
        assert_eq!(saved.message_count(), folded_count - 1);
        assert_eq!(saved.context_occupancy_tokens(), None);
        assert_eq!(
            saved.replay_events().len(),
            1,
            "unrelated replay events survive"
        );
        assert!(
            agent
                .registry
                .compaction()
                .try_read()
                .unwrap()
                .persisted_state_matches(None)
        );
        agent.undo_rewind().unwrap();
        let saved = Session::load(&session_id).unwrap();
        assert_eq!(saved.message_count(), folded_count);
        assert_eq!(saved.compaction().unwrap().summary_text, summary_text);
        assert_eq!(saved.context_occupancy_tokens(), Some(4321));
        assert_eq!(saved.replay_events().len(), 2);
        assert!(
            agent
                .registry
                .compaction()
                .try_read()
                .unwrap()
                .persisted_state_matches(saved.compaction().as_deref())
        );
    }

    #[test]
    fn failed_wake_error_is_saved_without_an_assistant_message() {
        let _lock = crate::storage::lock_test_env();
        let _home = TestHome::new();
        let mut agent = Agent::new(Arc::new(NoNetworkProvider), Registry::empty());
        agent.add_message_with_display_role(
            Role::User,
            vec![ContentBlock::Text {
                text: "wake".into(),
                cache_control: None,
            }],
            Some(StoredDisplayRole::System),
        );
        let error = anyhow::anyhow!("invalid_request_error: missing call_id")
            .context("provider rejected wake");
        let message = crate::util::format_error_chain(&error);
        let message_count = agent.session.message_count();
        let provider_messages = serde_json::to_value(agent.session.cloned_messages()).unwrap();
        agent.persist_turn_error(&message).unwrap();
        let loaded = Session::load(agent.session_id()).unwrap();
        assert_eq!(loaded.message_count(), message_count);
        assert_eq!(agent.session.message_count(), message_count);
        assert_eq!(
            serde_json::to_value(loaded.cloned_messages()).unwrap(),
            provider_messages
        );
        let history = crate::session::render_messages(&loaded);
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].content, "wake");
        assert_eq!(history[1].role, "error");
        assert_eq!(history[1].content, message);
        assert!(
            history[1]
                .content
                .contains("invalid_request_error: missing call_id")
        );
    }
}
