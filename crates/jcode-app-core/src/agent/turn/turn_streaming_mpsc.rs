use super::messages::AttemptUsage;
use super::spawn_budget::WorkerBudget;
use super::streaming::{AttemptEnd, AttemptRecorder, NetworkRecoveryAction};
use super::turn_loop_policy::{FINISH_TOOL_REFUSAL, FinishPhase, FinishRequest};
use super::*;
use crate::turn_cancel_registry::StopIntent;
use jcode_base::egress::RequiredProxyUnavailable;

#[path = "streaming_mpsc/request.rs"]
mod stream_request_preparation;
#[path = "streaming_mpsc/boundary.rs"]
mod streamed_boundary;
#[path = "streaming_mpsc/tools.rs"]
mod streamed_tools;
use super::mcp_schema_retry::{McpSchemaRetries, SchemaNotice};
use streamed_tools::{StreamedToolRound, ToolRoundEnd};

impl AttemptUsage {
    fn live_event(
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

impl Agent {
    pub(super) async fn run_turn_streaming_from_boundary(
        &mut self,
        lease: &TurnLease,
        raw_event_tx: mpsc::UnboundedSender<ServerEvent>,
        unstarted: &[String],
    ) -> Result<()> {
        self.run_turn_streaming_from_boundary_inner(lease, raw_event_tx, unstarted)
            .await
    }

    async fn run_turn_streaming_from_boundary_inner(
        &mut self,
        lease: &TurnLease,
        raw_event_tx: mpsc::UnboundedSender<ServerEvent>,
        unstarted: &[String],
    ) -> Result<()> {
        self.validate_server_turn(lease)?;
        let event_tx =
            crate::stream_batching::BatchingSender::new(raw_event_tx, self.session.id().to_owned());
        let _runtime_activity =
            crate::runtime_activity::global().try_enter_session(self.session.id())?;
        self.ensure_session_lease()?;
        self.ensure_cache_protection_allows_request()?;
        let mut cache_turn =
            crate::cache_keepalive::Turn::begin(&self.session, self.registry.compaction());
        self.set_log_context();
        let usage_turn_id = self.model_usage_turn_id();
        self.provider.begin_turn(&usage_turn_id).await;
        // Mark this session as actively streaming for presence UIs (e.g. the
        // macOS menu bar indicator). Cleared automatically on every exit path.
        let _streaming_guard = crate::session::StreamingGuard::for_session(&self.session);
        // Register this turn's cancel signal in the process-global registry so
        // a cancel routed through *any* control handle for this session (even a
        // stale one built for a different agent object, e.g. after a
        // reattach/reload) aborts this in-flight stream immediately (issue #428).
        let turn_cancel_guard = crate::turn_cancel_registry::register_active_turn(
            self.session.id(),
            self.graceful_shutdown.clone(),
        );
        if unstarted.is_empty()
            && !self
                .resume_interrupted_ask(&event_tx, &turn_cancel_guard)
                .await?
        {
            return Ok(());
        }
        let trace = trace_enabled();
        let mut context_limit_retries = 0u32;
        let mut incomplete_continuations = 0u32;
        let mut empty_post_tool_continuations = 0u32;
        let mut fable_guardrail_reconsiderations = 0u32;
        let mut guardrail_retry_prompt = None;
        let mut consecutive_malformed_tool_rounds = 0u32;
        let mut receipts = super::streaming::ToolReceipts::default();
        let mut preview_omission_recorded = false;
        let mut network_recovery = crate::network_retry::NetworkRecoveryTracker::new();
        let mut schema_retries = McpSchemaRetries::default();
        let mut finish = FinishPhase::Open;
        let mut worker_budget = WorkerBudget::for_turn(&self.session, &turn_cancel_guard)?;
        let mut attempt_timings = Vec::new();

        if !unstarted.is_empty()
            && matches!(
                self.run_boundary_tools(
                    unstarted,
                    &lease.swarm_nudge,
                    &event_tx,
                    &turn_cancel_guard,
                    &mut consecutive_malformed_tool_rounds
                )
                .await?,
                ToolRoundEnd::TurnOver
            )
        {
            return Ok(());
        }

        'turn_loop: loop {
            schema_retries.begin_attempt();
            self.ensure_creation_policy_provider()?;
            // Retries and continuations must also honor cancellation (#732).
            if turn_cancel_guard.stop_intent() == StopIntent::Abort
                || lease.was_interrupted(&self.graceful_shutdown)
            {
                logging::info("Cancel observed at turn-loop head - not starting another request");
                break;
            }
            if let Some(block) = self.session.migration_lease_block() {
                logging::info(&format!(
                    "Session migrated mid-turn - stopping local turn loop: {block}"
                ));
                break;
            }
            if !self.wait_at_rollout_boundary(&[]).await? {
                break;
            }
            let budget_notice = worker_budget.before_round(&mut self.session)?;
            if !self
                .prepare_worker_request_boundary(Some(&event_tx), &turn_cancel_guard)
                .await?
            {
                break;
            }
            let finish_request = finish.start(&turn_cancel_guard);
            let finish_mode = finish_request.as_ref().map(|(mode, _)| *mode);
            let tools_forbidden = finish_mode == Some(FinishRequest::NoTools);
            self.apply_pending_reasoning_effort();
            self.log_unrecorded_setting_changes();
            self.ensure_session_speed()?;
            let (tools, split_prompt, messages) = self.prepare_stream_request(&event_tx).await?;
            if self.provider.owns_agent_loop() && messages.is_empty() {
                break;
            }
            let tools = if tools_forbidden && !self.provider.supports_tool_choice_none() {
                ToolSnapshot::default()
            } else {
                tools
            };

            let messages =
                crate::message::video::request_snapshot(messages, self.provider.as_ref())?;
            let messages: std::sync::Arc<[Message]> = messages.into();
            let memory_pending = if self.provider.owns_agent_loop() {
                None
            } else {
                self.build_memory_prompt_nonblocking_shared(
                    std::sync::Arc::clone(&messages),
                    Some(std::sync::Arc::new({
                        let event_tx = event_tx.unbatched();
                        move |event| {
                            event_tx.send(event);
                        }
                    })),
                )
            };
            self.log_prompt_prefix_accounting(&split_prompt, &tools);

            // `messages` now owns the provider-facing request snapshot. Do not
            // retain the session's second, derived copy for the entire network
            // wait and response stream.
            self.session.release_provider_messages_cache();

            let mut messages_with_memory: Vec<Message> = messages.iter().cloned().collect();
            let mut ephemeral_memory = None;
            if let Some(memory) = memory_pending.as_ref()
                && let Some((message, persisted)) =
                    self.prepare_memory_injection_message(&messages, memory)
            {
                let _ = event_tx.send(Self::memory_injected_event(memory));
                if persisted {
                    messages_with_memory.push(message);
                } else {
                    // An opted-out recall is absent from the next request, so
                    // it must not carry a provider cache marker.
                    ephemeral_memory = Some(message.into_request_only());
                }
            }
            if let Some(notice) = (self.memory_enabled && !self.provider.owns_agent_loop())
                .then(crate::subscription_notice::take)
                .flatten()
            {
                crate::subscription_notice::show_upgrade_card(&notice, self.session.id());
                let reminder = self.append_model_reminder(&Self::plan_limit_reminder(&notice));
                self.persist_session_best_effort("plan-limit reminder");
                messages_with_memory.push(reminder);
            }
            if finish_mode.is_none()
                && guardrail_retry_prompt.is_none()
                && budget_notice.is_none()
                && let Some(reminder) = self.stage_reminder(&tools)
            {
                messages_with_memory.push(reminder);
            }
            self.record_client_cache_request(&messages_with_memory);

            let durable_message_count = messages_with_memory.len();
            messages_with_memory.extend(ephemeral_memory);
            messages_with_memory.extend(guardrail_retry_prompt.take());
            messages_with_memory
                .extend(budget_notice.map(|notice| Message::user(&notice).into_request_only()));
            messages_with_memory.extend(finish_request.map(|(_, message)| message));
            if let Some(mut nudge) =
                super::messages::trailing_assistant_nudge(&messages_with_memory)
            {
                nudge.timestamp = None;
                messages_with_memory.push(nudge.into_request_only());
            }
            let prompt_has_recent_tool_result =
                Self::messages_end_with_tool_result(&messages_with_memory);

            if !self.wait_at_rollout_boundary(&[]).await? {
                break;
            }

            logging::debug_lazy(|| {
                format!(
                    "API call starting: {} messages, {} tools",
                    messages_with_memory.len(),
                    tools.len()
                )
            });
            let cache_breaker_route = self.cache_breaker_route();
            let api_start = Instant::now();

            let stamped = (crate::config::config().features.message_timestamps
                && !self.provider.owns_agent_loop())
            .then(|| Message::with_timestamps(&messages_with_memory));
            let send_messages = stamped.as_deref().unwrap_or(&messages_with_memory);
            let deferred_references = self.deferred_tool_references(send_messages);
            let Some(mut usage_recorder) = self
                .prepare_provider_attempt(&worker_budget, send_messages, &tools, &split_prompt)
                .await?
            else {
                break;
            };
            let provider = Arc::clone(&self.provider);
            // Capture the model id the request was issued with. A provider may
            // transparently switch models mid-request (e.g. Anthropic's retired
            // `claude-fable-5` falls back to `claude-opus-4-8`). When that
            // happens the provider mutates its own model state, but the session
            // and clients still believe they are on the originally requested
            // model. Compare against this after the stream so we can emit a
            // `ModelChanged` and resync the UI/context-limit.
            let model_at_request_start = provider.model().to_string();
            let credential_at_request_start = provider.active_resolved_credential();
            let oauth_account_label_at_request_start = provider.serving_oauth_account_label();
            let serving_identity = || {
                (
                    provider.active_resolved_credential(),
                    provider.serving_oauth_account_label(),
                    crate::provider_identity::provider_oauth_email(provider.as_ref()),
                    crate::provider_identity::provider_oauth_masked_email(provider.as_ref()),
                )
            };
            let mut reported_identity = serving_identity();
            let publish_upstream = |provider, model, auth_method| {
                if event_tx
                    .send(ServerEvent::UpstreamProvider {
                        provider,
                        model,
                        auth_method,
                    })
                    .is_err()
                {
                    crate::logging::debug("Serving route observer disconnected");
                }
            };
            let publish_identity = |model, identity| {
                let (
                    resolved_credential,
                    provider_oauth_account_label,
                    provider_oauth_email,
                    provider_oauth_masked_email,
                ) = identity;
                if event_tx
                    .send(ServerEvent::ModelChanged {
                        id: 0,
                        model,
                        provider_name: Some(provider.display_name()),
                        context_window: Some(provider.context_window() as u64),
                        error: None,
                        resolved_credential,
                        provider_oauth_email,
                        provider_oauth_masked_email,
                        provider_oauth_account_label,
                        reasoning_effort: provider.reasoning_effort(),
                    })
                    .is_err()
                {
                    logging::debug("Client disconnected before the serving identity update");
                }
            };
            let resume_session_id = self.provider_session_id.clone();
            self.last_status_detail = None;
            let request_id = usage_recorder
                .request_id()
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let kv_request = self.stream_cache_request_event(
                send_messages,
                durable_message_count,
                &tools,
                &split_prompt,
            );
            self.begin_kv_cache_monitor_request_for(
                &kv_request,
                &model_at_request_start,
                send_messages,
            );
            if let Err(error) = event_tx.send(kv_request) {
                logging::debug(&format!("KV request event receiver disconnected: {error}"));
            }
            let mut usage = AttemptUsage::for_agent(self);
            let mut keepalive = stream_keepalive_ticker();
            let hosted = crate::serverless_client::continuity::Tracking::new(
                &self.session,
                provider.name(),
                lease.hosted.as_ref(),
            )?;
            let cache_capture = cache_turn
                .as_ref()
                .map(crate::cache_keepalive::Turn::request);
            let mut attempt = AttemptRecorder::new(&mut attempt_timings, &turn_cancel_guard);
            let (mut stream, mut canonical_input) = {
                provider.set_session_id(self.session.id());
                provider.set_soft_interrupt_queue(self.soft_interrupt_queue());
                let request_polled = std::sync::atomic::AtomicBool::new(false);
                use std::sync::atomic::Ordering::Relaxed;
                let mut complete_future =
                    std::pin::pin!(super::cache_request::capture_canonical_input(
                        jcode_provider_core::cache_keepalive::Capture::scope(
                            cache_capture.clone(),
                            worker_budget.request_scope(&self.session).run(
                                jcode_provider_core::with_account_limit_fail_fast(
                                    self.routing_fail_fast_limits,
                                    jcode_provider_core::with_tools_forbidden(
                                        tools_forbidden,
                                        async {
                                            request_polled.store(true, Relaxed);
                                            hosted
                                                .bind(provider.complete_split(
                                                    send_messages,
                                                    &tools,
                                                    &split_prompt.static_part,
                                                    &split_prompt.dynamic_part,
                                                    resume_session_id.as_deref(),
                                                ))
                                                .await
                                        }
                                    ),
                                ),
                            )
                        )
                    ));
                loop {
                    tokio::select! {
                        _ = keepalive.tick() => {
                            send_stream_keepalive_mpsc(&event_tx.unbatched());
                        }
                        _ = self.graceful_shutdown.notified() => {
                            self.finish_attempt(&mut usage_recorder, if request_polled.load(Relaxed) {
                                AttemptEnd::stream_finished(false, true)
                            } else {
                                AttemptEnd::NotSent
                            });
                            logging::info(
                                "Graceful shutdown/cancel before API stream opened - stopping turn",
                            );
                            return Ok(());
                        }
                        (result, canonical_input) = &mut complete_future => {
                            self.sync_bound_account_route();
                            match result {
                                Ok(stream) => break (stream, canonical_input),
                                Err(e) if self.provider.owns_agent_loop() => {
                                    self.checkpoint_relay_error(&crate::util::format_error_chain(&e));
                                    return Err(e);
                                }
                                Err(e) if self.provider.handles_tools_internally() => {
                                    return Err(e.context(crate::network_retry::INFERENCE_NO_REPLAY));
                                }
                                Err(e) => {
                                    attempt.stop();
                                    if let Some(proxy) = RequiredProxyUnavailable::from_error(&e) {
                                        self.finish_attempt(&mut usage_recorder, AttemptEnd::NotSent);
                                        if self.wait_for_egress_mpsc(proxy, false, &event_tx).await {
                                            continue 'turn_loop;
                                        }
                                        return Ok(());
                                    }
                                    self.finish_attempt(&mut usage_recorder, AttemptEnd::error(&e, false));
                                    let err_chain = crate::util::format_error_chain(&e);
                                    if self.retry_rejected_mcp_schema(
                                        &mut schema_retries, &err_chain, &tools, &deferred_references,
                                        SchemaNotice::Stream(&event_tx),
                                    ) {
                                        continue 'turn_loop;
                                    }
                                    if self.try_auto_compact_after_context_limit(&err_chain) {
                                        self.record_failed_account_route(&err_chain);
                                        context_limit_retries += 1;
                                        if context_limit_retries > Self::MAX_CONTEXT_LIMIT_RETRIES {
                                            logging::warn(
                                                "Context-limit compaction retry limit reached; giving up",
                                            );
                                            let _ = event_tx.send(ServerEvent::TurnStopped {
                                                reason: crate::protocol::TurnStopReason::LimitReached,
                                                message: format!("Context limit exceeded after {} compaction retries", Self::MAX_CONTEXT_LIMIT_RETRIES),
                                                provider_stop_reason: None,
                                            });
                                            return Err(anyhow::anyhow!(
                                                "Context limit exceeded after {} compaction retries",
                                                Self::MAX_CONTEXT_LIMIT_RETRIES
                                            ));
                                        }
                                        let _ = event_tx.send(self.take_recovery_compaction_event());
                                        continue 'turn_loop;
                                    }
                                    if let Some(reason) =
                                        crate::network_retry::classify_network_interruption(
                                            e.as_ref(),
                                        )
                                    {
                                        match self
                                            .wait_for_network_recovery_mpsc(
                                                &mut network_recovery,
                                                &reason,
                                                &err_chain,
                                                false,
                                                false,
                                                &event_tx,
                                            )
                                            .await
                                        {
                                            NetworkRecoveryAction::Retry => continue 'turn_loop,
                                            NetworkRecoveryAction::Cancelled => return Ok(()),
                                            NetworkRecoveryAction::GiveUp => {}
                                        }
                                    }
                                    self.record_failed_account_route(&err_chain);
                                    return Err(e);
                                }
                            }
                        }
                    }
                }
            };

            drop(stamped);
            drop(messages_with_memory);
            drop(memory_pending);
            drop(messages);
            drop(split_prompt);

            logging::debug_lazy(|| {
                format!(
                    "API stream opened in {:.2}s",
                    api_start.elapsed().as_secs_f64()
                )
            });
            Agent::log_agent_provider_stream_lifecycle(
                logging::LogLevel::Debug,
                self,
                "stream_opened",
                api_start,
                || vec![("mode", "mpsc".to_string())],
            );

            let mut text_content = String::new();
            // Inline swarm worker output tap: publish a throttled tail of the
            // in-progress assistant text to the bus so a coordinator can render
            // a live inline gallery viewport.
            let inline_output_tap = self.inline_output_tap();
            let mut inline_tap_last = Instant::now()
                .checked_sub(std::time::Duration::from_millis(1000))
                .unwrap_or_else(Instant::now);
            // Throttled "this session is alive" marks while tokens stream, so
            // swarm status can distinguish a busy worker from a dead one
            // without paying a registry lock per token.
            let mut activity_mark_last = Instant::now()
                .checked_sub(std::time::Duration::from_secs(10))
                .unwrap_or_else(Instant::now);
            let mut tool_calls: Vec<ToolCall> = Vec::new();
            let mut tool_start_order = HashMap::new();
            let mut refused_native_tool = false;
            let mut current_tool: Option<String> = None;
            let mut streaming_tools: HashMap<String, (ToolCall, String)> = HashMap::new();
            let mut generated_image_contexts: Vec<Vec<ContentBlock>> = Vec::new();
            let mut last_published_usage = None;
            let mut cache_write_ttls = None;
            let mut serving_auth = None;
            let mut saw_message_end = false;
            let mut openai_ws_delta = false;
            let mut openai_ws_reconnected = false;
            let mut executed_native_tool = false;
            let mut retry_after_network_recovery = false;
            let mut stop_reason: Option<String> = None;
            let mut reported_model = None;
            let mut sdk_tool_results: std::collections::HashMap<String, (String, bool)> =
                std::collections::HashMap::new();
            let provider_name = self.provider.name().to_string();
            let store_reasoning_content = !self.provider.relays_remote_agent_activity()
                && crate::provider::stores_reasoning_content_for_context(&provider_name);
            let mut reasoning =
                crate::message::TurnReasoning::new(&provider_name, store_reasoning_content);
            // Whether a live reasoning region is currently streaming to the client.
            // Raw reasoning deltas are sent as `ReasoningDelta`; the client owns the
            // dim/italic styling and live partial-line rendering. We close the region
            // (via `ReasoningDone`) before real output or a tool call begins.
            let mut reasoning_open = false;
            // Last time hidden (non-displayed) reasoning activity was relayed
            // to clients as a keepalive; throttles issue #451 keepalives.
            let mut hidden_activity_last = Instant::now();
            // Provider-executed tool items (e.g. native web search), stored
            // verbatim at their position in the response for exact replay.
            let mut provider_native_items =
                jcode_message_types::provider_native::ProviderNativeItems::default();
            let mut provider_native_tracker =
                jcode_message_types::provider_native::ProviderNativeTracker::default();
            let mut openai_native_compaction: Option<(String, usize, Option<u64>, String)> = None;
            // The previous request's input plus output is what the provider
            // last measured. jcode's local estimate can overcount it by a
            // third on long OpenAI sessions, so prefer the measured size when the
            // provider compacts this request.
            let provider_context_before_request = (self.last_usage.input_tokens > 0).then(|| {
                self.effective_context_tokens_from_usage(
                    self.last_usage.input_tokens,
                    self.last_usage.cache_read_input_tokens,
                    self.last_usage.cache_creation_input_tokens,
                )
                .saturating_add(self.last_usage.output_tokens)
            });
            let mut tool_id_to_name: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();

            let mut retry_after_compaction = false;
            let mut keepalive = stream_keepalive_ticker();
            loop {
                let next_event = std::pin::pin!(stream.next());
                let event = tokio::select! {
                    _ = keepalive.tick() => {
                        send_stream_keepalive_mpsc(&event_tx.unbatched());
                        continue;
                    }
                    _ = async {
                        match event_tx.deadline() {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        event_tx.flush();
                        continue;
                    }
                    _ = self.graceful_shutdown.notified() => {
                        Agent::log_agent_provider_stream_lifecycle(
                            logging::LogLevel::Warn,
                            self,
                            "stream_cancelled",
                            api_start,
                            || vec![
                                ("mode", "mpsc".to_string()),
                                ("reason", "graceful_shutdown".to_string()),
                            ],
                        );
                        logging::info(
                            "Graceful shutdown/cancel while waiting for API stream event - stopping stream",
                        );
                        break;
                    }
                    event = next_event => event,
                };

                if activity_mark_last.elapsed() >= std::time::Duration::from_secs(2) {
                    activity_mark_last = Instant::now();
                    crate::session_metrics::record_activity(self.session.id());
                }
                let Some(event) = event else {
                    attempt.stop();
                    if !saw_message_end {
                        self.finish_stream_attempt(&mut usage_recorder, false);
                    }
                    Agent::log_agent_provider_stream_lifecycle(
                        if saw_message_end {
                            logging::LogLevel::Debug
                        } else {
                            logging::LogLevel::Warn
                        },
                        self,
                        "stream_eof",
                        api_start,
                        || {
                            vec![
                                ("mode", "mpsc".to_string()),
                                ("saw_message_end", saw_message_end.to_string()),
                            ]
                        },
                    );
                    let has_partial_output = !text_content.is_empty()
                        || !tool_calls.is_empty()
                        || !streaming_tools.is_empty()
                        || reasoning_open
                        || reasoning.text_len() != 0
                        || !provider_native_items.is_empty();
                    if !saw_message_end
                        && !self.provider.owns_agent_loop()
                        && !executed_native_tool
                        && !self.provider.handles_tools_internally()
                        && !self.is_graceful_shutdown()
                    {
                        match self
                            .wait_for_network_recovery_mpsc(
                                &mut network_recovery,
                                "stream ended unexpectedly without message completion",
                                "stream EOF before message_end",
                                true,
                                has_partial_output,
                                &event_tx,
                            )
                            .await
                        {
                            NetworkRecoveryAction::Retry => {
                                retry_after_network_recovery = true;
                                break;
                            }
                            NetworkRecoveryAction::Cancelled => return Ok(()),
                            NetworkRecoveryAction::GiveUp => {}
                        }
                    }
                    break;
                };
                if let Some(error) = schema_retries.stream_failure(&event)
                    && self.retry_rejected_mcp_schema(
                        &mut schema_retries,
                        &error,
                        &tools,
                        &deferred_references,
                        SchemaNotice::Stream(&event_tx),
                    )
                {
                    attempt.stop();
                    self.finish_attempt(
                        &mut usage_recorder,
                        AttemptEnd::stream_status(&error, true),
                    );
                    continue 'turn_loop;
                }
                let event = match self.prepare_stream_item(
                    event,
                    executed_native_tool || saw_message_end,
                    &mut text_content,
                    &mut tool_calls,
                    &mut sdk_tool_results,
                    Some(&event_tx),
                ) {
                    Ok(event) => event,
                    Err(e)
                        if self.provider.owns_agent_loop()
                            || self.provider.relays_remote_agent_activity() =>
                    {
                        attempt.stop();
                        self.finish_attempt(&mut usage_recorder, AttemptEnd::error(&e, true));
                        self.checkpoint_relay_error(&crate::util::format_error_chain(&e));
                        return Err(e);
                    }
                    Err(e) => {
                        attempt.stop();
                        self.finish_attempt(&mut usage_recorder, AttemptEnd::error(&e, true));
                        let err_str = crate::util::format_error_chain(&e);
                        if self.try_auto_compact_after_context_limit(&err_str) {
                            self.record_failed_account_route(&err_str);
                            Agent::log_agent_provider_stream_lifecycle(
                                logging::LogLevel::Warn,
                                self,
                                "stream_error_retry_after_compaction",
                                api_start,
                                || {
                                    vec![
                                        ("mode", "mpsc".to_string()),
                                        ("error", err_str.clone()),
                                        (
                                            "context_limit_retries",
                                            (context_limit_retries + 1).to_string(),
                                        ),
                                    ]
                                },
                            );
                            context_limit_retries += 1;
                            if context_limit_retries > Self::MAX_CONTEXT_LIMIT_RETRIES {
                                logging::warn(
                                    "Context-limit compaction retry limit reached; giving up",
                                );
                                let _ = event_tx.send(ServerEvent::TurnStopped {
                                    reason: crate::protocol::TurnStopReason::LimitReached,
                                    message: format!(
                                        "Context limit exceeded after {} compaction retries",
                                        Self::MAX_CONTEXT_LIMIT_RETRIES
                                    ),
                                    provider_stop_reason: None,
                                });
                                return Err(anyhow::anyhow!(
                                    "Context limit exceeded after {} compaction retries",
                                    Self::MAX_CONTEXT_LIMIT_RETRIES
                                ));
                            }
                            retry_after_compaction = true;
                            if !text_content.is_empty()
                                || !tool_calls.is_empty()
                                || !streaming_tools.is_empty()
                                || reasoning_open
                                || reasoning.text_len() != 0
                            {
                                let _ = event_tx.send(ServerEvent::RetryRollback {
                                    attempt: context_limit_retries + 1,
                                    max: Self::MAX_CONTEXT_LIMIT_RETRIES + 1,
                                });
                            }
                            let _ = event_tx.send(self.take_recovery_compaction_event());
                            break;
                        }
                        if let Some(proxy) = RequiredProxyUnavailable::from_error(&e) {
                            if !executed_native_tool && !saw_message_end {
                                let partial = !text_content.is_empty()
                                    || !tool_calls.is_empty()
                                    || !streaming_tools.is_empty()
                                    || reasoning_open
                                    || reasoning.text_len() != 0
                                    || !provider_native_items.is_empty();
                                if self.wait_for_egress_mpsc(proxy, partial, &event_tx).await {
                                    retry_after_network_recovery = true;
                                    break;
                                }
                                return Ok(());
                            }
                            return Err(e);
                        }
                        if !executed_native_tool
                            && !saw_message_end
                            && let Some(reason) = self.stream_interruption(&e)
                        {
                            let has_partial_output = !text_content.is_empty()
                                || !tool_calls.is_empty()
                                || !streaming_tools.is_empty()
                                || reasoning_open
                                || reasoning.text_len() != 0
                                || !provider_native_items.is_empty();
                            match self
                                .wait_for_network_recovery_mpsc(
                                    &mut network_recovery,
                                    &reason,
                                    &err_str,
                                    false,
                                    has_partial_output,
                                    &event_tx,
                                )
                                .await
                            {
                                NetworkRecoveryAction::Retry => {
                                    retry_after_network_recovery = true;
                                    break;
                                }
                                NetworkRecoveryAction::Cancelled => return Ok(()),
                                NetworkRecoveryAction::GiveUp => {}
                            }
                        }
                        self.record_failed_account_route(&err_str);
                        Agent::log_agent_provider_stream_lifecycle(
                            logging::LogLevel::Error,
                            self,
                            "stream_error",
                            api_start,
                            || vec![("mode", "mpsc".to_string()), ("error", err_str)],
                        );
                        return Err(if executed_native_tool {
                            e.context(UncheckpointedNativeTool)
                                .context(crate::network_retry::INFERENCE_NO_REPLAY)
                        } else {
                            e
                        });
                    }
                };

                attempt.observe(&event);
                receipts.observe(&event, saw_message_end)?;
                executed_native_tool |= crate::network_retry::stream_event_commits_work(&event);
                let input_tool_id = match &event {
                    StreamEvent::ToolInputDeltaFor { id, .. }
                    | StreamEvent::ToolUseEndFor { id } => Some(id.clone()),
                    _ => current_tool.clone(),
                };
                match event {
                    StreamEvent::ThinkingStart => {
                        if reasoning_open {
                            reasoning_open = false;
                            let _ = event_tx.send(ServerEvent::ReasoningDone {
                                duration_secs: None,
                            });
                        }
                        // Reasoning tokens are counted in provider output usage even when
                        // `display.show_thinking` hides the text. Let remote clients start
                        // their TPS timer without forcing hidden reasoning into the transcript.
                        let _ = event_tx.send(ServerEvent::ConnectionPhase {
                            phase: crate::message::ConnectionPhase::Streaming.to_string(),
                        });
                    }
                    StreamEvent::ThinkingEnd => {
                        reasoning.finish_block(&mut provider_native_items, text_content.len());
                    }
                    StreamEvent::ThinkingSignatureDelta(signature) => {
                        reasoning.push_signature(&signature);
                    }
                    StreamEvent::ThinkingDelta(thinking_text) => {
                        // Always stream reasoning to clients. Whether to *render*
                        // it is a per-client presentation choice (the TUI keys off
                        // `display.reasoning_display`, the desktops off their own
                        // mode); gating it here would let one shared daemon config
                        // decide what every attached client is allowed to see.
                        if !thinking_text.is_empty() {
                            reasoning_open = true;
                            let _ = event_tx.send(ServerEvent::ReasoningDelta {
                                text: thinking_text.clone(),
                            });
                        } else if hidden_activity_last.elapsed()
                            >= std::time::Duration::from_secs(5)
                        {
                            // An empty delta carries provider activity but no
                            // event, so a long silent thinking phase would look
                            // identical to a dead connection and the client stall
                            // guard would cancel a healthy stream (issue #451).
                            hidden_activity_last = Instant::now();
                            send_stream_keepalive_mpsc(&event_tx.unbatched());
                        }
                        // Always capture reasoning text so it can be persisted as a
                        // history-only trace, regardless of provider replay support.
                        reasoning.push_text(&thinking_text);
                    }
                    StreamEvent::ThinkingDone { duration_secs } => {
                        if reasoning_open {
                            reasoning_open = false;
                            let _ = event_tx.send(ServerEvent::ReasoningDone {
                                duration_secs: Some(duration_secs),
                            });
                        }
                    }
                    StreamEvent::TextDone => {
                        provider_native_items.finish_text(text_content.len());
                        let _ = event_tx.send(ServerEvent::TextDone);
                    }
                    StreamEvent::TextSuffixReplace { old_text, new_text } => {
                        if provider_native_items.replace_text_suffix(
                            &mut text_content,
                            &old_text,
                            &new_text,
                        ) {
                            if inline_output_tap {
                                self.inline_output.set_live(&text_content);
                                self.publish_inline_tail();
                            }
                            let _ = event_tx
                                .send(ServerEvent::TextSuffixReplace { old_text, new_text });
                        }
                    }
                    StreamEvent::ProviderNative { provider, item } => {
                        if reasoning_open {
                            reasoning_open = false;
                            let _ = event_tx.send(ServerEvent::ReasoningDone {
                                duration_secs: None,
                            });
                        }
                        use jcode_message_types::provider_native::{
                            PROVIDER_NATIVE_OPENAI, provider_native_display,
                        };
                        if let Some(display) = provider_native_display(&provider, &item) {
                            let already_open = provider_native_tracker.is_started(&display.id);
                            let display = provider_native_tracker.track_display(display);
                            if !already_open {
                                let _ = event_tx.send(ServerEvent::ToolStart {
                                    id: display.id.clone(),
                                    name: display.name.clone(),
                                });
                                tool_id_to_name.insert(display.id.clone(), display.name.clone());
                            }
                            // ToolInput is append-only and ToolExec closes the argument
                            // stream. OpenAI's added snapshot is a timing signal, not
                            // the authoritative input. Anthropic sends input at start.
                            let input_ready = if provider == PROVIDER_NATIVE_OPENAI {
                                display.output.is_some()
                            } else {
                                !already_open
                            };
                            if input_ready {
                                if let Some(input) = display.input
                                    && !input.is_null()
                                    && !input.as_object().is_some_and(|o| o.is_empty())
                                {
                                    let _ = event_tx.send(ServerEvent::ToolInput {
                                        id: Some(display.id.clone()),
                                        delta: input.to_string(),
                                    });
                                }
                                let _ = event_tx.send(ServerEvent::ToolExec {
                                    id: display.id.clone(),
                                    name: display.name.clone(),
                                });
                            }
                            if let Some(output) = display.output {
                                let _ = event_tx.send(ServerEvent::ToolDone {
                                    memory: None,
                                    codemode: None,
                                    ask: None,
                                    id: display.id,
                                    name: display.name,
                                    output,
                                    error: display
                                        .is_error
                                        .then(|| "Provider tool error".to_string()),
                                });
                            }
                        }
                        provider_native_items.push(text_content.len(), provider, item);
                    }
                    StreamEvent::TextDelta(text) => {
                        // Close any open reasoning region before real output so the
                        // answer renders as a normal paragraph rather than as reasoning.
                        if reasoning_open && !text.trim().is_empty() {
                            reasoning_open = false;
                            let _ = event_tx.send(ServerEvent::ReasoningDone {
                                duration_secs: None,
                            });
                        }
                        text_content.push_str(&text);
                        if inline_output_tap {
                            self.inline_output.set_live(&text_content);
                            if inline_tap_last.elapsed() >= std::time::Duration::from_millis(200) {
                                inline_tap_last = Instant::now();
                                self.publish_inline_tail();
                            }
                        }
                        let _ = event_tx.send(ServerEvent::TextDelta { text: text.clone() });
                        if self.is_graceful_shutdown() {
                            logging::info(
                                "Graceful shutdown during streaming - checkpointing partial response",
                            );
                            let marker = if turn_cancel_guard.interruption_reason()
                                == Some(crate::turn_cancel_registry::TurnInterruptionReason::Reload)
                            {
                                super::reload_resume::RELOAD_INTERRUPTED_MARKER
                            } else {
                                "\n\n[generation cancelled by the user]"
                            };
                            let _ = event_tx.send(ServerEvent::TextDelta {
                                text: marker.to_string(),
                            });
                            text_content.push_str(marker);
                            break;
                        }
                    }
                    StreamEvent::ToolUseStart { id, name } => {
                        if streaming_tools
                            .get(&id)
                            .is_some_and(|(tc, _)| tc.name == name)
                        {
                            continue;
                        }
                        anyhow::ensure!(
                            !streaming_tools.contains_key(&id)
                                && !tool_calls.iter().any(|tool: &ToolCall| tool.id == id),
                            "{}: duplicate tool ID",
                            crate::network_retry::INFERENCE_NO_REPLAY
                        );
                        if reasoning_open {
                            reasoning_open = false;
                            let _ = event_tx.send(ServerEvent::ReasoningDone {
                                duration_secs: None,
                            });
                        }
                        let _ = event_tx.send(ServerEvent::ToolStart {
                            id: id.clone(),
                            name: name.clone(),
                        });
                        tool_id_to_name.insert(id.clone(), name.clone());
                        let next_order = tool_start_order.len();
                        tool_start_order.entry(id.clone()).or_insert(next_order);
                        current_tool = Some(id.clone());
                        streaming_tools.entry(id.clone()).or_insert_with(|| {
                            (
                                ToolCall {
                                    id,
                                    name,
                                    input: serde_json::Value::Null,
                                    intent: None,
                                    thought_signature: None,
                                },
                                String::new(),
                            )
                        });
                    }
                    StreamEvent::ToolInputDelta(delta)
                    | StreamEvent::ToolInputDeltaFor { delta, .. } => {
                        let _ = event_tx.send(ServerEvent::ToolInput {
                            id: input_tool_id.clone(),
                            delta: delta.clone(),
                        });
                        if let Some((_, input)) = input_tool_id
                            .as_ref()
                            .and_then(|id| streaming_tools.get_mut(id))
                        {
                            input.push_str(&delta);
                        }
                    }
                    StreamEvent::ToolUseEnd | StreamEvent::ToolUseEndFor { .. } => {
                        if let Some((mut tool, current_tool_input)) = input_tool_id
                            .as_ref()
                            .and_then(|id| streaming_tools.remove(id))
                        {
                            tool.input =
                                ToolCall::parse_streamed_input_to_object(&current_tool_input);
                            tool.refresh_intent_from_input();

                            let _ = event_tx.send(ServerEvent::ToolExec {
                                id: tool.id.clone(),
                                name: tool.name.clone(),
                            });

                            tool_calls.push(tool);
                            if current_tool == input_tool_id {
                                current_tool = None;
                            }
                        }
                    }
                    StreamEvent::ToolUseSignatureFor { id, signature } => {
                        if !signature.is_empty() {
                            if let Some((tool, _)) = streaming_tools.get_mut(&id) {
                                tool.thought_signature = Some(signature);
                            } else if let Some(tool) =
                                tool_calls.iter_mut().find(|tool| tool.id == id)
                            {
                                tool.thought_signature = Some(signature);
                            }
                        }
                    }
                    StreamEvent::ToolUseSignature(signature) => {
                        // Attach Gemini 3 thought signature to the most recent
                        // tool call so it can be persisted and replayed.
                        if let Some(tool) = tool_calls.last_mut()
                            && !signature.is_empty()
                        {
                            tool.thought_signature = Some(signature);
                        }
                    }
                    StreamEvent::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } => {
                        let tool_name = tool_id_to_name
                            .get(&tool_use_id)
                            .cloned()
                            .unwrap_or_default();
                        let _ = event_tx.send(ServerEvent::ToolDone {
                            memory: None,
                            codemode: None,
                            ask: None,
                            id: tool_use_id.clone(),
                            name: tool_name,
                            output: content.clone(),
                            error: if is_error {
                                Some("Tool error".to_string())
                            } else {
                                None
                            },
                        });
                        sdk_tool_results.insert(tool_use_id, (content, is_error));
                        self.checkpoint_receipts(
                            &mut text_content,
                            &mut tool_calls,
                            &mut sdk_tool_results,
                            Some(&event_tx),
                        )?;
                    }
                    StreamEvent::GeneratedImage {
                        id,
                        path,
                        metadata_path,
                        output_format,
                        revised_prompt,
                    } => {
                        let rendered_image = crate::message::generated_image_rendered_image(
                            &id,
                            &path,
                            &output_format,
                        );
                        if self.provider.supports_image_input() {
                            if let Some(blocks) =
                                crate::message::generated_image_visual_context_blocks(
                                    &path,
                                    metadata_path.as_deref(),
                                    &output_format,
                                    revised_prompt.as_deref(),
                                )
                            {
                                generated_image_contexts.push(blocks);
                            } else {
                                crate::logging::warn(&format!(
                                    "Generated image was not attached as visual context: {}",
                                    path
                                ));
                            }
                        }
                        let _ = event_tx.send(ServerEvent::GeneratedImage {
                            id,
                            path,
                            metadata_path,
                            output_format,
                            revised_prompt,
                        });
                        if let Some(image) = rendered_image {
                            let _ = event_tx.send(ServerEvent::SidePaneImages {
                                session_id: self.session.id().to_owned(),
                                images: vec![image],
                            });
                        }
                    }
                    StreamEvent::CacheWriteTtls(ttls) => cache_write_ttls = Some(ttls),
                    StreamEvent::InputIncludesCache(inclusive) => usage.observe_layout(inclusive),
                    StreamEvent::MeteredCost(nanos) => usage.observe_cost(nanos),
                    StreamEvent::TokenUsage {
                        input_tokens,
                        output_tokens,
                        cache_read_input_tokens,
                        cache_creation_input_tokens,
                    } => {
                        let accepted = usage.observe(
                            &mut usage_recorder,
                            input_tokens,
                            output_tokens,
                            cache_read_input_tokens,
                            cache_creation_input_tokens,
                        );
                        // Don't hold output updates until the provider reports
                        // its prompt. Use the same wire zero as the final flush,
                        // never a previous request's context or session totals.
                        if accepted && usage.has_output() {
                            // A model-only terminal can invalidate a progress or
                            // prior-turn account. Do not lag the usage snapshot.
                            if usage.mirror {
                                let identity = serving_identity();
                                if identity != reported_identity {
                                    reported_identity = identity;
                                    publish_identity(provider.model(), reported_identity.clone());
                                }
                            }
                            let budget = self.effective_context_budget().await;
                            if event_tx
                                .send(
                                    usage.live_event(
                                        budget,
                                        usage.counters()[1]
                                            .and_then(|output| attempt.output_tps_milli(output)),
                                        cache_write_ttls,
                                    ),
                                )
                                .is_ok()
                            {
                                last_published_usage =
                                    Some((usage.pricing(), budget, cache_write_ttls));
                            }
                        }
                    }
                    StreamEvent::CacheObservation(observation) => {
                        self.kv_cache_monitor.observe_wire(observation);
                    }
                    StreamEvent::ConnectionType { connection } => {
                        openai_ws_delta = connection == "websocket/persistent-reuse";
                        let connection = if connection == "websocket/persistent-replay" {
                            "websocket/persistent-reuse".to_string()
                        } else {
                            connection
                        };
                        let cache = self.kv_cache_monitor.note_connection(&connection);
                        crate::telemetry::record_connection_type(&connection);
                        self.last_connection_type = Some(connection.clone());
                        let _ = event_tx.send(ServerEvent::ConnectionType { connection, cache });
                    }
                    StreamEvent::WebSocketReconnected => openai_ws_reconnected = true,
                    StreamEvent::SoftInterruptRelayed {
                        content,
                        display_role,
                        client_ids,
                        local_attachments,
                    } => {
                        let event = self.record_relayed_soft_interrupt(
                            &hosted,
                            content,
                            display_role,
                            client_ids,
                            local_attachments.0,
                        );
                        let _ = event_tx.send(event);
                    }
                    StreamEvent::ConnectionPhase { phase } => {
                        let _ = event_tx.send(ServerEvent::ConnectionPhase {
                            phase: phase.to_string(),
                        });
                    }
                    StreamEvent::StatusDetail { detail } => {
                        // A headless phone session has no TUI to surface this
                        // notice. Project it in the provisional status slot,
                        // never as a new message in the model conversation.
                        if detail == crate::message::video::PREVIEW_OMITTED
                            && !preview_omission_recorded
                            && self.provider.owns_agent_loop()
                        {
                            preview_omission_recorded = true;
                            self.session.record_replay_display_message(
                                "system",
                                None,
                                crate::message::video::PREVIEW_OMITTED,
                            );
                            self.persist_session_best_effort("video preview omission");
                        }
                        self.last_status_detail = Some(detail.clone());
                        let _ = event_tx.send(ServerEvent::StatusDetail { detail });
                    }
                    StreamEvent::PersistentTurn { state } => {
                        let _ = event_tx.send(ServerEvent::PersistentTurn { state });
                    }
                    StreamEvent::ServiceTier { tier, requested } => {
                        usage_recorder.observe_tier(&tier);
                        let _ = event_tx.send(ServerEvent::ServiceTierReported { requested, tier });
                    }
                    StreamEvent::SpeedReported { requested, actual } => {
                        usage_recorder.observe_speed(actual);
                        let _ = event_tx.send(ServerEvent::SpeedReported { requested, actual });
                    }
                    StreamEvent::CacheWriteLongTtlTokens(tokens) => {
                        usage_recorder.observe_long_cache_writes(tokens)
                    }
                    StreamEvent::ServingAccount { .. } => {
                        // A hosted turn can span hours and many inferences. The
                        // provider applied the receipt before yielding this item.
                        // Do not wait for MessageEnd or change the requested pin.
                        // A future/opaque model id cannot identify the provider.
                        // Supply its family before the account so the router can
                        // mark the right row even on a legacy gateway.
                        let selected = provider.model();
                        if jcode_provider_core::core_provider_for_model(&selected).is_none()
                            && let Some(family) = provider.serving_provider()
                        {
                            publish_upstream(
                                family,
                                Some(provider.serving_model().unwrap_or_else(|| selected.clone())),
                                None,
                            );
                        }
                        reported_identity = serving_identity();
                        publish_identity(selected, reported_identity.clone());
                    }
                    StreamEvent::ServingRoute { ref model, .. }
                    | StreamEvent::ResolvedModel { ref model } => {
                        if let StreamEvent::ServingRoute { auth_method, .. } = event {
                            serving_auth = Some(auth_method);
                        }
                        usage.observe_mobile_model(model, serving_auth);
                        // Only a provider's response model can refine usage.
                        // The accepted request is for display, never a pin.
                        if let Some(model) = jcode_provider_core::display_response_model(model) {
                            publish_upstream(
                                provider
                                    .serving_provider()
                                    .unwrap_or_else(|| provider.display_name()),
                                Some(model.to_owned()),
                                serving_auth,
                            );
                        }
                        if let StreamEvent::ResolvedModel { model } = event {
                            reported_model = Some(model.clone());
                            usage_recorder.resolve_model(model);
                        }
                    }
                    StreamEvent::RetryRollback { attempt, max } => {
                        // Retry bodies can be reshaped after the initial capture.
                        canonical_input = None;
                        openai_ws_delta = false;
                        openai_ws_reconnected = false;
                        serving_auth = None;
                        self.rollback_attempt(&mut usage_recorder, &mut worker_budget)
                            .await?;
                        reported_model = None;
                        usage.rollback();
                        last_published_usage = None;
                        cache_write_ttls = None;
                        // A transient transport fault hit mid-stream after partial
                        // output was already emitted; the provider is replaying the
                        // request from the top. Discard everything accumulated for
                        // this attempt so the replay doesn't duplicate output, and
                        // tell the client to do the same.
                        logging::warn(&format!(
                            "Mid-stream retry rollback (attempt {}/{}): discarding partial output ({} text chars, {} tool calls)",
                            attempt,
                            max,
                            text_content.len(),
                            tool_calls.len(),
                        ));
                        Agent::log_agent_provider_stream_lifecycle(
                            logging::LogLevel::Warn,
                            self,
                            "retry_rollback",
                            api_start,
                            || {
                                vec![
                                    ("mode", "mpsc".to_string()),
                                    ("attempt", attempt.to_string()),
                                    ("max", max.to_string()),
                                    ("text_chars", text_content.len().to_string()),
                                    ("tool_calls", tool_calls.len().to_string()),
                                ]
                            },
                        );
                        text_content.clear();
                        if inline_output_tap {
                            // The provider replays from the top; drop the
                            // discarded partial from the live tail too.
                            self.inline_output.clear_live();
                        }
                        tool_calls.clear();
                        current_tool = None;
                        streaming_tools.clear();
                        tool_start_order.clear();
                        tool_id_to_name.clear();
                        sdk_tool_results.clear();
                        generated_image_contexts.clear();
                        reasoning.clear();
                        reasoning_open = false;
                        provider_native_items.clear();
                        provider_native_tracker.clear();
                        openai_native_compaction = None;
                        saw_message_end = false;
                        stop_reason = None;
                        let _ = event_tx.send(ServerEvent::RetryRollback { attempt, max });
                        let _ = event_tx.send(ServerEvent::ConnectionPhase {
                            phase: crate::message::ConnectionPhase::Retrying { attempt, max }
                                .to_string(),
                        });
                    }
                    StreamEvent::MessageEnd {
                        stop_reason: reason,
                    } => {
                        saw_message_end = true;
                        if inline_output_tap {
                            self.inline_output.set_live(&text_content);
                            self.inline_output.commit_live();
                        }
                        // Close any still-open reasoning region (e.g. a reasoning-only
                        // step) so the client flushes its live partial line.
                        if reasoning_open {
                            reasoning_open = false;
                            let _ = event_tx.send(ServerEvent::ReasoningDone {
                                duration_secs: None,
                            });
                        }
                        if reason.is_some() {
                            stop_reason = reason;
                        }
                        let _ = event_tx.send(ServerEvent::MessageEnd {
                            stop_reason: stop_reason.clone(),
                        });
                        let _ = event_tx.send(ServerEvent::StatusDetail {
                            detail: crate::protocol::turn_step_detail(
                                "waiting for provider to close stream",
                            ),
                        });
                    }
                    StreamEvent::SessionId(sid) => {
                        // This is the *provider's* session id (Gemini/Claude
                        // CLI/Grok resume handle). It must never be forwarded
                        // as `ServerEvent::SessionId`: the client treats that
                        // event as the jcode session id and rebinds
                        // `remote_session_id` to it, so the next reload or
                        // reconnect resumes a session that does not exist and
                        // the user lands in an empty new session while the
                        // real transcript sits untouched on disk.
                        self.observe_provider_session_id(sid);
                    }
                    StreamEvent::OpenAIReasoning {
                        id,
                        summary,
                        encrypted_content,
                        status,
                    } => {
                        if store_reasoning_content {
                            provider_native_items.push_openai_reasoning(
                                text_content.len(),
                                id,
                                summary,
                                encrypted_content,
                                status,
                            );
                        }
                    }
                    StreamEvent::Compaction {
                        trigger,
                        pre_tokens,
                        openai_encrypted_content,
                    } => {
                        if let Some(encrypted_content) = openai_encrypted_content {
                            openai_native_compaction.get_or_insert((
                                encrypted_content,
                                self.session.message_count(),
                                pre_tokens,
                                trigger,
                            ));
                        }
                    }
                    StreamEvent::NativeToolCall {
                        request_id,
                        tool_name,
                        input,
                    } => {
                        if finish_mode.is_some()
                            || matches!(
                                turn_cancel_guard.stop_intent(),
                                StopIntent::FinishNow { .. }
                            )
                        {
                            refused_native_tool = true;
                            if let Some(sender) = self.provider.native_result_sender() {
                                let _ = sender
                                    .send(NativeToolResult::error(
                                        request_id,
                                        FINISH_TOOL_REFUSAL.into(),
                                    ))
                                    .await;
                            }
                            continue;
                        }
                        executed_native_tool = true;
                        attempt.pause();
                        anyhow::ensure!(
                            !streaming_tools.contains_key(&request_id)
                                && !tool_calls.iter().any(|tc| tc.id == request_id),
                            "{}: native call duplicates a drafted tool",
                            crate::network_retry::INFERENCE_NO_REPLAY
                        );
                        self.run_native_callback(&mut receipts, request_id, tool_name, input)
                            .await?;
                        attempt.resume();
                    }
                    StreamEvent::UpstreamProvider { provider } => {
                        self.kv_cache_monitor.note_upstream_provider(&provider);
                        self.last_upstream_provider = Some(provider.clone());
                        publish_upstream(provider, None, None);
                    }
                    StreamEvent::Error {
                        message,
                        retry_after_secs,
                    } => {
                        attempt.stop();
                        self.finish_attempt(
                            &mut usage_recorder,
                            AttemptEnd::stream_status(&message, true),
                        );
                        self.checkpoint_relay_error(&message);
                        if self.try_auto_compact_after_context_limit(&message) {
                            Agent::log_agent_provider_stream_lifecycle(
                                logging::LogLevel::Warn,
                                self,
                                "stream_event_retry_after_compaction",
                                api_start,
                                || {
                                    vec![
                                        ("mode", "mpsc".to_string()),
                                        ("error", message.clone()),
                                        (
                                            "context_limit_retries",
                                            (context_limit_retries + 1).to_string(),
                                        ),
                                    ]
                                },
                            );
                            context_limit_retries += 1;
                            if context_limit_retries > Self::MAX_CONTEXT_LIMIT_RETRIES {
                                logging::warn(
                                    "Context-limit compaction retry limit reached; giving up",
                                );
                                let _ = event_tx.send(ServerEvent::TurnStopped {
                                    reason: crate::protocol::TurnStopReason::LimitReached,
                                    message: format!(
                                        "Context limit exceeded after {} compaction retries",
                                        Self::MAX_CONTEXT_LIMIT_RETRIES
                                    ),
                                    provider_stop_reason: None,
                                });
                                return Err(anyhow::anyhow!(
                                    "Context limit exceeded after {} compaction retries",
                                    Self::MAX_CONTEXT_LIMIT_RETRIES
                                ));
                            }
                            retry_after_compaction = true;
                            let _ = event_tx.send(self.take_recovery_compaction_event());
                            break;
                        }
                        if retry_after_secs.is_none()
                            && !executed_native_tool
                            && !saw_message_end
                            && let Some(reason) = crate::network_retry::classify_message(&message)
                        {
                            let has_partial_output = !text_content.is_empty()
                                || !tool_calls.is_empty()
                                || !streaming_tools.is_empty()
                                || reasoning_open
                                || reasoning.text_len() != 0
                                || !provider_native_items.is_empty();
                            match self
                                .wait_for_network_recovery_mpsc(
                                    &mut network_recovery,
                                    &reason,
                                    &message,
                                    false,
                                    has_partial_output,
                                    &event_tx,
                                )
                                .await
                            {
                                NetworkRecoveryAction::Retry => {
                                    retry_after_network_recovery = true;
                                    break;
                                }
                                NetworkRecoveryAction::Cancelled => return Ok(()),
                                NetworkRecoveryAction::GiveUp => {}
                            }
                        }
                        Agent::log_agent_provider_stream_lifecycle(
                            logging::LogLevel::Error,
                            self,
                            "stream_event_error",
                            api_start,
                            || {
                                vec![
                                    ("mode", "mpsc".to_string()),
                                    ("error", message.clone()),
                                    (
                                        "retry_after_secs",
                                        retry_after_secs
                                            .map(|seconds| seconds.to_string())
                                            .unwrap_or_else(|| "none".to_string()),
                                    ),
                                ]
                            },
                        );
                        let error = anyhow::Error::new(StreamError::new(message, retry_after_secs));
                        return Err(if executed_native_tool {
                            error.context(UncheckpointedNativeTool)
                        } else {
                            error
                        });
                    }
                }
            }

            if saw_message_end {
                let _ = event_tx.send(ServerEvent::StatusDetail {
                    detail: crate::protocol::turn_step_detail(if tool_calls.is_empty() {
                        "saving response"
                    } else {
                        "saving response, preparing tools"
                    }),
                });
            }
            // The stream is over, so no timer will flush what is still held.
            event_tx.flush();
            let [
                usage_input,
                usage_output,
                usage_cache_read,
                usage_cache_creation,
            ] = usage.counters();
            let has_usage = !usage.is_empty();
            let miss = if has_usage && !retry_after_compaction && !retry_after_network_recovery {
                if openai_native_compaction.is_some() {
                    self.kv_cache_monitor.note_provider_compaction();
                }
                if let Some(input) = canonical_input.take()
                    && provider.model() == model_at_request_start
                    && provider.active_resolved_credential() == credential_at_request_start
                    && provider.serving_oauth_account_label()
                        == oauth_account_label_at_request_start
                {
                    self.kv_cache_monitor.note_canonical_input(input);
                    if saw_message_end && openai_ws_delta {
                        self.kv_cache_monitor.note_openai_ws_delta();
                    }
                }
                self.finish_kv_cache_monitor_request_with_reconnect(
                    usage.reusable_tokens(),
                    usage.prompt_tokens,
                    usage_cache_read,
                    openai_ws_reconnected,
                )
                .map(Box::new)
            } else {
                None
            };
            usage_recorder.note_cache_miss(miss.as_deref());
            self.finish_stream_attempt(&mut usage_recorder, saw_message_end);
            if retry_after_compaction {
                Agent::log_agent_provider_stream_lifecycle(
                    logging::LogLevel::Debug,
                    self,
                    "retry_after_compaction",
                    api_start,
                    || vec![("mode", "mpsc".to_string())],
                );
                continue 'turn_loop;
            }
            if retry_after_network_recovery {
                Agent::log_agent_provider_stream_lifecycle(
                    logging::LogLevel::Info,
                    self,
                    "retry_after_network_recovery",
                    api_start,
                    || vec![("mode", "mpsc".to_string())],
                );
                continue 'turn_loop;
            }
            self.checkpoint_receipts(
                &mut text_content,
                &mut tool_calls,
                &mut sdk_tool_results,
                Some(&event_tx),
            )?;
            if self.is_graceful_shutdown() {
                if hosted.is_tracked() {
                    break 'turn_loop;
                }
            } else {
                receipts.finish_attempt(
                    self.provider.as_ref(),
                    &mut tool_calls,
                    saw_message_end,
                    !streaming_tools.is_empty() || !sdk_tool_results.is_empty(),
                    stop_reason.as_deref(),
                )?;
            }
            // Opening a stream is not success: the provider can reject the
            // context in a later SSE error or terminate the body early.
            context_limit_retries = 0;
            network_recovery.record_success();
            let api_elapsed = api_start.elapsed();
            let timing = attempt.finish();

            Agent::log_agent_provider_stream_lifecycle(
                logging::LogLevel::Info,
                self,
                "stream_complete",
                api_start,
                || {
                    vec![
                        ("mode", "mpsc".to_string()),
                        ("saw_message_end", saw_message_end.to_string()),
                        (
                            "stop_reason",
                            stop_reason.clone().unwrap_or_else(|| "none".to_string()),
                        ),
                        ("input", usage_input.unwrap_or(0).to_string()),
                        ("output", usage_output.unwrap_or(0).to_string()),
                        ("cache_read", usage_cache_read.unwrap_or(0).to_string()),
                        ("cache_write", usage_cache_creation.unwrap_or(0).to_string()),
                    ]
                },
            );

            if saw_message_end || timing.cancel_accepted_ms.is_some() {
                let _ = event_tx.send(ServerEvent::RequestUsage {
                    session_id: self.session.id().to_owned(),
                    request_id: request_id.clone(),
                    attempt_timing: Some(timing.clone()),
                    provider: provider.name().into(),
                    model: reported_model.unwrap_or_else(|| provider.model()),
                    input: usage_input,
                    output: usage_output,
                    cache_read_input: usage_cache_read,
                    cache_creation_input: usage_cache_creation,
                });
            }

            if saw_message_end {
                if let (Some(turn), Some(capture)) = (&cache_turn, cache_capture) {
                    turn.accept(capture);
                }
                self.note_shake_provider_response(usage_cache_read).await;
            }
            let output_tps_milli = usage_output.and_then(|tokens| {
                jcode_session_types::output_tps_milli(tokens, timing.active_stream_ms)
            });
            let final_usage = match last_published_usage {
                Some((pricing, budget, ttls)) => (pricing != usage.pricing()
                    || ttls != cache_write_ttls)
                    .then(|| usage.live_event(budget, output_tps_milli, cache_write_ttls)),
                None => Some(usage.live_event(
                    self.effective_context_budget().await,
                    output_tps_milli,
                    cache_write_ttls,
                )),
            };
            if let Some(event) = final_usage {
                let _ = event_tx.send(event);
            }
            self.record_attempt_metrics(&usage, saw_message_end).await;
            let cache_breaker_invalidated = tools_forbidden
                || !saw_message_end
                || openai_native_compaction.is_some()
                || matches!(miss.as_deref(), Some(ServerEvent::KvCacheMiss { reason, .. }) if crate::kv_cache_monitor::MissReason::id_is_expected_rewrite(reason));
            if let Some(miss) = miss {
                let _ = event_tx.send(*miss);
            }
            self.last_usage = usage.snapshot();

            // Detect a transparent mid-request model switch (e.g. Anthropic's
            // retired `claude-fable-5` falling back to `claude-opus-4-8`). The
            // provider mutates its own model state during the stream, so the
            // session and clients would otherwise keep showing the originally
            // requested model with a stale context-limit. Resync the session and
            // notify clients with a `ModelChanged` so the header, picker, and
            // context budget all reflect the model that actually served.
            let model_after_stream = self.provider.model();
            if model_after_stream != model_at_request_start {
                logging::warn(&format!(
                    "Provider switched model mid-request: '{}' -> '{}' (resyncing session/UI)",
                    model_at_request_start, model_after_stream
                ));
                self.session.apply_route(crate::session::Route {
                    model: Some(self.provider_model()),
                    ..self.session.route()
                });
                self.provider_runtime_state.apply(
                    crate::provider::ProviderStateEvent::RuntimeModelObserved {
                        model: model_after_stream.clone(),
                    },
                );
                self.log_setting_changes(
                    "the provider switched models mid-request; reason not reported",
                );
                self.persist_session_best_effort("model fallback");
            }
            // Refresh authoritative credential identity after every upstream
            // request, including auto credential resolution and OAuth failover.
            let final_identity = serving_identity();
            if model_after_stream != model_at_request_start || final_identity != reported_identity {
                publish_identity(model_after_stream, final_identity);
            }

            tool_calls.sort_by_key(|call| {
                tool_start_order
                    .get(&call.id)
                    .copied()
                    .unwrap_or(usize::MAX)
            });

            let mut content_blocks = Vec::new();
            if !provider_native_items.is_empty() {
                content_blocks.extend(provider_native_items.interleave(&text_content));
            } else if !text_content.is_empty() {
                content_blocks.push(ContentBlock::Text {
                    text: text_content.clone(),
                    cache_control: None,
                });
            }
            if !self.provider.relays_remote_agent_activity() {
                reasoning.append_history(&mut content_blocks);
            }
            for tc in &tool_calls {
                content_blocks.push(tc.to_tool_use_block());
            }

            let hosted_reply = hosted.reply_id(&self.session)?;
            let assistant_message_id = if !content_blocks.is_empty() {
                crate::telemetry::record_assistant_response();
                let token_usage = self.stored_token_usage(
                    &usage,
                    api_elapsed,
                    std::mem::take(&mut attempt_timings),
                );
                let message_id =
                    self.add_message_ext(Role::Assistant, content_blocks, None, token_usage);
                let message_id = hosted.bind_reply(&mut self.session, message_id, hosted_reply);
                self.push_embedding_snapshot_if_semantic(&text_content);
                self.session.save()?;
                self.record_model_turn_usage(&usage_turn_id);
                Some(message_id)
            } else {
                self.session.record_omitted_response()?;
                None
            };
            hosted.delivered(&self.session);

            if let Some((encrypted_content, compacted_count, native_pre_tokens, native_trigger)) =
                openai_native_compaction.take()
            {
                let (estimated_pre_tokens, estimated_post_tokens) =
                    self.apply_openai_native_compaction(encrypted_content, compacted_count)?;
                // Native OpenAI compaction is applied after the provider stream,
                // so `messages_for_provider()` did not have an event to emit at
                // the top of this iteration. Notify clients now, before any
                // tool-driven continuation can enqueue its next KvCacheRequest.
                // The FIFO event ordering lets the TUI invalidate its old
                // append-only baseline before seeing the compacted signature.
                //
                // Prefer a provider-supplied pre-compaction count, then the
                // previous request's measured size, then jcode's own estimate.
                // Never use this response's input usage, which is not the
                // pre-compaction context size (#1178).
                let pre_tokens = native_pre_tokens
                    .or(provider_context_before_request)
                    .or(estimated_pre_tokens);
                let post_tokens = estimated_post_tokens;
                let event = Self::native_compaction_event(
                    native_trigger,
                    pre_tokens,
                    post_tokens,
                    compacted_count,
                );
                self.record_compaction_divider(&event);
                self.persist_session_best_effort("native compaction divider");
                let _ = event_tx.send(crate::compaction::compaction_server_event(&event));
                if let Some(usage) = crate::agent::compaction_context_usage_event(
                    post_tokens,
                    Some(self.effective_context_budget().await),
                ) {
                    let _ = event_tx.send(usage);
                }
            }

            self.observe_cache_protection(cache_breaker_route, cache_breaker_invalidated)?;
            if self.provider.owns_agent_loop() {
                break;
            }

            if self.provider.handles_tools_internally() && tool_calls.is_empty() {
                let injected = self.inject_soft_interrupts();
                if injected.is_empty() {
                    break;
                }
                for event in Self::build_soft_interrupt_events(injected, "D", None) {
                    let _ = event_tx.send(event);
                }
                continue;
            }

            if let Some(mode) = finish_mode {
                self.refuse_finish_tools(&tool_calls)?;
                for call in &tool_calls {
                    let _ = event_tx.send(ServerEvent::ToolDone {
                        memory: None,
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output: FINISH_TOOL_REFUSAL.into(),
                        error: Some(FINISH_TOOL_REFUSAL.into()),
                        codemode: None,
                        ask: None,
                    });
                }
                if mode == FinishRequest::Summary && (!tool_calls.is_empty() || refused_native_tool)
                {
                    finish = FinishPhase::RetryWithoutTools;
                    continue;
                }
                break;
            }
            if tool_calls.is_empty()
                && matches!(
                    turn_cancel_guard.stop_intent(),
                    StopIntent::FinishNow { .. }
                )
            {
                continue;
            }

            if tool_calls.is_empty() && !generated_image_contexts.is_empty() {
                for blocks in generated_image_contexts.drain(..) {
                    self.add_message(Role::User, blocks);
                }
                self.session.save()?;
                logging::info(
                    "Continuing turn so model can inspect generated image visual context",
                );
                continue;
            }

            // If no tool calls, check for soft interrupt or exit
            // NOTE: We only inject here (Point B) when there are no tools.
            // Injecting before tool_results would break the API requirement that
            // tool_use must be immediately followed by tool_result.
            if tool_calls.is_empty() {
                if saw_message_end
                    && !self.is_graceful_shutdown()
                    && let Some(prompt) = self.fable_guardrail_retry_prompt(
                        stop_reason.as_deref(),
                        &mut fable_guardrail_reconsiderations,
                    )
                {
                    guardrail_retry_prompt = Some(prompt);
                    let _ = event_tx.send(ServerEvent::ProviderGuardrailRetry {
                        turn_id: usage_turn_id.clone(),
                        attempt: fable_guardrail_reconsiderations,
                        max_attempts: Self::FABLE_GUARDRAIL_RECONSIDERATION_PROMPTS.len() as u32,
                    });
                    continue;
                }
                // Retry transient empty responses (dropped/empty upstream
                // streams) before surfacing anything, matching the
                // non-streaming loop's recovery behavior (issue #672).
                if saw_message_end
                    && !self.is_graceful_shutdown()
                    && self.maybe_retry_streaming_empty_post_tool_response(
                        text_content.trim().is_empty(),
                        prompt_has_recent_tool_result,
                        stop_reason.as_deref(),
                        &mut empty_post_tool_continuations,
                    )?
                {
                    continue;
                }
                match self.handle_streaming_no_tool_calls(
                    stop_reason.as_deref(),
                    &mut incomplete_continuations,
                )? {
                    NoToolCallOutcome::Break => {
                        if saw_message_end
                            && !self.is_graceful_shutdown()
                            && matches!(stop_reason.as_deref(), Some("end_turn" | "stop_sequence"))
                            && let Some(turn) = &mut cache_turn
                        {
                            turn.park_on_drop();
                        }
                        if saw_message_end
                            && !self.is_graceful_shutdown()
                            && let Some(event) = Agent::incomplete_turn_stop(stop_reason.as_deref())
                        {
                            let _ = event_tx.send(event);
                        }
                        // Surface silent guardrail/refusal stops: the provider
                        // ended the turn with no visible output (e.g. Anthropic
                        // stop_reason "refusal", or a reasoning-only response).
                        // Only when the provider actually finished the message
                        // (saw_message_end) and the user did not cancel, so
                        // interrupted turns never show a spurious notice.
                        if saw_message_end
                            && !self.is_graceful_shutdown()
                            && let Some(notice) = Self::provider_guardrail_notice(
                                stop_reason.as_deref(),
                                text_content.trim().is_empty(),
                                reasoning.has_text(),
                            )
                        {
                            logging::warn(&format!(
                                "{}: turn ended with no visible output (stop_reason={:?}, reasoning_chars={})",
                                Self::empty_turn_log_event(stop_reason.as_deref()),
                                stop_reason,
                                reasoning.text_len()
                            ));
                            let _ = event_tx.send(ServerEvent::ProviderGuardrail {
                                stop_reason: stop_reason.clone(),
                                message: notice,
                            });
                        }
                        break;
                    }
                    NoToolCallOutcome::ContinueWithoutEvent => continue,
                    NoToolCallOutcome::ContinueWithSoftInterrupt { injected, point } => {
                        for event in Self::build_soft_interrupt_events(injected, point, None) {
                            let _ = event_tx.send(event);
                        }
                        continue;
                    }
                }
            }

            if self.is_graceful_shutdown() {
                self.skip_tools_for_shutdown(&tool_calls, &turn_cancel_guard)?;
                break;
            }

            logging::debug_lazy(|| format!("Turn has {} tool calls to execute", tool_calls.len()));

            if self.provider.handles_tools_internally() {
                tool_calls.retain(|tc| JCODE_NATIVE_TOOLS.contains(&tc.name.as_str()));
                if tool_calls.is_empty() {
                    if matches!(
                        turn_cancel_guard.stop_intent(),
                        StopIntent::FinishNow { .. }
                    ) {
                        continue;
                    }
                    // === INJECTION POINT D: After provider-handled tools, before next API call ===
                    let injected = self.inject_soft_interrupts();
                    if !injected.is_empty() {
                        for event in Self::build_soft_interrupt_events(injected, "D", None) {
                            let _ = event_tx.send(event);
                        }
                        continue;
                    }
                    break;
                }
            }

            let round = StreamedToolRound {
                event_tx: &event_tx,
                swarm_nudge: &lease.swarm_nudge,
                tool_calls: &tool_calls,
                sdk_tool_results: &mut sdk_tool_results,
                assistant_message_id: &assistant_message_id,
                trace,
                inline_output_tap,
                turn_cancel_guard: &turn_cancel_guard,
                tools: &tools,
                generated_image_contexts: &mut generated_image_contexts,
                consecutive_malformed_tool_rounds: &mut consecutive_malformed_tool_rounds,
            };
            match self.run_streamed_tool_round(round).await? {
                ToolRoundEnd::TurnOver => return Ok(()),
                ToolRoundEnd::Answered => {
                    if let Some(turn) = &mut cache_turn {
                        turn.park_on_drop();
                    }
                    break;
                }
                ToolRoundEnd::NextRequest => {}
            }
            if self.yield_after_streamed_tools().await {
                break;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
#[path = "streaming_mpsc/tests.rs"]
mod tests;
