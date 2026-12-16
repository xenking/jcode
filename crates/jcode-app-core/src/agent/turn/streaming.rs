use super::{Agent, STREAM_KEEPALIVE_PONG_ID};
use crate::logging;
use crate::message::{
    ContentBlock, Message, Role, StreamEvent, TokenFamily, ToolCall, ToolDefinition,
};
use crate::network_retry::INFERENCE_NO_REPLAY;
use crate::protocol::ServerEvent;
use crate::stream_batching::UnbatchedSender;
use crate::turn_cancel_registry::ActiveTurnGuard;
use jcode_base::egress::RequiredProxyUnavailable;
use jcode_base::request_usage::{self, RequestContext, RequestPrefix, RequestRole};
use jcode_session_types::{AttemptClock, AttemptTiming, UnknownSpendReason};
use std::time::{Duration, Instant};
use tokio::time::{self, MissedTickBehavior};

/// Split off completed remote tool results. Calls still running stay in `tool_calls`.
pub fn take_relayed_round(
    text: &mut String,
    tool_calls: &mut Vec<ToolCall>,
    results: &mut std::collections::HashMap<String, (String, bool)>,
) -> Option<(Vec<ContentBlock>, Vec<ContentBlock>)> {
    if results.is_empty() || !tool_calls.iter().any(|tc| results.contains_key(&tc.id)) {
        return None;
    }
    let (done, pending): (Vec<ToolCall>, Vec<ToolCall>) = std::mem::take(tool_calls)
        .into_iter()
        .partition(|tc| results.contains_key(&tc.id));
    *tool_calls = pending;
    let mut assistant = Vec::new();
    if !text.trim().is_empty() {
        assistant.push(ContentBlock::Text {
            text: std::mem::take(text),
            cache_control: None,
        });
    }
    text.clear();
    let mut user = Vec::new();
    for tc in &done {
        assistant.push(tc.to_tool_use_block());
        let (content, is_error) = results.remove(&tc.id).unwrap_or_default();
        user.push(ContentBlock::ToolResult {
            tool_use_id: tc.id.clone(),
            content: super::cap_sdk_tool_content_for_history(&tc.name, content),
            is_error: is_error.then_some(true),
        });
    }
    Some((assistant, user))
}

#[cfg(test)]
#[path = "relayed_round_tests.rs"]
mod relayed_round_tests;

#[derive(Default)]
pub(super) struct ToolReceipts {
    native: crate::network_retry::NativeToolRequests,
    claimed: std::collections::HashSet<String>,
}

impl ToolReceipts {
    /// SDK errors are receipts too. They are never permission to run the same
    /// action locally, even if the provider supplies another start frame.
    pub(super) fn observe(&mut self, event: &StreamEvent, ended: bool) -> anyhow::Result<()> {
        match event {
            StreamEvent::ToolInputDelta(_)
            | StreamEvent::ToolInputDeltaFor { .. }
            | StreamEvent::ToolUseEnd
            | StreamEvent::ToolUseEndFor { .. }
            | StreamEvent::RetryRollback { .. }
                if ended =>
            {
                anyhow::bail!("{INFERENCE_NO_REPLAY}: draft continued after message completion")
            }
            StreamEvent::ToolUseStart { id, .. } => anyhow::ensure!(
                !ended && !id.trim().is_empty() && !self.claimed.contains(id),
                "{INFERENCE_NO_REPLAY}: late, empty or previously executed tool ID"
            ),
            StreamEvent::NativeToolCall { request_id: id, .. } => anyhow::ensure!(
                !ended && !id.trim().is_empty() && self.claimed.insert(id.clone()),
                "{INFERENCE_NO_REPLAY}: late, empty or duplicate native tool call"
            ),
            // SessionId and MessageEnd may precede an SDK tool receipt.
            StreamEvent::ToolResult {
                tool_use_id: id, ..
            } => anyhow::ensure!(
                !id.trim().is_empty() && self.claimed.insert(id.clone()),
                "{INFERENCE_NO_REPLAY}: empty or duplicate tool receipt"
            ),
            _ => {}
        }
        Ok(())
    }

    pub(super) fn finish_attempt(
        &mut self,
        provider: &dyn crate::provider::Provider,
        calls: &mut Vec<ToolCall>,
        ended: bool,
        incomplete: bool,
        stop_reason: Option<&str>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            ended,
            "{INFERENCE_NO_REPLAY}: stream ended before message completion"
        );
        crate::network_retry::validate_tool_call_ids(calls)?;
        // An agent may relay unmatched display-only tool rows. They are never
        // instructions for the outer loop or part of its next prompt.
        if provider.owns_agent_loop() || provider.relays_remote_agent_activity() {
            calls.clear();
            return Ok(());
        }
        if provider.handles_tools_internally() {
            calls.retain(|tc| super::JCODE_NATIVE_TOOLS.contains(&tc.name.as_str()));
        }
        if stop_reason.is_some_and(Agent::should_continue_after_stop_reason) {
            // A truncated batch is a draft, even when some siblings parsed.
            // The normal bounded continuation resumes without executing it.
            calls.clear();
            return Ok(());
        }
        anyhow::ensure!(
            !incomplete,
            "{INFERENCE_NO_REPLAY}: unfinished tool call at message completion"
        );
        if !calls.is_empty() {
            anyhow::ensure!(
                !Agent::is_guardrail_stop_reason(stop_reason)
                    && !stop_reason.is_some_and(|reason| {
                        let reason = reason.to_ascii_lowercase();
                        reason.contains("cancel") || reason.contains("error")
                    }),
                "{INFERENCE_NO_REPLAY}: tool calls in a stopped response"
            );
        }
        // A malformed call is never executed and may legitimately be repaired.
        for tc in calls.iter().filter(|tc| tc.validation_error().is_none()) {
            anyhow::ensure!(
                self.claimed.insert(tc.id.clone()),
                "{INFERENCE_NO_REPLAY}: tool call already has a receipt"
            );
        }
        Ok(())
    }
}

impl Agent {
    pub(super) async fn run_native_callback(
        &mut self,
        receipts: &mut ToolReceipts,
        request_id: String,
        tool_name: String,
        input: serde_json::Value,
    ) -> anyhow::Result<()> {
        use super::{NativeToolResult, ToolContext, ToolExecutionMode};
        use anyhow::Context;
        anyhow::ensure!(
            !self.provider.owns_agent_loop(),
            "{INFERENCE_NO_REPLAY}: unexpected native tool request from an agent"
        );
        let sender = receipts
            .native
            .claim(&request_id, self.provider.native_result_sender())?;
        // Do not execute if the provider cannot receive even one more result.
        let permit = sender.try_reserve().context(INFERENCE_NO_REPLAY)?;
        let result = if !input.is_object() || tool_name.trim().is_empty() {
            NativeToolResult::error(request_id, "Invalid native tool request".into())
        } else if let Err(error) = self.validate_tool_allowed(&tool_name) {
            NativeToolResult::error(request_id, error.to_string())
        } else {
            let ctx = ToolContext {
                session_id: self.session.id().to_owned(),
                message_id: self.session.id().to_owned(),
                tool_call_id: request_id.clone(),
                working_dir: self.working_dir().map(std::path::PathBuf::from),
                stdin_request_tx: self.stdin_request_tx.clone(),
                graceful_shutdown_signal: Some(self.graceful_shutdown.clone()),
                execution_mode: ToolExecutionMode::AgentTurn,
            };
            crate::telemetry::record_tool_call();
            let output = tokio::select! {
                biased;
                _ = self.graceful_shutdown.notified() => anyhow::bail!("{INFERENCE_NO_REPLAY}: native tool cancelled"),
                _ = sender.closed() => anyhow::bail!("{INFERENCE_NO_REPLAY}: native tool receiver closed"),
                output = super::tool_handoff::execute_with_background(
                    self.registry.clone(), tool_name.clone(), input.clone(), ctx,
                ) => output,
            };
            match output {
                Ok(output) => NativeToolResult::success(request_id, output.output),
                Err(mut error) => {
                    crate::telemetry::record_tool_failure();
                    if error.is::<crate::tool::remote_exec::UnknownToolOutcome>() {
                        let (_, blocks) = super::tool_error_result(&request_id, &mut error);
                        self.add_message(
                            Role::Assistant,
                            vec![super::ContentBlock::ToolUse {
                                id: request_id,
                                name: tool_name,
                                input,
                                thought_signature: None,
                            }],
                        );
                        self.add_message(Role::User, blocks);
                        self.checkpoint_stopped_tools()?;
                        return Err(error);
                    }
                    NativeToolResult::error(request_id, error.to_string())
                }
            }
        };
        anyhow::ensure!(
            !sender.is_closed(),
            "{INFERENCE_NO_REPLAY}: native result receiver closed"
        );
        permit.send(result);
        Ok(())
    }

    /// Once a remote effect is uncertain, preserve the error for the user,
    /// close unstarted sibling calls and stop instead of asking the model to
    /// solve a transport problem by potentially repeating the command.
    pub(super) fn checkpoint_stopped_tools(&mut self) -> anyhow::Result<()> {
        self.repair_missing_tool_outputs();
        self.session
            .save()
            .map_err(|e| e.context(INFERENCE_NO_REPLAY))
    }

    pub(super) fn checkpoint_receipts(
        &mut self,
        text: &mut String,
        calls: &mut Vec<ToolCall>,
        results: &mut std::collections::HashMap<String, (String, bool)>,
    ) -> anyhow::Result<()> {
        if results.is_empty() {
            return Ok(());
        }
        crate::network_retry::validate_tool_call_ids(calls)?;
        if let Some((assistant, user)) = take_relayed_round(text, calls, results) {
            self.add_message(Role::Assistant, assistant);
            self.add_message(Role::User, user);
            self.session
                .save()
                .map_err(|e| e.context(INFERENCE_NO_REPLAY))?;
        }
        Ok(())
    }

    /// A provider can fail via either the stream's Result or an Error event.
    /// Both must pass the same ownership, retry, and compaction checks.
    pub(super) fn prepare_stream_item(
        &mut self,
        item: anyhow::Result<StreamEvent>,
        committed: bool,
        text: &mut String,
        calls: &mut Vec<ToolCall>,
        results: &mut std::collections::HashMap<String, (String, bool)>,
    ) -> anyhow::Result<StreamEvent> {
        // A relay stream spans many individual inferences. A rollback only
        // replaces the latest, never any earlier completed tool work.
        if !results.is_empty() {
            self.checkpoint_receipts(text, calls, results)?;
        }
        let item =
            if self.provider.owns_agent_loop() || self.provider.relays_remote_agent_activity() {
                match item {
                    Ok(StreamEvent::Error {
                        message,
                        retry_after_secs,
                    }) => Err(super::StreamError::new(message, retry_after_secs).into()),
                    other => other,
                }
            } else {
                item
            };
        if (committed || self.provider.handles_tools_internally())
            && !self.provider.relays_remote_agent_activity()
        {
            match item {
                Err(error) => return Err(error.context(INFERENCE_NO_REPLAY)),
                Ok(StreamEvent::Error {
                    message,
                    retry_after_secs,
                }) => {
                    return Err(anyhow::Error::from(super::StreamError::new(
                        message,
                        retry_after_secs,
                    ))
                    .context(INFERENCE_NO_REPLAY));
                }
                Ok(StreamEvent::RetryRollback { .. }) => anyhow::bail!(
                    "{}: rejected rollback after execution",
                    crate::network_retry::INFERENCE_NO_REPLAY
                ),
                _ => {}
            }
        }
        item
    }
}

pub(super) fn stream_interruption(error: &anyhow::Error) -> Option<String> {
    if error
        .downcast_ref::<super::StreamError>()
        .is_some_and(|e| e.retry_after_secs.is_some())
    {
        return None;
    }
    crate::network_retry::classify_network_interruption(error.as_ref())
}

fn stream_keepalive_interval() -> Duration {
    if cfg!(test) {
        Duration::from_millis(50)
    } else {
        Duration::from_secs(30)
    }
}

pub(super) fn stream_keepalive_ticker() -> time::Interval {
    let interval = stream_keepalive_interval();
    let mut ticker = time::interval_at(time::Instant::now() + interval, interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    ticker
}

pub(super) fn send_stream_keepalive_mpsc(event_tx: &UnbatchedSender) {
    event_tx.send(ServerEvent::Pong {
        id: STREAM_KEEPALIVE_PONG_ID,
        native_ssh_protocol: None,
        capabilities: Vec::new(),
        user_connected_session_ids: None,
        daemon_identity: None,
        user_connected_session_dirs: None,
    });
}

impl Agent {
    pub(super) async fn prepare_provider_attempt(
        &mut self,
        budget: &super::spawn_budget::WorkerBudget<'_>,
        messages: &[Message],
        tools: &[ToolDefinition],
        system: &crate::prompt::SplitSystemPrompt,
    ) -> anyhow::Result<Option<StreamUsageRecorder>> {
        self.enforce_worker_request()?;
        let recorder = StreamUsageRecorder::new(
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

    pub(super) async fn wait_for_egress_mpsc(
        &self,
        proxy: &RequiredProxyUnavailable,
        has_partial_output: bool,
        events: &crate::stream_batching::BatchingSender,
    ) -> bool {
        if has_partial_output {
            let _ = events.send(ServerEvent::RetryRollback { attempt: 1, max: 1 });
        }
        let raw = events.unbatched();
        crate::egress_wait::until_reachable(
            self.session.id(),
            proxy,
            &self.graceful_shutdown,
            |phase| {
                let _ = events.send(ServerEvent::ConnectionPhase { phase });
            },
            || send_stream_keepalive_mpsc(&raw),
        )
        .await
    }

    pub(super) async fn wait_for_network_recovery_mpsc(
        &mut self,
        tracker: &mut crate::network_retry::NetworkRecoveryTracker,
        reason: &str,
        error_detail: &str,
        offline_only: bool,
        has_partial_output: bool,
        event_tx: &crate::stream_batching::BatchingSender,
    ) -> NetworkRecoveryAction {
        use crate::network_retry::{NetworkRecoveryOutcome, NetworkWaitNotice};

        let cancel_signal = self.graceful_shutdown.clone();
        let cancel_fut = async move {
            cancel_signal.notified().await;
        };
        tokio::pin!(cancel_fut);

        let raw_tx = event_tx.unbatched();
        let send_recovery_event = |event| {
            if let Err(error) = event_tx.send(event) {
                logging::debug(&format!(
                    "Network recovery event receiver disconnected: {error}"
                ));
            }
        };
        let mut rollback_emitted = false;
        let session_id = self.session.id().to_owned();

        let outcome = tracker
            .wait_for_recovery(
                offline_only,
                cancel_fut,
                |notice| {
                    if has_partial_output && !rollback_emitted {
                        rollback_emitted = true;
                        let (attempt, max) = match &notice {
                            NetworkWaitNotice::Offline { .. } => (1, 1),
                            NetworkWaitNotice::OnlineRetry { attempt, max, .. } => (*attempt, *max),
                        };
                        send_recovery_event(ServerEvent::RetryRollback { attempt, max });
                    }
                    match notice {
                        NetworkWaitNotice::Offline { listener_summary } => {
                            logging::warn(&format!(
                                "Network disconnect during turn for {}: {} ({}). Waiting for connectivity ({}).",
                                session_id, reason, error_detail, listener_summary
                            ));
                            send_recovery_event(ServerEvent::ConnectionPhase {
                                phase: crate::network_retry::waiting_for_network_connection_phase(
                                    &listener_summary,
                                ),
                            });
                            send_recovery_event(ServerEvent::StatusDetail {
                                detail: format!(
                                    "Network disconnected; waiting to reconnect ({})",
                                    listener_summary
                                ),
                            });
                        }
                        NetworkWaitNotice::OnlineRetry {
                            attempt,
                            max,
                            delay_secs,
                        } => {
                            logging::warn(&format!(
                                "Transient network error during turn for {}: {} ({}). Retrying in {}s ({}/{}).",
                                session_id, reason, error_detail, delay_secs, attempt, max
                            ));
                            send_recovery_event(ServerEvent::ConnectionPhase {
                                phase: crate::message::ConnectionPhase::Retrying { attempt, max }
                                    .to_string(),
                            });
                            send_recovery_event(ServerEvent::StatusDetail {
                                detail: format!(
                                    "Connection interrupted; retrying in {}s ({}/{})",
                                    delay_secs, attempt, max
                                ),
                            });
                        }
                    }
                },
                std::time::Duration::from_secs(20),
                || {
                    send_stream_keepalive_mpsc(&raw_tx);
                },
            )
            .await;

        match outcome {
            NetworkRecoveryOutcome::RestoredAfterOffline => {
                logging::info(&format!(
                    "Network connectivity restored for {}; automatically resuming turn",
                    self.session.id()
                ));
                send_recovery_event(ServerEvent::ConnectionPhase {
                    phase: crate::message::ConnectionPhase::Connecting.to_string(),
                });
                send_recovery_event(ServerEvent::StatusDetail {
                    detail: "Network restored; resuming...".to_string(),
                });
                NetworkRecoveryAction::Retry
            }
            NetworkRecoveryOutcome::RetryingWhileOnline { attempt, max } => {
                logging::info(&format!(
                    "Retrying turn for {} after transient network error ({}/{})",
                    self.session.id(),
                    attempt,
                    max
                ));
                send_recovery_event(ServerEvent::ConnectionPhase {
                    phase: crate::message::ConnectionPhase::Retrying { attempt, max }.to_string(),
                });
                NetworkRecoveryAction::Retry
            }
            NetworkRecoveryOutcome::Cancelled => {
                logging::info(&format!(
                    "Turn cancelled while waiting for network recovery in {}",
                    self.session.id()
                ));
                NetworkRecoveryAction::Cancelled
            }
            NetworkRecoveryOutcome::OnlineRetryBudgetExhausted { .. } => {
                NetworkRecoveryAction::GiveUp
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum AttemptEnd {
    NotSent,
    Unreported(UnknownSpendReason),
}

impl AttemptEnd {
    pub(super) fn error(error: &anyhow::Error, stream_open: bool) -> Self {
        for cause in error.chain() {
            if cause.is::<tokio::time::error::Elapsed>() {
                return Self::Unreported(UnknownSpendReason::Timeout);
            }
            if let Some(http) = cause.downcast_ref::<reqwest::Error>() {
                if http.is_connect() || http.is_builder() {
                    return Self::NotSent;
                }
                if http.is_timeout() {
                    return Self::Unreported(UnknownSpendReason::Timeout);
                }
                if http.status().is_some_and(|status| status.is_server_error()) {
                    return Self::Unreported(UnknownSpendReason::ServerError);
                }
            }
        }
        Self::stream_status(&format!("{error:#}"), stream_open)
    }

    pub(super) fn stream_status(message: &str, stream_open: bool) -> Self {
        let reason = if crate::network_retry::is_stream_idle_timeout_message(message) {
            UnknownSpendReason::Timeout
        } else if stream_open {
            UnknownSpendReason::StreamInterrupted
        } else {
            UnknownSpendReason::UnconfirmedSend
        };
        Self::Unreported(reason)
    }

    pub(super) fn stream_finished(completed: bool, cancelled: bool) -> Self {
        Self::Unreported(if completed {
            UnknownSpendReason::NoUsageReported
        } else if cancelled {
            UnknownSpendReason::Cancelled
        } else {
            UnknownSpendReason::StreamInterrupted
        })
    }
}

#[derive(Clone)]
struct AttemptAccounting {
    provider: String,
    model: String,
    api_method: String,
    metered_source: Option<String>,
    routed_account: Option<String>,
    estimated_input_tokens: u64,
}

/// An attempt that ended without usage. The agent books it against the
/// session, then calls [`UnknownSpend::write_ledger`] for durable sessions.
pub(super) struct UnknownSpend {
    attempt: AttemptAccounting,
    reason: UnknownSpendReason,
    estimated_input_tokens: u64,
    resolved_model: Option<String>,
}

impl UnknownSpend {
    pub(super) fn reason(&self) -> UnknownSpendReason {
        self.reason
    }

    pub(super) fn estimated_input_tokens(&self) -> u64 {
        self.estimated_input_tokens
    }

    pub(super) fn write_ledger(&self, session_id: &str) {
        let attempt = &self.attempt;
        let model = self.resolved_model.as_deref().unwrap_or(&attempt.model);
        if let Err(error) = jcode_base::request_usage::record_unknown(
            session_id,
            &attempt.provider,
            model,
            &attempt.api_method,
            self.reason,
            self.estimated_input_tokens,
        ) {
            crate::logging::warn(&format!("Cannot record unknown request usage: {error:#}"));
        }
        if let Some(source) = &attempt.metered_source {
            jcode_base::routing_meters::record_estimated_spend(
                source,
                attempt.routed_account.as_deref(),
                model,
                self.estimated_input_tokens,
            );
        }
    }
}

type StreamUsageSink = fn(&str, &str, &str, Option<&str>, [Option<u64>; 4]);

struct ObservedStreamUsage {
    provider: String,
    model: String,
    counters: [Option<u64>; 4],
}

#[derive(Default)]
struct AttemptRateDetails {
    tier: Option<String>,
    long_cache_writes: Option<u64>,
}

/// Keep the latest cumulative usage snapshot for one upstream response.
///
/// The drop path also runs when a task is cancelled or an error exits the loop.
/// Capture routing identity when usage arrives, rather than using the requested
/// model or consulting mutable routing state after compaction/tool execution.
pub(super) struct StreamUsageRecorder<
    F: FnMut(&str, &str, &str, Option<&str>, [Option<u64>; 4]) = StreamUsageSink,
> {
    session_id: String,
    observed: Option<ObservedStreamUsage>,
    resolved_model: Option<String>,
    rate: AttemptRateDetails,
    emit: F,
    attempt: Option<AttemptAccounting>,
    ledger: Option<Box<LedgerAttempt>>,
}

struct LedgerAttempt {
    request_id: String,
    miss: Option<(String, u64)>,
}

impl LedgerAttempt {
    fn new() -> Self {
        Self {
            request_id: uuid::Uuid::new_v4().to_string(),
            miss: None,
        }
    }
}

/// Headless and swarm workers are flagged debug for their control socket, yet
/// they make most provider requests. Only non-worker debug sessions are left
/// out of the ledger.
fn records_request_usage(session: &crate::session::Session) -> bool {
    !session.is_ephemeral()
        && (!session.is_debug()
            || session.is_swarm_worker()
            || (jcode_env::var("JCODE_TEST_SESSION").as_deref() == Ok("1")
                && crate::storage::running_with_sandboxed_home()))
}

impl StreamUsageRecorder {
    pub(super) fn new(
        session: &crate::session::Session,
        provider: &dyn crate::provider::Provider,
        messages: &[Message],
        tools: &[ToolDefinition],
        system: &crate::prompt::SplitSystemPrompt,
    ) -> Self {
        let model = provider.model();
        let family = TokenFamily::from_model(&model);
        let mut estimate =
            jcode_message_types::estimate_text(family, &system.static_part).saturating_add(
                jcode_message_types::estimate_text(family, &system.dynamic_part),
            );
        for message in messages {
            estimate =
                estimate.saturating_add(crate::compaction::message_token_estimate(family, message));
        }
        for tool in tools {
            estimate = estimate.saturating_add(tool.prompt_token_estimate(family));
        }
        let runtime = provider.runtime_display_name();
        let source = provider
            .direct_openai_compatible_route_parts()
            .map(|(_, method, _)| method)
            .filter(|method| method.starts_with("openai-compatible"))
            .unwrap_or_else(|| {
                jcode_base::provider_activity::source_key_for_provider_label(&runtime, None)
            });
        let routed_account = session.routed_key_account().map(str::to_owned);
        let metered = match provider.active_resolved_credential() {
            Some(credential) => !credential.is_subscription(),
            None => {
                routed_account.is_some()
                    || source.starts_with("openai-compatible")
                    || matches!(source.as_str(), "openrouter" | "azure-openai" | "bedrock")
            }
        };
        Self {
            session_id: session.id().to_string(),
            observed: None,
            resolved_model: None,
            rate: AttemptRateDetails::default(),
            emit: record_partial_stream_usage,
            ledger: records_request_usage(session).then(|| Box::new(LedgerAttempt::new())),
            attempt: Some(AttemptAccounting {
                provider: provider.name().to_owned(),
                model,
                api_method: session.route_api_method().unwrap_or_default().to_owned(),
                metered_source: metered.then_some(source),
                routed_account,
                estimated_input_tokens: estimate.max(1) as u64,
            }),
        }
    }

    pub(super) fn estimated_prompt_tokens(&self) -> u64 {
        self.attempt
            .as_ref()
            .map_or(0, |attempt| attempt.estimated_input_tokens)
    }

    fn book_spawn_attempt(&self, session: &mut crate::session::Session, end: AttemptEnd) {
        let Some(attempt) = self
            .attempt
            .as_ref()
            .filter(|_| session.is_swarm_worker() || session.spawn_grant().is_some())
        else {
            return;
        };
        let (prompt, output, cost) = match self.observed.as_ref() {
            Some(usage) => usage.price(attempt, self.resolved_model.as_deref(), &self.rate),
            None if matches!(end, AttemptEnd::NotSent) => {
                (0, 0, jcode_session_types::SpawnAttemptCost::NotSent)
            }
            None => (0, 0, jcode_session_types::SpawnAttemptCost::MissingUsage),
        };
        if let Err(error) = session.book_spawn_attempt(prompt, output, cost) {
            crate::logging::warn(&format!("could not persist worker attempt usage: {error}"));
        }
    }

    /// Closes the attempt. Returns the spend to book when it ended without usage.
    pub(super) fn end_attempt(&mut self, end: AttemptEnd) -> Option<UnknownSpend> {
        let reported = self.observed.is_some();
        if !reported
            && matches!(end, AttemptEnd::NotSent)
            && let Some(id) = self.request_id()
        {
            request_usage::mark_request_unsent(id);
        }
        let resolved_model = self.resolved_model.clone();
        self.finish();
        let attempt = self.attempt.take()?;
        match (reported, end) {
            (false, AttemptEnd::Unreported(reason)) => Some(UnknownSpend {
                estimated_input_tokens: attempt.estimated_input_tokens,
                attempt,
                reason,
                resolved_model,
            }),
            _ => None,
        }
    }

    /// Closes an attempt the provider rolled back and opens the retry.
    pub(super) fn end_for_retry(
        &mut self,
        provider: &dyn crate::provider::Provider,
    ) -> Option<UnknownSpend> {
        let retry = self.attempt.clone().map(|mut attempt| {
            attempt.provider = provider.name().to_owned();
            attempt.model = provider.model();
            attempt
        });
        let unknown = self.end_attempt(AttemptEnd::Unreported(
            UnknownSpendReason::StreamInterrupted,
        ));
        self.attempt = retry;
        if let Some(ledger) = &mut self.ledger {
            **ledger = LedgerAttempt::new();
        }
        unknown
    }

    pub(super) fn request_id(&self) -> Option<&str> {
        self.ledger
            .as_ref()
            .map(|ledger| ledger.request_id.as_str())
    }

    fn record_context(&self, session: &crate::session::Session, prefix: Option<RequestPrefix>) {
        if let Some(id) = self.request_id() {
            request_usage::record_request_context(RequestContext {
                request_id: id.to_owned(),
                session_id: self.session_id.clone(),
                role: if session.is_swarm_worker() {
                    RequestRole::Worker
                } else {
                    RequestRole::Root
                },
                profile: session.agent_profile().map(str::to_owned),
                prefix,
            });
        }
    }

    pub(super) fn note_cache_miss(&mut self, event: Option<&ServerEvent>) {
        if let Some(ledger) = &mut self.ledger
            && let Some(ServerEvent::KvCacheMiss {
                reason,
                missed_tokens,
                ..
            }) = event
        {
            ledger.miss = Some((reason.clone(), *missed_tokens));
        }
    }
}

impl ObservedStreamUsage {
    fn price(
        &self,
        attempt: &AttemptAccounting,
        resolved_model: Option<&str>,
        rate: &AttemptRateDetails,
    ) -> (u64, u64, jcode_session_types::SpawnAttemptCost) {
        use crate::provider::pricing::{
            AttemptTokenUsage, attempt_usage_cost_micros, metered_prompt_tokens,
        };
        use jcode_session_types::SpawnAttemptCost;

        let [input, output, cache_read, cache_write] = self.counters.map(Option::unwrap_or_default);
        let fallback =
            jcode_base::provider_activity::source_key_for_provider_label(&self.provider, None);
        let source = attempt.metered_source.as_deref().unwrap_or(&fallback);
        let estimate =
            attempt.metered_source.is_none() || source == "openai-compatible:opencode-go";
        let model = resolved_model.unwrap_or(&self.model);
        let prompt = metered_prompt_tokens(source, input, cache_read, cache_write);
        if self.counters[0].is_none() || self.counters[1].is_none() {
            return (prompt, output, SpawnAttemptCost::MissingUsage);
        }
        let cost = attempt_usage_cost_micros(
            source,
            model,
            AttemptTokenUsage {
                input,
                output,
                cache_read,
                cache_write,
                cache_write_long_ttl: rate.long_cache_writes,
            },
            rate.tier.as_deref(),
        );
        let cost = match (cost, estimate) {
            (Some(micros), true) => SpawnAttemptCost::ApiEquivalent(micros),
            (Some(micros), false) => SpawnAttemptCost::Metered(micros),
            (None, _) => SpawnAttemptCost::Unpriced,
        };
        (prompt, output, cost)
    }
}

impl<F: FnMut(&str, &str, &str, Option<&str>, [Option<u64>; 4])> StreamUsageRecorder<F> {
    pub(super) fn observe_tier(&mut self, tier: &str) {
        self.rate.tier = Some(tier.to_owned());
    }

    pub(super) fn observe_speed(&mut self, speed: jcode_message_types::SpeedMode) {
        if speed == jcode_message_types::SpeedMode::Fast {
            self.observe_tier("fast");
        }
    }

    pub(super) fn observe_long_cache_writes(&mut self, tokens: u64) {
        self.rate.long_cache_writes = Some(tokens);
    }

    pub(super) fn observe(&mut self, provider: &str, model: &str, counters: [Option<u64>; 4]) {
        if counters.iter().any(Option::is_some) {
            self.observed = Some(ObservedStreamUsage {
                provider: provider.to_string(),
                model: model.to_string(),
                counters,
            });
        }
    }

    /// Metadata can arrive before or after the usage frame. Keep it until the
    /// attempt is emitted, without changing the user's selected route.
    pub(super) fn resolve_model(&mut self, model: String) {
        let model = model.trim();
        if !model.is_empty() && model.len() <= 256 && !model.chars().any(char::is_control) {
            self.resolved_model = Some(model.to_string());
        }
    }

    pub(super) fn finish(&mut self) {
        let resolved_model = self.resolved_model.take();
        let rate = std::mem::take(&mut self.rate);
        if let Some(usage) = self.observed.take() {
            if let (Some(attempt), Some(ledger)) = (&self.attempt, &self.ledger) {
                usage.write_ledger(
                    attempt,
                    ledger,
                    &self.session_id,
                    resolved_model.as_deref(),
                    &rate,
                );
            }
            (self.emit)(
                &self.session_id,
                &usage.provider,
                &usage.model,
                resolved_model.as_deref(),
                usage.counters,
            );
        }
    }
}

impl ObservedStreamUsage {
    fn write_ledger(
        &self,
        attempt: &AttemptAccounting,
        ledger: &LedgerAttempt,
        session_id: &str,
        resolved_model: Option<&str>,
        rate: &AttemptRateDetails,
    ) {
        use jcode_session_types::SpawnAttemptCost;

        let [_, output, cache_read, cache_write] = self.counters;
        let (prompt, _, cost) = self.price(attempt, resolved_model, rate);
        let cached_input = cache_read.unwrap_or(0);
        let (cost_micros, estimated_cost) = match cost {
            SpawnAttemptCost::Metered(micros) => (Some(micros), false),
            SpawnAttemptCost::ApiEquivalent(micros) => (Some(micros), true),
            _ => (None, false),
        };
        // Partial responses may report a cache write before reporting input.
        let uncached_input = prompt
            .saturating_sub(cached_input)
            .max(cache_write.unwrap_or(0));
        let record = jcode_base::request_usage::RequestRecord {
            request_id: ledger.request_id.clone(),
            session_id: session_id.to_string(),
            provider: self.provider.clone(),
            model: resolved_model.unwrap_or(&self.model).to_string(),
            api_method: attempt.api_method.clone(),
            cached_input,
            uncached_input,
            cache_write,
            output: output.unwrap_or(0),
            cost_micros,
            estimated_cost,
            miss_reason: ledger.miss.as_ref().map(|(reason, _)| reason.clone()),
            missed_tokens: ledger.miss.as_ref().map_or(0, |(_, missed)| *missed),
        };
        let write = || jcode_base::request_usage::record(&record);
        let result = if tokio::runtime::Handle::try_current().is_ok_and(|handle| {
            handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        }) {
            tokio::task::block_in_place(write)
        } else {
            write()
        };
        if let Err(error) = result {
            crate::logging::warn(&format!("Cannot record request usage: {error:#}"));
        }
    }
}

impl<F: FnMut(&str, &str, &str, Option<&str>, [Option<u64>; 4])> Drop for StreamUsageRecorder<F> {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Report whatever usage a provider stream reported before it failed.
///
/// The normal `usage_report` is emitted after the stream completes. A stream
/// that errors (or is retried after compaction) still consumed the tokens the
/// provider already reported, so count them. `[input, output, cache_read,
/// cache_creation]`; a no-op when nothing was reported.
pub(super) fn record_partial_stream_usage(
    session_id: &str,
    provider: &str,
    model: &str,
    resolved_model: Option<&str>,
    [input, output, cache_read, cache_creation]: [Option<u64>; 4],
) {
    if input.is_none() && output.is_none() && cache_read.is_none() && cache_creation.is_none() {
        return;
    }
    crate::telemetry::record_provider_usage_with_model_attribution(
        Some(session_id),
        provider,
        model,
        resolved_model,
        crate::telemetry::UsageSource::Agent,
        crate::telemetry::ProviderUsage {
            input_tokens: input.unwrap_or(0),
            output_tokens: output.unwrap_or(0),
            cache_read_input_tokens: cache_read,
            cache_creation_input_tokens: cache_creation,
        },
    );
}

pub(super) enum NetworkRecoveryAction {
    Retry,
    Cancelled,
    GiveUp,
}

pub(super) struct AttemptRecorder<'a> {
    clock: Option<AttemptClock>,
    ended: Option<Instant>,
    history: &'a mut Vec<AttemptTiming>,
    turn: &'a ActiveTurnGuard,
}

fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}

impl<'a> AttemptRecorder<'a> {
    pub(super) fn new(history: &'a mut Vec<AttemptTiming>, turn: &'a ActiveTurnGuard) -> Self {
        Self {
            clock: Some(AttemptClock::new(now(), chrono::Utc::now())),
            ended: None,
            history,
            turn,
        }
    }

    pub(super) fn observe(&mut self, event: &StreamEvent) {
        let at = now();
        if matches!(event, StreamEvent::RetryRollback { .. }) {
            self.close(at);
            self.clock = Some(AttemptClock::new(at, chrono::Utc::now()));
        } else if let Some(clock) = &mut self.clock {
            clock.observe(event, at);
        }
    }

    pub(super) fn stop(&mut self) {
        self.ended.get_or_insert_with(now);
    }

    pub(super) fn pause(&mut self) {
        if let Some(clock) = &mut self.clock {
            clock.pause(now());
        }
    }

    pub(super) fn resume(&mut self) {
        if let Some(clock) = &mut self.clock {
            clock.resume(now());
        }
    }

    pub(super) fn output_tps_milli(&self, output: u64) -> Option<u64> {
        self.clock.as_ref()?.output_tps_milli(output, now())
    }

    pub(super) fn finish(mut self) -> AttemptTiming {
        self.close(now())
            .expect("one attempt is always open on a live recorder")
    }

    fn close(&mut self, at: Instant) -> Option<AttemptTiming> {
        let clock = self.clock.take()?;
        let at = self.ended.take().unwrap_or(at);
        let accepted = self
            .turn
            .cancel_accepted_at()
            .filter(|accepted| *accepted <= at);
        let timing = clock.finish(at, accepted);
        self.history.push(timing.clone());
        Some(timing)
    }
}

impl Drop for AttemptRecorder<'_> {
    fn drop(&mut self) {
        self.close(now());
    }
}

impl Agent {
    /// Closes a provider attempt and books it when it ended without usage.
    pub(in crate::agent) fn finish_attempt(
        &mut self,
        recorder: &mut StreamUsageRecorder,
        end: AttemptEnd,
    ) {
        if matches!(end, AttemptEnd::NotSent) {
            self.last_prefix_session = None;
        }
        recorder.book_spawn_attempt(&mut self.session, end);
        let unknown = recorder.end_attempt(end);
        self.book_unknown_spend(unknown);
    }

    pub(in crate::agent) fn finish_stream_attempt(
        &mut self,
        recorder: &mut StreamUsageRecorder,
        completed: bool,
    ) {
        let end = AttemptEnd::stream_finished(completed, self.is_graceful_shutdown());
        self.finish_attempt(recorder, end);
    }

    /// The provider is about to replay a request whose attempt failed
    /// mid-stream. Book the failed attempt, then admit the replay like a new
    /// round. The provider sends it only if this succeeds.
    pub(in crate::agent) async fn rollback_attempt(
        &mut self,
        recorder: &mut StreamUsageRecorder,
        budget: &mut super::spawn_budget::WorkerBudget<'_>,
    ) -> anyhow::Result<()> {
        recorder.book_spawn_attempt(
            &mut self.session,
            AttemptEnd::Unreported(UnknownSpendReason::StreamInterrupted),
        );
        let unknown = recorder.end_for_retry(self.provider.as_ref());
        self.book_unknown_spend(unknown);
        budget
            .admit_replay(&mut self.session, recorder.estimated_prompt_tokens())
            .await?;
        recorder.record_context(&self.session, None);
        Ok(())
    }

    fn book_unknown_spend(&mut self, unknown: Option<UnknownSpend>) {
        let Some(unknown) = unknown else {
            return;
        };
        self.session
            .record_unknown_spend(unknown.reason(), unknown.estimated_input_tokens());
        self.persist_session_best_effort("unknown provider spend");
        if records_request_usage(&self.session) {
            unknown.write_ledger(self.session.id());
        }
    }
}

impl Agent {
    /// Answers calls the model made after the turn was asked to finish, so
    /// every tool use keeps its paired result.
    pub(in crate::agent) fn refuse_finish_tools(
        &mut self,
        calls: &[ToolCall],
    ) -> anyhow::Result<()> {
        if !calls.is_empty() {
            self.add_message(
                Role::User,
                calls
                    .iter()
                    .map(|call| ContentBlock::ToolResult {
                        tool_use_id: call.id.clone(),
                        content: super::turn_loop_policy::FINISH_TOOL_REFUSAL.into(),
                        is_error: Some(true),
                    })
                    .collect::<Vec<_>>(),
            );
            self.session.save()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod usage_capture_tests {
    use super::*;
    use jcode_session_types::SpawnAttemptCost;

    #[test]
    fn swarm_workers_are_ledgered_and_other_debug_sessions_are_not() {
        let _env = jcode_base::storage::lock_test_env();
        let _unset = jcode_env::EnvVarGuard::remove("JCODE_TEST_SESSION");
        let mut session = crate::session::Session::create(None, None);
        assert!(records_request_usage(&session), "a root session");
        session.set_debug(true);
        assert!(!records_request_usage(&session), "a debug session");
        session.mark_swarm_worker();
        assert!(records_request_usage(&session), "a debug swarm worker");
    }

    #[test]
    fn openai_usage_is_priced_against_the_served_model_and_credential() {
        let mut attempt = AttemptAccounting {
            provider: "openai".into(),
            model: "gpt-6.1-terra".into(),
            api_method: "openai-oauth".into(),
            metered_source: None,
            routed_account: None,
            estimated_input_tokens: 300_000,
        };
        let usage = ObservedStreamUsage {
            provider: "openai".into(),
            model: attempt.model.clone(),
            counters: [Some(29_063), Some(59), Some(4_224), Some(0)],
        };
        let rate = AttemptRateDetails::default();
        assert_eq!(
            usage.price(&attempt, Some("gpt-6.2-sol"), &rate),
            (29_063, 59, SpawnAttemptCost::ApiEquivalent(50_691))
        );
        attempt.metered_source = Some("openai:api-key".into());
        assert_eq!(
            usage.price(&attempt, Some("gpt-6.2-sol"), &rate),
            (29_063, 59, SpawnAttemptCost::Metered(50_691))
        );
    }

    #[test]
    fn claude_usage_prices_cache_reads_and_writes_outside_fresh_input() {
        let usage = ObservedStreamUsage {
            provider: "anthropic".into(),
            model: "claude-opus-5-5".into(),
            counters: [Some(4), Some(208), Some(0), Some(42_090)],
        };
        let attempt = AttemptAccounting {
            provider: "anthropic".into(),
            model: usage.model.clone(),
            api_method: "claude-oauth".into(),
            metered_source: None,
            routed_account: None,
            estimated_input_tokens: 1,
        };
        let rate = AttemptRateDetails {
            tier: None,
            long_cache_writes: Some(0),
        };
        assert_eq!(
            usage.price(&attempt, None, &rate),
            (42_094, 208, SpawnAttemptCost::ApiEquivalent(214_626))
        );
    }

    #[test]
    fn response_model_metadata_is_late_bound_and_cleared_between_attempts() {
        let mut reports = Vec::new();
        {
            let mut recorder = StreamUsageRecorder {
                session_id: "session".into(),
                observed: None,
                resolved_model: None,
                rate: AttemptRateDetails::default(),
                attempt: None,
                ledger: None,
                emit: |_: &str, _: &str, requested: &str, resolved: Option<&str>, counts| {
                    reports.push((requested.to_string(), resolved.map(str::to_string), counts));
                },
            };
            recorder.observe("openrouter", "high", [Some(20), Some(2), None, None]);
            recorder.resolve_model("anthropic/claude-future-99".into());
            recorder.finish();
            // No metadata on the fallback attempt must not reuse the old ID.
            recorder.observe("openrouter", "high", [Some(30), Some(3), None, None]);
            recorder.finish();
            // Nor can a metadata-only attempt leak into the next response.
            recorder.resolve_model("failed-metadata-only".into());
            recorder.finish();
            recorder.observe("openrouter", "coder", [Some(40), Some(4), None, None]);
            recorder.resolve_model("actual-coder".into());
            recorder.resolve_model("\n\0".into());
            recorder.resolve_model("x".repeat(257));
            // Drop persists the last response with its valid metadata.
        }
        assert_eq!(reports.len(), 3);
        assert_eq!(reports[0].0, "high");
        assert_eq!(reports[0].1.as_deref(), Some("anthropic/claude-future-99"));
        assert_eq!(reports[1].1, None);
        assert_eq!(reports[2].0, "coder");
        assert_eq!(reports[2].1.as_deref(), Some("actual-coder"));
        assert_eq!(reports[2].2, [Some(40), Some(4), None, None]);
    }

    #[test]
    fn metadata_without_usage_does_not_invent_a_report() {
        let mut recorder = StreamUsageRecorder {
            session_id: "session".into(),
            observed: None,
            resolved_model: None,
            rate: AttemptRateDetails::default(),
            attempt: None,
            ledger: None,
            emit: |_: &str, _: &str, _: &str, _: Option<&str>, _| panic!("metadata is not usage"),
        };
        recorder.resolve_model("actual-model".into());
    }

    #[test]
    fn cumulative_usage_is_emitted_once_with_observed_fallback_identity() {
        let mut reports = Vec::new();
        {
            let mut recorder = StreamUsageRecorder {
                session_id: "worker-session".to_string(),
                observed: None,
                resolved_model: None,
                rate: AttemptRateDetails::default(),
                attempt: None,
                ledger: None,
                emit: |session: &str, provider: &str, model: &str, _: Option<&str>, counts| {
                    reports.push((
                        session.to_string(),
                        provider.to_string(),
                        model.to_string(),
                        counts,
                    ));
                },
            };
            recorder.observe("anthropic", "requested", [Some(10), Some(1), None, None]);
            recorder.observe(
                "anthropic",
                "served-fallback",
                [Some(10), Some(5), Some(100), None],
            );
            recorder.finish();
            recorder.finish();
        }
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].0, "worker-session");
        assert_eq!(reports[0].2, "served-fallback");
        assert_eq!(reports[0].3, [Some(10), Some(5), Some(100), None]);
    }

    #[test]
    fn error_exit_preserves_cached_only_usage_without_inventing_unreported_tokens() {
        let mut reports = Vec::new();
        let result: Result<(), ()> = {
            let mut recorder = StreamUsageRecorder {
                session_id: "worker-session".to_string(),
                observed: None,
                resolved_model: None,
                rate: AttemptRateDetails::default(),
                attempt: None,
                ledger: None,
                emit: |_: &str, _: &str, _: &str, _: Option<&str>, counts| reports.push(counts),
            };
            recorder.observe("anthropic", "model", [None, None, None, Some(20)]);
            Err(())
        };
        assert!(result.is_err());
        assert_eq!(reports, vec![[None, None, None, Some(20)]]);
        {
            let _unobserved = StreamUsageRecorder {
                session_id: "worker-session".to_string(),
                observed: None,
                resolved_model: None,
                rate: AttemptRateDetails::default(),
                attempt: None,
                ledger: None,
                emit: |_: &str, _: &str, _: &str, _: Option<&str>, _| {
                    panic!("invented unreported usage")
                },
            };
        }
    }

    #[tokio::test]
    async fn aborting_a_stream_task_preserves_already_observed_usage() {
        let reports = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = reports.clone();
        let (ready, observed) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut recorder = StreamUsageRecorder {
                session_id: "worker-session".to_string(),
                observed: None,
                resolved_model: None,
                rate: AttemptRateDetails::default(),
                attempt: None,
                ledger: None,
                emit: move |_: &str, _: &str, _: &str, _: Option<&str>, counts| {
                    captured.lock().unwrap().push(counts)
                },
            };
            recorder.observe(
                "openai",
                "served-model",
                [Some(100), Some(7), Some(90), None],
            );
            ready.send(()).unwrap();
            std::future::pending::<()>().await;
            recorder.finish();
        });
        observed.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(
            *reports.lock().unwrap(),
            vec![[Some(100), Some(7), Some(90), None]]
        );
    }
}

#[derive(Debug)]
pub(crate) struct UncheckpointedNativeTool;

impl std::fmt::Display for UncheckpointedNativeTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Cannot replay a request with an uncheckpointed native tool result")
    }
}
