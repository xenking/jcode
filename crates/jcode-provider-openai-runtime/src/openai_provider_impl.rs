use super::openai_stream_cancellation::while_consumer_open;
use super::openai_stream_runtime::{
    note_socket_reset, recover_opaque_ws_rejection, stream_response_explicit,
    stream_response_websocket_persistent, try_persistent_ws_continuation,
};
use super::*;
use jcode_message_types::cache::{CacheObservation, WebSocketReset};

#[path = "openai_catalog_prefetch.rs"]
mod catalog_prefetch;
#[path = "openai_identity.rs"]
mod identity;
#[path = "openai/provider.rs"]
mod provider;

/// Whether a model catalog fetch error is an auth rejection (401/403) that a
/// token force-refresh may fix, as opposed to a network/server failure.
fn catalog_error_is_auth_rejection(err: &anyhow::Error) -> bool {
    err.downcast_ref::<jcode_base::provider::ModelCatalogHttpStatus>()
        .is_some_and(|status| status.0 == 401 || status.0 == 403)
}

impl OpenAIProvider {
    async fn complete_responses(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        system: &str,
    ) -> Result<EventStream> {
        let transport_permit = Arc::clone(&RESPONSE_TRANSPORT_ADMISSION).read_owned().await;
        let (mut request, premium_route, persistent, mut persistent_fallback) =
            self.response_request(messages, tools, system).await?;
        let is_chatgpt_mode = Self::is_chatgpt_mode(&*self.credentials.read().await);
        let effort_plan = self.apply_responses_effort(messages, &mut request, is_chatgpt_mode);
        if let Some(update) = effort_plan.appended_update.as_ref() {
            jcode_base::logging::debug(&format!(
                "OpenAI appended a configuration_update from {} to {}; request-level effort stays {}",
                update.from.as_deref().unwrap_or("default"),
                update.to,
                effort_plan.top_level.as_deref().unwrap_or("default"),
            ));
        }
        if effort_plan.reset_continuation {
            self.reset_active_route_continuation(
                "Responses effort timeline rewrote the request prefix",
            );
        }
        let video = video::Turn::attach(&mut request, messages, is_chatgpt_mode, false)?;
        let request = Arc::new(request);
        let input = request["input"]
            .as_array()
            .context("OpenAI request input is not an array")?;
        let input_item_count = input.len();
        // A request-only continuation can be replaced on the next call. Only
        // exclude it from miss attribution when it matches the serialized
        // trailing items exactly, after Responses normalization.
        let stable_item_count = if messages.last().is_some_and(ChatMessage::is_request_only) {
            let start = messages
                .iter()
                .rposition(|message| !message.is_request_only())
                .map_or(0, |index| index + 1);
            let suffix = build_responses_input(&messages[start..]);
            input
                .ends_with(&suffix)
                .then(|| input_item_count - suffix.len())
        } else {
            None
        };
        let model_id = openai_request_model(&request);

        self.finish_pending_continuation_reset().await;
        let persistent_ws = Arc::clone(&self.persistent_ws);
        let transport_mode_snapshot = if video.is_some() {
            // Native video uses stateless output replay. Never send unsampled
            // Codex references or partial continuations to a warmed socket.
            OpenAITransportMode::HTTPS
        } else {
            self.transport_mode
                .try_read()
                .map(|g| *g)
                .unwrap_or(OpenAITransportMode::HTTPS)
                .for_request(&request)
        };
        let use_websocket_transport = match transport_mode_snapshot {
            OpenAITransportMode::HTTPS => false,
            OpenAITransportMode::WebSocket => true,
            OpenAITransportMode::Auto => Self::should_prefer_websocket(&model_id),
        };
        let socket_guard = if use_websocket_transport {
            Some(persistent_ws.lock().await)
        } else {
            self.ws_reconnect
                .generation
                .fetch_add(1, AtomicOrdering::AcqRel);
            None
        };
        let reset_evidence = self
            .ws_reconnect
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        drop(socket_guard);
        let reconnect_generation = self.ws_reconnect.generation.load(AtomicOrdering::Acquire);
        let reconnected = if let Some(evidence) = reset_evidence {
            evidence.generation == reconnect_generation
                && evidence.cache_key.as_deref()
                    == request.get("prompt_cache_key").and_then(Value::as_str)
                && evidence.identity
                    == openai_websocket_prewarm::prewarm_identity(
                        &*self.credentials.read().await,
                        request.get("model").and_then(Value::as_str),
                        request.get("service_tier").and_then(Value::as_str),
                    )
        } else {
            false
        };
        let ws_reconnect = Arc::clone(&self.ws_reconnect);
        let turn_state = Arc::clone(&self.turn_state);
        if use_websocket_transport {
            // A later HTTPS fallback may follow a live WebSocket response.
            persistent_fallback = None;
            let warmed = self
                .prewarm
                .take_ready(&request, &*self.credentials.read().await);
            if let Some(state) = warmed {
                let mut guard = persistent_ws.lock().await;
                if guard.is_none() {
                    let connected_at = state.connected_at;
                    *guard = Some(state);
                    drop(guard);
                    spawn_persistent_ws_keepalive(
                        Arc::downgrade(&persistent_ws),
                        Arc::clone(&ws_reconnect),
                        connected_at,
                        model_id.clone(),
                    );
                }
            }
        } else {
            self.prewarm.clear();
        }
        let empty_tools = serde_json::json!([]);
        let request_tools = request.get("tools").unwrap_or(&empty_tools);
        let request_tool_count = request_tools
            .as_array()
            .map(|tools| tools.len())
            .unwrap_or(tools.len());
        let request_options_hash = cache_request_options_hash(&request);
        let prompt_cache_key_hash = request
            .get("prompt_cache_key")
            .map(jcode_provider_core::fingerprint::stable_hash_json);
        let wire_input = self.canonical_input_cache.log_request(
            &model_id,
            &request,
            stable_item_count.unwrap_or(input_item_count),
            request_tool_count,
            &[
                (
                    "transport_mode",
                    transport_mode_snapshot.as_str().to_string(),
                ),
                ("websocket_preferred", use_websocket_transport.to_string()),
                ("input_item_count", input_item_count.to_string()),
                ("chatgpt_mode", is_chatgpt_mode.to_string()),
                ("request_kind", "full".to_string()),
                ("cache_namespace", "full_request".to_string()),
                ("request_options_hash", request_options_hash.to_string()),
                ("store", request["store"].to_string()),
                (
                    "prompt_cache_key_present",
                    request.get("prompt_cache_key").is_some().to_string(),
                ),
                (
                    "prompt_cache_key_hash",
                    format!("{:?}", prompt_cache_key_hash),
                ),
                (
                    "prompt_cache_retention",
                    request
                        .get("prompt_cache_retention")
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "null".to_string()),
                ),
                (
                    "service_tier",
                    request
                        .get("service_tier")
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "null".to_string()),
                ),
            ],
        );
        jcode_provider_core::fingerprint::note_canonical_request_options(request_options_hash);
        jcode_provider_core::fingerprint::note_responses_stable_item_count(
            stable_item_count.unwrap_or(input_item_count),
        );
        log_openai_stream_lifecycle(
            jcode_base::logging::LogLevel::Debug,
            "request_start",
            || {
                vec![
                    ("model", model_id.clone()),
                    (
                        "transport_mode",
                        transport_mode_snapshot.as_str().to_string(),
                    ),
                    ("websocket_preferred", use_websocket_transport.to_string()),
                    ("input_item_count", input_item_count.to_string()),
                    ("tool_count", request_tool_count.to_string()),
                    ("chatgpt_mode", is_chatgpt_mode.to_string()),
                    ("request_kind", "full".to_string()),
                    (
                        "prompt_cache_key_present",
                        request.get("prompt_cache_key").is_some().to_string(),
                    ),
                    (
                        "prompt_cache_key_hash",
                        format!("{:?}", prompt_cache_key_hash),
                    ),
                    (
                        "prompt_cache_retention",
                        request
                            .get("prompt_cache_retention")
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "null".to_string()),
                    ),
                    (
                        "service_tier",
                        request
                            .get("service_tier")
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "null".to_string()),
                    ),
                ]
            },
        );
        jcode_base::logging::debug_lazy(|| {
            let usage_diag = match self.credentials.try_read() {
                Ok(credentials) => {
                    super::openai_stream_runtime::serving_account_diag(&credentials).0
                }
                Err(_) => "account=unknown (credentials busy)".to_string(),
            };
            format!(
                "OpenAI limit diag: request start model={} transport_mode={} websocket_preferred={} usage=({}) provider=({})",
                model_id,
                transport_mode_snapshot.as_str(),
                use_websocket_transport,
                usage_diag,
                self.diagnostic_state_summary()
            )
        });

        let (tx, rx) = mpsc::channel::<Result<StreamEvent>>(100);

        let credentials = Arc::clone(&self.credentials);
        let account_label = self.refresh_account_label();
        // Fail closed when the credential's required egress proxy is down.
        let egress = {
            let credentials = self.credentials.read().await;
            let label = Self::egress_label(&credentials, account_label.as_deref());
            jcode_base::egress::transport("openai", label).await?
        };
        let transport_mode = transport_mode_snapshot;
        let websocket_cooldowns = Arc::clone(&self.websocket_cooldowns);
        let websocket_failure_streaks = Arc::clone(&self.websocket_failure_streaks);
        let model_for_transport = model_id.clone();
        let client = egress.client_or(&self.client);
        let panic_tx = tx.clone();
        let log_context = jcode_base::logging::current_context_snapshot();
        // Read before the spawn: the task does not inherit the caller's task-locals.
        let fail_fast_limits = jcode_provider_core::account_limit_fail_fast();

        tokio::spawn(jcode_provider_core::RequestScope::capture().run(async move {
            let _transport_permit = transport_permit;
            if let Some(session) = log_context.session.as_deref() {
                jcode_base::logging::set_session(session);
            }
            if let Some(server) = log_context.server.as_deref() {
                jcode_base::logging::set_server(server);
            }
            jcode_base::logging::set_provider_info("OpenAI", &model_for_transport);
            let stream_task = async move {
                if let Some(state) = persistent
                    && tx.send(Ok(StreamEvent::PersistentTurn { state })).await.is_err()
                {
                    return;
                }
                let verify_credential = async || -> Result<()> {
                    if let Some(route) = premium_route.as_deref() {
                        anyhow::ensure!(
                            Self::speed_route_for(&*credentials.read().await).as_deref()
                                == Some(route),
                            "The OpenAI credential route changed after speed was selected; select a speed before retrying"
                        );
                    }
                    Ok(())
                };
                let Some(input) = request["input"].as_array() else {
                    if tx
                        .send(Err(anyhow::anyhow!("OpenAI request input is not an array")))
                        .await
                        .is_err()
                    {
                        jcode_base::logging::debug(
                            "OpenAI stream consumer closed before request validation error could be delivered",
                        );
                    }
                    return;
                };
                if video.is_none()
                    && tx
                        .send(Ok(StreamEvent::CacheObservation(CacheObservation::Input(
                            wire_input.clone(),
                        ))))
                        .await
                        .is_err()
                {
                    return;
                }
                let mut retry_diagnostics =
                    super::openai_retry_diagnostics::OpenAIRetryDiagnostics::default();
                let reconnected = reconnected && persistent_ws.lock().await.is_none();
                if let Err(error) = verify_credential().await {
                    let _ = tx.send(Err(error)).await;
                    return;
                }
                // Attempt persistent WebSocket continuation first
                if use_websocket_transport {
                    // Track output: a continuation that streams partial output
                    // and then fails falls through to a fresh-connection replay
                    // from the top, which must roll the partial output back.
                    let (attempt_tx, attempt_guard) =
                        jcode_provider_core::attempt_tracker::track_attempt_output(tx.clone());
                    let continuation_result = while_consumer_open(
                        &tx,
                        try_persistent_ws_continuation(
                            &persistent_ws,
                            &credentials,
                            &request,
                            input,
                            &wire_input.items,
                            &attempt_tx,
                            premium_route.as_deref(),
                        ),
                    )
                    .await;
                    let Some(continuation_result) = continuation_result else {
                        return;
                    };
                    drop(attempt_tx);
                    let failure = match &continuation_result {
                        PersistentWsResult::Failed(message) => Some(message.as_str()),
                        PersistentWsResult::OpaqueWsRejection => Some("WebSocket request rejected"),
                        PersistentWsResult::NotAvailable => {
                            Some("WebSocket continuation unavailable")
                        }
                        PersistentWsResult::Success | PersistentWsResult::TerminalError => None,
                    };
                    let Some(saw_output) = attempt_guard.finish_checked(&tx, failure).await else {
                        return;
                    };

                    match continuation_result {
                        PersistentWsResult::OpaqueWsRejection => {
                            note_socket_reset(&tx, WebSocketReset::ReuseFailed).await;
                            recover_opaque_ws_rejection(
                                egress.retry_client(),
                                Arc::clone(&credentials),
                                account_label.clone(),
                                &request,
                                Arc::clone(&turn_state),
                                &tx,
                                premium_route.as_deref(),
                            )
                            .await;
                            return;
                        }
                        PersistentWsResult::TerminalError => return,
                        PersistentWsResult::Success => {
                            log_openai_stream_lifecycle(
                                jcode_base::logging::LogLevel::Debug,
                                "persistent_reuse_success",
                                || {
                                    vec![
                                        ("model", model_for_transport.clone()),
                                        ("transport", "websocket".to_string()),
                                    ]
                                },
                            );
                            record_websocket_success(
                                &websocket_cooldowns,
                                &websocket_failure_streaks,
                                &model_for_transport,
                            )
                            .await;
                            return;
                        }
                        PersistentWsResult::NotAvailable => {
                            log_openai_stream_lifecycle(
                                jcode_base::logging::LogLevel::Debug,
                                "persistent_reuse_unavailable",
                                || {
                                    vec![
                                        ("model", model_for_transport.clone()),
                                        ("transport", "websocket".to_string()),
                                    ]
                                },
                            );
                            jcode_base::logging::info(
                                "No persistent WS connection available; using fresh connection",
                            );
                        }
                        PersistentWsResult::Failed(err) => {
                            if let Some(proxy) = egress.required_proxy_unavailable().await {
                                let _ = tx.send(Err(proxy.into())).await;
                                return;
                            }
                            log_openai_stream_lifecycle(
                                jcode_base::logging::LogLevel::Warn,
                                "persistent_reuse_failed",
                                || {
                                    vec![
                                        ("model", model_for_transport.clone()),
                                        ("transport", "websocket".to_string()),
                                        ("error", err.clone()),
                                    ]
                                },
                            );
                            jcode_base::logging::warn(&format!(
                                "Persistent WS continuation failed: {}; using fresh connection",
                                err
                            ));
                            if saw_output
                                && !jcode_provider_core::roll_back_for_replay(&tx, 1, MAX_RETRIES)
                                    .await
                            {
                                return;
                            }
                            note_socket_reset(&tx, WebSocketReset::ReuseFailed).await;
                            if let Some(notice) = retry_diagnostics.record(&err) {
                                emit_status_detail(&tx, notice).await;
                            }
                        }
                    }
                }

                let mut last_error = None;
                let mut force_https_for_request = false;
                let mut skip_backoff_once = false;
                let mut next_retry_delay = None;

                for attempt in 0..MAX_RETRIES {
                    if tx.is_closed() {
                        return;
                    }
                    if attempt > 0 {
                        emit_connection_phase(
                            &tx,
                            jcode_message_types::ConnectionPhase::Retrying {
                                attempt: attempt + 1,
                                max: MAX_RETRIES,
                            },
                        )
                        .await;
                    }
                    if attempt > 0 && !skip_backoff_once {
                        let delay = jcode_provider_core::retry_after::retry_delay(
                            attempt,
                            RETRY_BASE_DELAY_MS,
                            next_retry_delay.take(),
                        );
                        if while_consumer_open(&tx, tokio::time::sleep(delay))
                            .await
                            .is_none()
                        {
                            return;
                        }
                        jcode_base::logging::info(&format!(
                            "Retrying OpenAI API request (attempt {}/{})",
                            attempt + 1,
                            MAX_RETRIES
                        ));
                    }
                    skip_backoff_once = false;
                    if let Err(error) = verify_credential().await {
                        let _ = tx.send(Err(error)).await;
                        return;
                    }

                    let transport = if force_https_for_request {
                        OpenAITransport::HTTPS
                    } else {
                        match transport_mode {
                            OpenAITransportMode::HTTPS => OpenAITransport::HTTPS,
                            OpenAITransportMode::WebSocket => OpenAITransport::WebSocket,
                            OpenAITransportMode::Auto => {
                                if !Self::should_prefer_websocket(&model_for_transport) {
                                    OpenAITransport::HTTPS
                                } else if let Some(remaining) = websocket_cooldown_remaining(
                                    &websocket_cooldowns,
                                    &model_for_transport,
                                )
                                .await
                                {
                                    jcode_base::logging::info(&format!(
                                        "OpenAI websocket cooldown active for model='{}' ({}s remaining); using HTTPS",
                                        model_for_transport,
                                        remaining.as_secs()
                                    ));
                                    emit_status_detail(
                                        &tx,
                                        format!(
                                            "https cooldown {}",
                                            format_status_duration(remaining)
                                        ),
                                    )
                                    .await;
                                    OpenAITransport::HTTPS
                                } else {
                                    OpenAITransport::WebSocket
                                }
                            }
                        }
                    };

                    let transport_label = transport.as_str();
                    let attempt_started = Instant::now();
                    log_openai_stream_lifecycle(
                        jcode_base::logging::LogLevel::Debug,
                        "attempt_start",
                        || {
                            vec![
                                ("model", model_for_transport.clone()),
                                ("attempt", (attempt + 1).to_string()),
                                ("max_attempts", MAX_RETRIES.to_string()),
                                ("transport", transport_label.to_string()),
                                ("transport_mode", transport_mode.as_str().to_string()),
                                ("forced_https", force_https_for_request.to_string()),
                            ]
                        },
                    );
                    jcode_base::logging::info(&format!(
                        "OpenAI stream attempt {}/{} using transport '{}'; model='{}'; mode='{}'",
                        attempt + 1,
                        MAX_RETRIES,
                        transport_label,
                        model_for_transport,
                        transport_mode.as_str()
                    ));

                    let use_websocket = matches!(transport, OpenAITransport::WebSocket);
                    // Track whether this attempt streams replay-visible output
                    // so a mid-stream transport fault can roll the partial
                    // output back on the consumer before the retry (or HTTPS
                    // fallback) replays the response from the top.
                    let (attempt_tx, attempt_guard) =
                        jcode_provider_core::attempt_tracker::track_attempt_output(tx.clone());
                    let mut completed_websocket = false;
                    let result = if use_websocket {
                        stream_response_websocket_persistent(
                            Arc::clone(&credentials),
                            account_label.clone(),
                            &request,
                            attempt_tx,
                            Arc::clone(&persistent_ws),
                            Arc::clone(&ws_reconnect),
                            Arc::clone(&turn_state),
                            &wire_input.items,
                            premium_route.as_deref(),
                            &mut completed_websocket,
                        )
                        .await
                    } else {
                        // Retries use a fresh unpooled client: the fault that
                        // broke attempt N (e.g. TLS BadRecordMac from a
                        // corrupting middlebox) may also have poisoned other
                        // idle pooled connections opened through the same
                        // path, so reusing the shared pool can fail
                        // identically. A fresh client guarantees a brand-new
                        // TCP+TLS connection. (Websocket attempts always dial
                        // a new connection already.)
                        let attempt_client = if attempt == 0 {
                            client.clone()
                        } else {
                            egress.retry_client()
                        };
                        stream_response_explicit(
                            attempt_client,
                            Arc::clone(&credentials),
                            account_label.clone(),
                            &request,
                            Arc::clone(&turn_state),
                            if force_https_for_request {
                                let reason = last_error
                                    .as_ref()
                                    .map(|error: &anyhow::Error| {
                                        summarize_websocket_fallback_reason(&error.to_string())
                                    })
                                    .unwrap_or("websocket error");
                                format!("https fallback: {}", reason)
                            } else if let Some(remaining) = websocket_cooldown_remaining(
                                &websocket_cooldowns,
                                &model_for_transport,
                            )
                            .await
                            {
                                format!("https cooldown {}", format_status_duration(remaining))
                            } else {
                                "https".to_string()
                            },
                            attempt_tx,
                            premium_route.as_deref(),
                            None,
                            video.as_ref(),
                            persistent_fallback.take(),
                        )
                        .await
                    };
                    let failure = result.as_ref().err().map(OpenAIStreamFailure::detail);
                    let Some(saw_output) =
                        attempt_guard.finish_checked(&tx, failure.as_deref()).await
                    else {
                        return;
                    };

                    match result {
                        Err(OpenAIStreamFailure::OpaqueWsRejection) => {
                            recover_opaque_ws_rejection(
                                egress.retry_client(),
                                Arc::clone(&credentials),
                                account_label.clone(),
                                &request,
                                Arc::clone(&turn_state),
                                &tx,
                                premium_route.as_deref(),
                            )
                            .await;
                            return;
                        }
                        Ok(()) => {
                            if use_websocket
                                && reconnected
                                && attempt == 0
                                && ws_reconnect.generation.load(AtomicOrdering::Acquire)
                                    == reconnect_generation
                                && completed_websocket
                            {
                                let _ = tx.send(Ok(StreamEvent::WebSocketReconnected)).await;
                            }
                            log_openai_stream_lifecycle(
                                jcode_base::logging::LogLevel::Debug,
                                "attempt_success",
                                || {
                                    vec![
                                        ("model", model_for_transport.clone()),
                                        ("attempt", (attempt + 1).to_string()),
                                        ("transport", transport_label.to_string()),
                                        (
                                            "elapsed_ms",
                                            attempt_started.elapsed().as_millis().to_string(),
                                        ),
                                    ]
                                },
                            );
                            if use_websocket {
                                record_websocket_success(
                                    &websocket_cooldowns,
                                    &websocket_failure_streaks,
                                    &model_for_transport,
                                )
                                .await;
                            }
                            return;
                        }
                        Err(OpenAIStreamFailure::FallbackToHttps(error)) => {
                            if let Some(proxy) = egress.required_proxy_unavailable().await {
                                let _ = tx.send(Err(proxy.into())).await;
                                return;
                            }
                            let elapsed_ms = attempt_started.elapsed().as_millis();
                            let reason = summarize_websocket_fallback_reason(&error.to_string());
                            let fallback_reason =
                                classify_websocket_fallback_reason(&error.to_string());
                            log_openai_stream_lifecycle(
                                jcode_base::logging::LogLevel::Warn,
                                "fallback_to_https",
                                || {
                                    vec![
                                        ("model", model_for_transport.clone()),
                                        ("attempt", (attempt + 1).to_string()),
                                        ("transport", transport_label.to_string()),
                                        ("reason", reason.to_string()),
                                        ("fallback_reason", fallback_reason.summary().to_string()),
                                        ("elapsed_ms", elapsed_ms.to_string()),
                                    ]
                                },
                            );
                            jcode_base::logging::warn(&format!(
                                "WebSocket fallback after {}ms: {}",
                                elapsed_ms, error
                            ));
                            emit_status_detail(&tx, format!("https fallback: {}", reason)).await;
                            if saw_output
                                && !jcode_provider_core::roll_back_for_replay(
                                    &tx,
                                    attempt + 2,
                                    MAX_RETRIES,
                                )
                                .await
                            {
                                // The HTTPS fallback would replay the response.
                                return;
                            }
                            force_https_for_request = true;
                            if let Some(notice) = retry_diagnostics.record(&format!("{error:#}")) {
                                emit_status_detail(&tx, notice).await;
                            }
                            skip_backoff_once = true;
                            if matches!(transport_mode, OpenAITransportMode::Auto) {
                                let (streak, cooldown) = record_websocket_fallback(
                                    &websocket_cooldowns,
                                    &websocket_failure_streaks,
                                    &model_for_transport,
                                    fallback_reason,
                                )
                                .await;
                                jcode_base::logging::warn(&format!(
                                    "OpenAI websocket backoff for model='{}': reason='{}' streak={} cooldown={}s",
                                    model_for_transport,
                                    fallback_reason.summary(),
                                    streak,
                                    cooldown.as_secs()
                                ));
                            }
                            // A failed fresh attempt never published its socket.
                            // Persistent reuse already invalidates under its own
                            // lock. Clearing here could erase a replacement
                            // connection successfully published by another turn.
                            last_error = Some(error);
                            continue;
                        }
                        Err(
                            OpenAIStreamFailure::Other(error)
                            | OpenAIStreamFailure::TenantPlanRejected(error),
                        ) => {
                            if jcode_base::egress::RequiredProxyUnavailable::from_error(&error)
                                .is_some()
                            {
                                let _ = tx.send(Err(error)).await;
                                return;
                            }
                            let overload_notice = retry_diagnostics.record(&format!("{error:#}"));
                            let elapsed_ms = attempt_started.elapsed().as_millis();
                            // Full anyhow chain ({:#}) so a send-level transport
                            // cause wrapped behind `.context("Failed to send
                            // request to OpenAI API")` (e.g. TLS BadRecordMac) is
                            // visible to the retry classifier.
                            let error_str = format!("{error:#}").to_lowercase();
                            if super::openai_stream_runtime::is_openai_transport_error(&error_str)
                                && let Some(proxy) = egress.required_proxy_unavailable().await
                            {
                                let _ = tx.send(Err(proxy.into())).await;
                                return;
                            }
                            let hint = jcode_provider_core::retry_after::retry_after_from_error(&error);
                            if is_retryable_error_with_hint(&error_str, hint)
                                && !(fail_fast_limits
                                    && jcode_provider_core::is_exhausted_account_limit(
                                        &error_str,
                                        hint,
                                    ))
                                && attempt + 1 < MAX_RETRIES
                            {
                                if saw_output
                                    && !jcode_provider_core::roll_back_for_replay(
                                        &tx,
                                        attempt + 2,
                                        MAX_RETRIES,
                                    )
                                    .await
                                {
                                    return;
                                }
                                log_openai_stream_lifecycle(
                                    jcode_base::logging::LogLevel::Warn,
                                    "retry_scheduled",
                                    || {
                                        vec![
                                            ("model", model_for_transport.clone()),
                                            ("attempt", (attempt + 1).to_string()),
                                            ("next_attempt", (attempt + 2).to_string()),
                                            ("transport", transport_label.to_string()),
                                            ("error", error.to_string()),
                                            ("elapsed_ms", elapsed_ms.to_string()),
                                        ]
                                    },
                                );
                                if let Some(notice) = overload_notice {
                                    emit_status_detail(&tx, notice).await;
                                }
                                jcode_base::logging::info(&format!(
                                    "Transient error after {}ms, will retry: {}",
                                    elapsed_ms, error
                                ));
                                next_retry_delay = hint;
                                last_error = Some(error);
                                continue;
                            }
                            log_openai_stream_lifecycle(
                                jcode_base::logging::LogLevel::Error,
                                "attempt_failed",
                                || {
                                    vec![
                                        ("model", model_for_transport.clone()),
                                        ("attempt", (attempt + 1).to_string()),
                                        ("transport", transport_label.to_string()),
                                        ("will_retry", "false".to_string()),
                                        ("error", error.to_string()),
                                        ("elapsed_ms", elapsed_ms.to_string()),
                                    ]
                                },
                            );
                            if let Some(notice) = overload_notice {
                                emit_status_detail(&tx, notice).await;
                            }
                            // A tool schema OpenAI rejects fails every turn, not
                            // just this one, and one bad construct invalidates
                            // the whole catalog (#446, #543, #687, #711, #713).
                            // Learn what it refused so the user's next request
                            // omits it, instead of every request failing until
                            // a release adds the keyword to a list. Learning,
                            // not retrying: this loop owns its own retry and
                            // backoff, and a second retry inside it would double
                            // attempts against a possibly rate-limited endpoint.
                            let error = match jcode_schema_dialect::learn_from_error(
                                &error.to_string(),
                                &jcode_schema_dialect::registry::OPENAI,
                            ) {
                                Some(explanation) => {
                                    jcode_base::logging::warn(&format!(
                                        "OpenAI tool-schema rejection: {explanation}"
                                    ));
                                    error.context(explanation)
                                }
                                None => error,
                            };
                            let _ = tx.send(Err(retry_diagnostics.annotate(error))).await;
                            return;
                        }
                    }
                }

                if let Some(e) = last_error {
                    log_openai_stream_lifecycle(
                        jcode_base::logging::LogLevel::Error,
                        "retries_exhausted",
                        || {
                            vec![
                                ("model", model_for_transport.clone()),
                                ("max_attempts", MAX_RETRIES.to_string()),
                                ("error", e.to_string()),
                            ]
                        },
                    );
                    let _ = tx
                        .send(Err(retry_diagnostics.annotate(
                            e.context(format!("Failed after {MAX_RETRIES} retries")),
                        )))
                        .await;
                }
            };

            // Transport waits observe consumer closure. Do not cancel this
            // entire future: an OAuth refresh must finish its rotated-token
            // persistence and in-memory commit even if its consumer leaves.
            let result = AssertUnwindSafe(stream_task).catch_unwind().await;

            if let Err(panic_payload) = result {
                let msg = if let Some(text) = panic_payload.downcast_ref::<&str>() {
                    (*text).to_string()
                } else if let Some(text) = panic_payload.downcast_ref::<String>() {
                    text.clone()
                } else {
                    "unknown panic".to_string()
                };
                jcode_base::logging::error(&format!(
                    "OpenAI provider stream task panicked: {}",
                    msg
                ));
                let _ = panic_tx
                    .send(Err(anyhow::anyhow!(
                        "OpenAI provider stream task panicked: {}",
                        msg
                    )))
                    .await;
            }
        }));

        Ok(Box::pin(ReceiverStream::new(rx)))
    }
}
