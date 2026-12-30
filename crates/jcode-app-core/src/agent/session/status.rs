use super::*;
use crate::message::provider_native::visible_text_parts;
use jcode_routing_policy::AccountId;

/// The Markdown of a turn at or after `start_index` that ended on a shown
/// `user_response`. That turn has no closing assistant text, so every reader
/// of the turn's answer checks this first.
fn shown_answer(messages: &[StoredMessage], start_index: usize) -> Option<String> {
    jcode_session_types::assistant_text::shown_user_response(messages.get(start_index..)?)
        .map(str::to_owned)
}

fn assistant_output_tail_after(messages: &[StoredMessage], start_index: usize) -> Option<String> {
    if let Some(answer) = shown_answer(messages, start_index) {
        return jcode_swarm_core::normalize_completion_report(Some(answer));
    }
    messages
        .iter()
        .skip(start_index)
        .rev()
        .filter(|message| message.role == Role::Assistant)
        .find_map(|message| {
            let text = visible_text_parts(&message.content).join("\n\n");
            let verdict = jcode_base::request_usage::report_verdict(&text);
            let report = jcode_swarm_core::normalize_completion_report(Some(text))?;
            if let Some(verdict) = verdict
                && jcode_base::request_usage::report_verdict(&report).is_none()
                && let Some((notice, tail)) = report.split_once("\n\n")
            {
                let verdict = verdict.as_str();
                let tail: String = tail.chars().skip(verdict.len() + 1).collect();
                return Some(format!("{verdict}\n{notice}\n\n{tail}"));
            }
            Some(report)
        })
}

impl Agent {
    pub(super) fn persist_session_exit(&mut self, status: SessionStatus) {
        // A close normally checkpoints the entire in-memory conversation. An
        // old relay must not replace a newer local route or erase a completed
        // continuation just because its socket closed last.
        if self.provider.name() == "serverless"
            && (crate::server::another_daemon_owns_session(self.session.id())
                || self.session.relay_storage_changed())
        {
            logging::info(&format!(
                "Skipping stale relay exit save for {}",
                self.session.id()
            ));
            return;
        }
        self.persist_soft_interrupt_snapshot();
        if let SessionStatus::Crashed { message } = status {
            self.session.mark_crashed(message);
        } else {
            self.session.mark_closed();
        }
        if !self.session.has_no_messages() {
            self.persist_session_best_effort("session exit state");
        }
    }

    /// Read-only source for splitting a new session before its first persistence.
    /// Test-only borrow of the session for assertions.
    #[cfg(test)]
    pub(crate) fn session_for_split(&self) -> &Session {
        &self.session
    }

    /// The one way code outside `Agent` reads its in-memory session: `read`
    /// runs over it and only what `read` returns leaves. Callers that hold a
    /// busy agent's lock load the saved session instead.
    pub(crate) fn read_session<R>(agent: &Agent, read: impl FnOnce(&Session) -> R) -> R {
        read(&agent.session)
    }

    pub fn session_memory_profile_snapshot(
        &mut self,
    ) -> crate::session::SessionMemoryProfileSnapshot {
        self.session.memory_profile_snapshot()
    }

    pub fn message_count(&self) -> usize {
        self.session.message_count()
    }

    /// Number of model-visible conversation messages (excludes the immutable
    /// session-context header and internal system reminders).
    pub fn visible_conversation_message_count(&self) -> usize {
        self.session.visible_conversation_message_count()
    }

    /// Role of the most recent model-visible conversation message, if any.
    ///
    /// When this is `User` and the agent is idle, the model still owes a
    /// response for that turn (e.g. the turn errored or was interrupted before
    /// the assistant replied).
    pub fn last_visible_conversation_role(&self) -> Option<Role> {
        self.session
            .visible_conversation_messages()
            .last()
            .map(|message| message.role.clone())
    }

    pub fn last_message_role(&self) -> Option<Role> {
        self.session.last_message().map(|m| m.role.clone())
    }

    /// Get the text content of the last message (first Text block)
    pub fn last_message_text(&self) -> Option<&str> {
        self.session.last_message().and_then(|m| {
            m.content.iter().find_map(|block| {
                if let ContentBlock::Text { text, .. } = block {
                    Some(text.as_str())
                } else {
                    None
                }
            })
        })
    }

    /// A failed login or first prompt has no conversation to extract. The
    /// synthetic session context alone can exceed the sidecar's length gate.
    /// Returning an empty transcript also covers the disconnect and stop paths.
    pub fn build_transcript_for_extraction(&self) -> String {
        let messages = self.session.visible_conversation_messages();
        if !messages.iter().any(|msg| {
            msg.role == Role::Assistant
                && msg.content.iter().any(|block| match block {
                    ContentBlock::Text { text, .. } => !text.trim().is_empty(),
                    ContentBlock::ToolUse { .. } => true,
                    _ => false,
                })
        }) {
            return String::new();
        }
        let mut transcript = String::new();
        for msg in messages {
            let role = match msg.role {
                Role::User => "User",
                Role::Assistant => "Assistant",
            };
            transcript.push_str(&format!("**{}:**\n", role));
            for block in &msg.content {
                match block {
                    ContentBlock::Text { text, .. } => {
                        transcript.push_str(text);
                        transcript.push('\n');
                    }
                    ContentBlock::ToolUse { name, .. } => {
                        transcript.push_str(&format!("[Used tool: {}]\n", name));
                    }
                    ContentBlock::ToolResult { content, .. } => {
                        let preview = if content.len() > 200 {
                            format!("{}...", crate::util::truncate_str(content, 200))
                        } else {
                            content.clone()
                        };
                        transcript.push_str(&format!("[Result: {}]\n", preview));
                    }
                    ContentBlock::Reasoning { .. }
                    | ContentBlock::ReasoningTrace { .. }
                    | ContentBlock::AnthropicThinking { .. }
                    | ContentBlock::OpenAIReasoning { .. }
                    | ContentBlock::ToolReference { .. }
                    | ContentBlock::ProviderNative { .. }
                    | ContentBlock::Unknown => {}
                    ContentBlock::Image { .. } => {
                        transcript.push_str("[Image]\n");
                    }
                    ContentBlock::Video { .. } => {
                        transcript.push_str("[Video]\n");
                    }
                    ContentBlock::OpenAICompaction { .. } => {
                        transcript.push_str("[OpenAI native compaction]\n");
                    }
                }
            }
            transcript.push('\n');
        }
        transcript
    }

    pub fn last_assistant_text(&self) -> Option<String> {
        if let Some(answer) = shown_answer(self.session.iter_messages().as_slice(), 0) {
            return Some(answer);
        }
        self.session
            .iter_messages()
            .rev()
            .find(|msg| msg.role == Role::Assistant)
            .map(|msg| visible_text_parts(&msg.content).join("\n"))
    }

    /// Latest non-empty assistant text added at or after `start_index`.
    pub fn latest_assistant_text_after(&self, start_index: usize) -> Option<String> {
        if let Some(answer) = shown_answer(self.session.iter_messages().as_slice(), start_index) {
            return Some(answer);
        }
        self.session
            .iter_messages()
            .enumerate()
            .rev()
            .find_map(|(index, message)| {
                if index < start_index || !matches!(&message.role, Role::Assistant) {
                    return None;
                }

                let text = visible_text_parts(&message.content).join("\n\n");
                let text = text.trim();
                (!text.is_empty()).then(|| text.to_string())
            })
    }

    /// Tail of the latest non-empty assistant text response at or after `start_index`.
    /// Earlier commentary, tool activity, reasoning, and results are excluded.
    pub fn recent_assistant_output_tail_after(&self, start_index: usize) -> Option<String> {
        assistant_output_tail_after(self.session.iter_messages().as_slice(), start_index)
    }

    /// The final visible assistant prose of this turn (its answer), used for
    /// notification previews. Tool calls and reasoning are excluded.
    pub fn final_assistant_text_after(&self, start_index: usize) -> Option<String> {
        if let Some(answer) = shown_answer(self.session.iter_messages().as_slice(), start_index) {
            return Some(answer);
        }
        self.session
            .iter_messages()
            .skip(start_index)
            .rev()
            .filter(|message| message.role == Role::Assistant)
            .find_map(|message| {
                let text = visible_text_parts(&message.content)
                    .iter()
                    .map(|text| text.trim())
                    .filter(|text| !text.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                (!text.is_empty()).then_some(text)
            })
    }

    pub fn last_upstream_provider(&self) -> Option<String> {
        self.last_upstream_provider
            .clone()
            .or_else(|| self.provider.preferred_provider())
    }

    pub fn last_connection_type(&self) -> Option<String> {
        self.last_connection_type.clone()
    }

    pub fn last_status_detail(&self) -> Option<String> {
        self.last_status_detail.clone()
    }

    pub fn provider_name(&self) -> String {
        if let Some(model) = &self.unavailable_model {
            if self.session.provider_key() == Some(self.provider.name()) {
                return self.provider.display_name();
            }
            return crate::provider::models::provider_for_model_with_hint(
                model,
                self.session.provider_key(),
            )
            .map(crate::provider_identity::provider_label_for_key)
            .unwrap_or_else(|| "Unavailable".to_owned());
        }
        // `display_name()` resolves the active runtime profile (e.g. NVIDIA NIM)
        // for the OpenRouter slot; for all other providers it equals `name()`.
        self.provider.display_name()
    }

    /// Reasoning effort the active provider is running with, if any.
    pub fn provider_reasoning_effort(&self) -> Option<String> {
        self.provider.reasoning_effort()
    }

    pub(crate) fn persistent_minutes(
        &mut self,
        minutes: Option<u16>,
    ) -> anyhow::Result<Option<u16>> {
        let supported = self.unavailable_model.is_none()
            && !self.session.is_swarm_worker()
            && self.provider.name().eq_ignore_ascii_case("openai")
            && self.provider.active_resolved_credential()
                == Some(jcode_provider_core::ResolvedCredential::Oauth)
            && jcode_provider_core::reasoning::supports_openai_persistent(&self.provider.model())
            && self.provider.available_efforts().contains(&"persistent");
        if let Some(minutes) = minutes {
            anyhow::ensure!(supported, "Persistent duration requires ChatGPT Astra");
            anyhow::ensure!(
                !crate::turn_cancel_registry::has_active_turn(self.session.id()),
                "Session is busy. Change the duration after the current turn."
            );
            self.session.set_persistent_minutes(minutes)?;
        }
        Ok(supported.then(|| self.session.persistent_budgets().current()))
    }

    pub fn provider_model(&self) -> String {
        self.unavailable_model
            .clone()
            .unwrap_or_else(|| crate::provider_identity::model_label(self.provider.as_ref()))
    }

    /// Model serving the current turn, including a cached route-pin provider
    /// after the pin scope restored the selected route but before the next turn.
    pub(crate) fn transcript_model(&self) -> String {
        let provider = if self.turn_failover.is_none()
            && let Some(pin) = &self.pinned_provider
        {
            pin.provider.as_ref()
        } else {
            self.provider.as_ref()
        };
        crate::provider_identity::model_label(provider)
    }

    pub(super) fn provider_key_for_new_session(&self) -> Option<String> {
        if self.provider.name() == "serverless" {
            return Some("serverless".to_string());
        }
        if let Some(label) = self.provider.oauth_account_label() {
            let method = if self.provider.name().eq_ignore_ascii_case("openai") {
                "openai-oauth"
            } else {
                "claude-oauth"
            };
            return Some(format!("{method}@{label}"));
        }
        if self
            .provider
            .explicit_provider_pin_for_current_model()
            .is_some()
        {
            // Provider pins are explicit OpenRouter route identity. Prefer that
            // over ambient runtime env state when a CLI-created Agent snapshots
            // a provider that was configured before the Agent existed.
            return crate::provider::MultiProvider::session_provider_key_for_model_request(
                &self.provider_model(),
                self.provider.name(),
            );
        }

        crate::session::derive_session_provider_key(self.provider.name())
    }

    pub(super) fn uses_local_provider(&self) -> bool {
        !matches!(self.provider.name(), "serverless" | "serverless-byok")
            && !crate::tool::remote_exec::reserved_worker_scope(self.session.id())
    }

    pub(super) fn unresolved_relay_route(&self) -> bool {
        self.session.provider_key() == Some("serverless") && self.uses_local_provider()
    }

    fn restore_relay_route_locally(&mut self) {
        use crate::provider::{MultiProvider, set_model_with_auth_refresh};
        // The runtime badge describes where we are now. Keep the relay key
        // as a non-runnable marker until the exact route is accepted. Older
        // snapshots can carry their only account pin in the provider key.
        self.session.clear_relay_runtime();
        let mut route = self.session.route();
        if route.route_api_method.is_none()
            && let Some(key) = route.provider_key.as_deref()
        {
            route.route_api_method = if jcode_provider_core::oauth_account_label(key).is_some() {
                Some(key.to_owned())
            } else {
                jcode_provider_core::AuthRoute::parse_explicit_credential_prefix(key)
                    .map(|route| route.route_api_method().to_owned())
            };
        }
        let model = route.model.clone().unwrap_or_else(|| self.provider_model());
        let request = MultiProvider::model_switch_request_for_session_route(
            &model,
            route.provider_key.as_deref(),
            route.route_api_method.as_deref(),
        );
        // Switching runtimes is not consent to heal an unavailable credential
        // onto a different billing method. Retry the exact route only.
        if let Err(error) = set_model_with_auth_refresh(self.provider.as_ref(), &request) {
            route.provider_key = Some("serverless".into());
            self.session.apply_route(route);
            logging::error(&format!(
                "Failed to restore hosted model '{model}' locally: {error}"
            ));
            return;
        }
        // Keep the saved account for the lease check. Do not substitute the
        // daemon's default login, even if the provider reports it as active.
        route.provider_key =
            MultiProvider::session_provider_key_for_model_request(&request, self.provider.name());
        route.model = Some(self.provider_model());
        self.session.apply_route(route);
        self.session
            .sync_account_failover_from(self.provider.as_ref());
        self.reconcile_explicit_provider_pin_route();
    }

    /// Re-apply the persisted session model on resume (or attach). A stale
    /// credential pin (the deployment's credential changed type since the
    /// session was created) is recovered onto the usable credential and the
    /// session's route metadata is rewritten to match, so swarm workers and
    /// later resumes inherit the route this session actually runs on.
    pub(crate) fn restore_session_model_from_session(&mut self) {
        self.unavailable_model = None;
        if self.uses_local_provider() && self.session.has_serverless_route() {
            return self.restore_relay_route_locally();
        }
        let Some(model) = self.session.model().map(str::to_owned) else {
            self.session.apply_route(crate::session::Route {
                model: Some(self.provider_model()),
                ..self.session.route()
            });
            if self.session.route_api_method().is_none() {
                self.session.capture_route(self.provider.as_ref());
            }
            return;
        };
        match crate::provider::restore_session_model(
            self.provider.as_ref(),
            &model,
            self.session.provider_key(),
            self.session.route_api_method(),
            self.session.allow_account_failover,
        ) {
            Ok(restore) => {
                // A legacy subscription method may have just bound an uploaded
                // login. Persist that automatic source, not the unbound request.
                if self.provider.automatic_account_failover()
                    && restore.healed_route.is_none()
                    && !model.contains([':', '@'])
                    && let Some(bound) = self.provider.active_route_api_method()
                    && jcode_provider_core::oauth_account_label(&bound).is_some()
                    && let Some((base, _)) = bound.split_once('@')
                    && let Some((requested, _)) = restore.request.split_once(':')
                    && (requested == bound || requested == base)
                {
                    self.session.apply_route(crate::session::Route {
                        route_api_method: Some(bound),
                        ..self.session.route()
                    });
                }
                if self.session.allow_model_fallback && restore.healed_route.is_none() {
                    self.provider
                        .set_automatic_model_fallback_for(&model, self.session.route_api_method());
                }
                self.session
                    .sync_account_failover_from(self.provider.as_ref());
                if let Some(healed) = restore.healed_route {
                    logging::warn(&format!(
                        "Session {} route healed: '{}' -> '{}' (provider_key {:?} -> {:?})",
                        self.session.id(),
                        healed.stale_request,
                        restore.request,
                        self.session.provider_key(),
                        healed.provider_key,
                    ));
                    self.session.apply_route(crate::session::Route {
                        provider_key: healed.provider_key,
                        ..self.session.route()
                    });
                    self.session.apply_route(crate::session::Route {
                        route_api_method: healed.route_api_method,
                        ..self.session.route()
                    });
                }
                self.reconcile_explicit_provider_pin_route();
            }
            Err(_) if self.uses_local_provider() && self.upgrade_saved_model(&model).is_some() => {}
            Err(e) => {
                if self.uses_local_provider() && self.provider_model() != model {
                    self.unavailable_model = Some(model.clone());
                }
                logging::error(&format!(
                    "Failed to restore session model '{}': {}",
                    model, e
                ));
            }
        }
        self.restore_routed_key_account();
    }

    /// Binds the labelled API key routing last served this session with, if
    /// the session still runs on that key's provider.
    fn restore_routed_key_account(&mut self) {
        let Some(account) = self.session.routed_key_account().and_then(AccountId::parse) else {
            return;
        };
        let Some(label) = account.label() else {
            return;
        };
        let serving = self
            .provider
            .serving_api_key_account()
            .and_then(|serving| AccountId::parse(&serving));
        if serving.is_none_or(|serving| serving.provider() != account.provider()) {
            return;
        }
        if let Err(error) = self.provider.set_api_key_account(Some(label)) {
            logging::warn(&format!(
                "routing: could not restore {account} for {}: {error}",
                self.session.id()
            ));
        }
    }

    pub(super) fn reconcile_explicit_provider_pin_route(&mut self) {
        if self
            .provider
            .explicit_provider_pin_for_current_model()
            .is_some()
        {
            self.session.apply_route(crate::session::Route {
                model: Some(self.provider_model()),
                provider_key: Some("openrouter".to_string()),
                ..self.session.route()
            });
            self.session.pin_route("openrouter".to_string());
        }
    }

    /// Get the short/friendly name for this session (e.g., "fox")
    pub fn session_short_name(&self) -> Option<&str> {
        self.session.short_name.as_deref()
    }

    /// Replace the short/friendly name and persist it, so a resumed session
    /// keeps signing its swarm messages with it.
    pub fn set_session_short_name(&mut self, name: String) -> anyhow::Result<()> {
        if self.session.short_name.as_deref() == Some(name.as_str()) {
            return Ok(());
        }
        self.session.short_name = Some(name);
        self.session.save()
    }
}

impl Agent {
    /// Get the working directory for this session
    pub fn working_dir(&self) -> Option<&str> {
        self.session.working_dir()
    }

    pub fn is_canary(&self) -> bool {
        self.session.is_canary()
    }

    pub fn is_debug(&self) -> bool {
        self.session.is_debug()
    }

    pub fn set_debug(&mut self, is_debug: bool) {
        self.session.set_debug(is_debug);
        if let Err(err) = self.session.save() {
            logging::error(&format!("Failed to persist debug session state: {}", err));
        }
    }
}

impl Agent {
    /// Check whether memory features are enabled for this session.
    pub fn memory_enabled(&self) -> bool {
        self.memory_enabled && self.can_use_unmetered_provider()
    }

    /// Enable or disable memory features for this session.
    pub fn set_memory_enabled(&mut self, enabled: bool) {
        self.memory_enabled = enabled;
        if !enabled {
            crate::memory::clear_pending_memory(self.session.id());
        }
    }

    pub(super) fn can_use_unmetered_provider(&self) -> bool {
        match crate::server::harness_listener::federation::has_budget_binding(self.session.id()) {
            Ok(bound) => !bound,
            Err(error) => {
                logging::warn(&format!(
                    "Skipping provider sidecar: budget binding is unavailable: {error:#}"
                ));
                false
            }
        }
    }
}

impl Agent {
    /// Whether this session was created as a swarm worker. Persisted with the
    /// session, so a resumed or pre-existing worker is still recognized.
    pub(crate) fn is_swarm_worker(&self) -> bool {
        self.session.is_swarm_worker()
    }
}

#[cfg(test)]
mod output_tail_tests {
    use super::*;

    fn message(role: &str, content: serde_json::Value) -> StoredMessage {
        serde_json::from_value(serde_json::json!({
            "id": "message", "role": role, "content": content,
        }))
        .unwrap()
    }

    #[test]
    fn automatic_output_tail_excludes_tools_and_private_content() {
        let messages = vec![
            message(
                "assistant",
                serde_json::json!([{"type":"text", "text":"previous turn"}]),
            ),
            message(
                "user",
                serde_json::json!([{"type":"text", "text":"private user input"}]),
            ),
            message(
                "assistant",
                serde_json::json!([
                    {"type":"reasoning", "text":"private reasoning must not leak"},
                    {"type":"reasoning_trace", "text":"private trace must not leak"},
                    {"type":"text", "text":"Implemented the parser fix."},
                    {"type":"tool_result", "tool_use_id":"prior", "content":"private result must not leak"},
                    {"type":"tool_use", "id":"test", "name":"bash", "input":{"intent":"Run parser tests"}}
                ]),
            ),
            message(
                "user",
                serde_json::json!([{"type":"text", "text":"tool stdout must not leak"}]),
            ),
            message("assistant", serde_json::json!([])),
        ];
        assert_eq!(
            assistant_output_tail_after(&messages, 1).as_deref(),
            Some("Implemented the parser fix.")
        );
        assert_eq!(assistant_output_tail_after(&messages, messages.len()), None);
        assert_eq!(assistant_output_tail_after(&messages, usize::MAX), None);
    }

    #[test]
    fn automatic_output_tail_uses_only_latest_nonempty_assistant_response() {
        let messages = vec![
            message(
                "assistant",
                serde_json::json!([{"type":"text", "text":"first commentary"}]),
            ),
            message(
                "assistant",
                serde_json::json!([
                    {"type":"text", "text":"final commentary"},
                    {"type":"text", "text":"second paragraph"}
                ]),
            ),
            message(
                "assistant",
                serde_json::json!([
                    {"type":"text", "text":" \n\t"},
                    {"type":"tool_use", "id":"test", "name":"bash", "input":{}}
                ]),
            ),
        ];
        assert_eq!(
            assistant_output_tail_after(&messages, 0).as_deref(),
            Some("final commentary\n\nsecond paragraph")
        );
        assert_eq!(assistant_output_tail_after(&messages, 2), None);
    }

    #[test]
    fn automatic_output_tail_preserves_utf8_when_truncating_latest_response() {
        let long = format!("{}\nLATEST RESULT", "界🦀".repeat(3000));
        let messages = [message(
            "assistant",
            serde_json::json!([{"type":"text", "text":long}]),
        )];
        let tail = assistant_output_tail_after(&messages, 0).unwrap();
        assert_eq!(
            tail.chars().count(),
            jcode_swarm_core::MAX_SWARM_COMPLETION_REPORT_CHARS
        );
        assert!(tail.starts_with("[Earlier response text truncated by jcode.]"));
        assert!(tail.ends_with("LATEST RESULT"));
    }

    #[test]
    fn automatic_output_tail_preserves_leading_verdict() {
        let long = format!("**PASS**\n{}\nLATEST RESULT", "界🦀".repeat(3000));
        let messages = [message(
            "assistant",
            serde_json::json!([{"type":"text", "text":long}]),
        )];
        let tail = assistant_output_tail_after(&messages, 0).unwrap();
        assert_eq!(
            tail.chars().count(),
            jcode_swarm_core::MAX_SWARM_COMPLETION_REPORT_CHARS
        );
        assert!(tail.starts_with("PASS\n[Earlier response text truncated by jcode.]"));
        assert!(tail.ends_with("LATEST RESULT"));
    }
}
