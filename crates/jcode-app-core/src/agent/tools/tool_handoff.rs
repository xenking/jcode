use super::*;
use crate::message::{Role, StreamEvent, ToolCall};
use crate::network_retry::INFERENCE_NO_REPLAY;
use crate::tool::{BASH_HANDOFF, BashHandoff};
use jcode_serverless::gateway::{LiveBashHandoff, LiveTurnProgress};

/// Stops the tool when the turn drops its waiter, so a lost caller still
/// cancels the exact remote request. Disarm it before the work outlives the wait.
pub(super) struct AbortOnDrop(Option<tokio::task::AbortHandle>);

impl AbortOnDrop {
    pub(super) fn new<T>(work: &tokio::task::JoinHandle<T>) -> Self {
        Self(Some(work.abort_handle()))
    }

    pub(super) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

pub(super) fn foreground_budget() -> Duration {
    Duration::from_millis(crate::config::config().tools.auto_background_timeout_ms)
}

pub(super) fn automatic_handoff_reason(budget: Duration) -> String {
    format!("automatically after {} seconds", budget.as_secs_f64())
}

/// No tool call may hold a turn longer than this. Waits the model asks for are
/// capped below it, and anything still running at the ceiling moves to the
/// background so the turn continues. Tools awaiting owner input are exempt:
/// they wait for a person, not for work.
pub(crate) const MAX_BLOCKING_TOOL_WAIT: Duration =
    Duration::from_secs(crate::tool::MAX_BLOCKING_TOOL_WAIT_SECS);
const CODEMODE_APPROVAL_FOREGROUND_GRACE: Duration = Duration::from_secs(5 * 60);

/// How long a call may run in the foreground before it moves to the
/// background. `None` for an owner response or a coordinated rollout.
/// A disabled or oversized foreground budget still ends at [`MAX_BLOCKING_TOOL_WAIT`].
pub(super) fn handoff_budget(
    name: &str,
    input: &serde_json::Value,
    foreground: Duration,
) -> Option<Duration> {
    if crate::tool::applet::awaits_owner_input(name, input)
        || name == crate::tool::rollout_wait::NAME
    {
        return None;
    }
    if auto_background_allowed(name, input) && !foreground.is_zero() {
        return Some(foreground.min(MAX_BLOCKING_TOOL_WAIT));
    }
    Some(MAX_BLOCKING_TOOL_WAIT)
}

/// How long a call may run in the foreground. A call that stops to ask the
/// user (a gated MCP tool) waits for a person, not for work, so it is never
/// moved to the background. A `codemode` or `batch` call that may ask from
/// inside gets a foreground grace instead of a few seconds. A handoff ends
/// the live turn which owns the prompt.
pub(crate) async fn foreground_limit(
    registry: &Registry,
    name: &str,
    input: &serde_json::Value,
    session_id: &str,
    foreground: Duration,
) -> Option<Duration> {
    if registry.execution_requires_receipt(session_id, name)
        || registry.awaits_human(name, input, session_id).await
    {
        return None;
    }
    if registry
        .may_await_human_inside(name, input, session_id)
        .await
    {
        return Some(
            if Registry::resolve_tool_name_for_session(session_id, name) == "codemode" {
                CODEMODE_APPROVAL_FOREGROUND_GRACE
            } else {
                MAX_BLOCKING_TOOL_WAIT
            },
        );
    }
    handoff_budget(name, input, foreground)
}

pub(super) fn auto_background_allowed(name: &str, input: &serde_json::Value) -> bool {
    !(crate::tool::applet::awaits_owner_input(name, input)
        || name == "macos_computer_use"
        || matches!(
            (name, input.get("action").and_then(|value| value.as_str())),
            ("bg", Some("wait")) | ("swarm", Some("await_members")) | ("env", Some("wait"))
        ))
}

/// Name a handed-off task after the call's `intent`, so wait rows read
/// "Waiting for Run parser tests" instead of "Waiting for bash".
pub(super) fn handoff_display_name(input: &serde_json::Value) -> Option<String> {
    let intent = input.get("intent")?.as_str()?;
    let intent = intent.split_whitespace().collect::<Vec<_>>().join(" ");
    (!intent.is_empty()).then(|| crate::util::truncate_str(&intent, 28).to_string())
}

/// How long a cancelled tool gets to unwind itself before its wait is abandoned.
///
/// Tools that honour the turn signal (bash kills its process group, a fetch
/// drops its socket) return well inside this window and report what happened.
/// The grace exists so a tool that ignores cancellation cannot hold the turn
/// open: without a cancel branch in the wait, Esc left the session at
/// "thinking" for as long as the tool chose to run.
pub(super) const CANCEL_TOOL_GRACE: Duration = Duration::from_millis(750);

fn interrupted_tool_output(name: &str) -> crate::tool::ToolOutput {
    crate::tool::ToolOutput::new(format!(
        "Tool '{name}' was interrupted by the user before it finished. It was stopped; do not assume its effects are complete."
    ))
    .with_metadata(serde_json::json!({ "interrupted": true }))
}

/// SDK callbacks and nonstreaming turns use the same policy as TUI turns.
pub(in crate::agent) async fn execute_with_background(
    registry: Registry,
    name: String,
    input: serde_json::Value,
    ctx: ToolContext,
) -> Result<crate::tool::ToolOutput> {
    execute_with_background_budget(registry, name, input, ctx, foreground_budget()).await
}

pub(crate) async fn execute_with_background_budget(
    registry: Registry,
    name: String,
    input: serde_json::Value,
    ctx: ToolContext,
    budget: Duration,
) -> Result<crate::tool::ToolOutput> {
    let session_id = ctx.session_id.clone();
    let tool_name = name.clone();
    let bash_handoff =
        BashHandoff::for_tool(Registry::resolve_tool_name_for_session(&session_id, &name));
    let bash_handoff_for_tool = bash_handoff.clone();
    let tool_ctx = ctx.clone();
    let prepared =
        match crate::tool::mcp_approval::PREPARED.try_with(|slot| slot.borrow_mut().take()) {
            Ok(prepared) => prepared,
            Err(error) => {
                crate::logging::debug(&format!(
                    "No approval scope to transfer to the background tool: {error}"
                ));
                None
            }
        };
    let handoff = if prepared.is_some() {
        None
    } else {
        foreground_limit(&registry, &name, &input, &session_id, budget).await
    };
    let display_name = handoff_display_name(&input);
    let run = crate::tool::inline_html::for_call(
        &session_id,
        &name,
        run_tool(registry, tool_name, input, tool_ctx, bash_handoff_for_tool),
    );
    let work = crate::runtime_activity::spawn_session(&session_id, async move {
        crate::tool::mcp_approval::PREPARED
            .scope(std::cell::RefCell::new(prepared), run)
            .await
    })
    .ok_or_else(|| anyhow::anyhow!("Session transfer in progress; tool not accepted"))?;
    wait_for_started_tool(name, display_name, ctx, handoff, bash_handoff, work).await
}

pub(in crate::agent) async fn wait_for_started_read(
    name: String,
    input: serde_json::Value,
    ctx: ToolContext,
    started: Instant,
    work: tokio::task::JoinHandle<Result<crate::tool::ToolOutput>>,
) -> Result<crate::tool::ToolOutput> {
    let handoff = handoff_budget(&name, &input, foreground_budget())
        .map(|budget| budget.saturating_sub(started.elapsed()));
    wait_for_started_tool(name, handoff_display_name(&input), ctx, handoff, None, work).await
}

async fn wait_for_started_tool(
    name: String,
    display_name: Option<String>,
    ctx: ToolContext,
    handoff: Option<Duration>,
    bash_handoff: Option<BashHandoff>,
    mut work: tokio::task::JoinHandle<Result<crate::tool::ToolOutput>>,
) -> Result<crate::tool::ToolOutput> {
    let mut abort_on_drop = AbortOnDrop::new(&work);
    let mut shutdown = ctx.graceful_shutdown_signal;
    let shutdown_requested = async {
        match shutdown.as_mut() {
            Some(signal) => signal.notified().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(shutdown_requested);
    let incoming = crate::incoming_message::watch(&ctx.session_id);
    let can_handoff = handoff.is_some() && name != "bg";
    let reason = tokio::select! {
        biased;
        _ = &mut shutdown_requested => {
            // Give the tool a bounded chance to stop itself and report, then
            // abandon the wait. Aborting the task drops the tool future, which
            // runs its own cleanup (bash kills the process group).
            return match tokio::time::timeout(CANCEL_TOOL_GRACE, &mut work).await {
                Ok(joined) => joined.map_err(|e| anyhow::anyhow!("Tool task panicked: {}", e))?,
                Err(_) => {
                    if !crate::turn_cancel_registry::cancellation_stops_running_work(&ctx.session_id) {
                        abort_on_drop.disarm();
                    }
                    Ok(interrupted_tool_output(&name))
                }
            };
        }
        result = &mut work => return result.map_err(|e| anyhow::anyhow!("Tool task panicked: {}", e))?,
        _ = incoming.arrived(), if can_handoff && bash_handoff.is_none() => {
            "to respond to the user message".to_owned()
        }
        _ = wait_for_automatic_handoff(handoff, bash_handoff.as_ref()) => {
            automatic_handoff_reason(handoff.unwrap_or_default())
        }
    };
    if let Some(handoff) = &bash_handoff {
        handoff.request.fire();
        return match tokio::time::timeout(CANCEL_TOOL_GRACE, &mut work).await {
            Ok(result) => result.map_err(|error| anyhow::anyhow!("Tool task panicked: {error}"))?,
            Err(_) => anyhow::bail!("Bash did not acknowledge background handoff"),
        };
    }
    let handoff = adopt_tool_call(
        &name,
        display_name,
        &ctx.session_id,
        &ctx.tool_call_id,
        &reason,
        work,
    )
    .await;
    abort_on_drop.disarm();
    Ok(
        crate::tool::ToolOutput::new(handoff)
            .with_metadata(serde_json::json!({"background": true})),
    )
}

pub(super) async fn adopt_tool_call(
    name: &str,
    display_name: Option<String>,
    session_id: &str,
    call_id: &str,
    reason: &str,
    work: tokio::task::JoinHandle<Result<crate::tool::ToolOutput>>,
) -> String {
    use crate::tool::codemode_ledger::{error_summary, output_summary};

    let (link, work) = if jcode_session_types::is_receipted_wrapper(name) {
        struct AbortOnDrop(tokio::task::JoinHandle<Result<crate::tool::ToolOutput>>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let mut work = AbortOnDrop(work);
        let name = name.to_owned();
        let session = session_id.to_owned();
        let call = call_id.to_owned();
        let (link, handoff) = tokio::sync::oneshot::channel::<String>();
        let work = tokio::spawn(async move {
            let handoff = handoff.await;
            let result = (&mut work.0).await?;
            let summary = match &result {
                Ok(output) => output_summary(&name, output),
                Err(error) => error_summary(error),
            };
            if let Some(summary) = summary
                && let Ok(handoff) = handoff
                && let Err(error) = tokio::task::spawn_blocking(move || {
                    crate::session::store_background_receipts(&session, &call, &handoff, *summary)
                })
                .await
                .unwrap_or_else(|error| Err(error.into()))
            {
                crate::logging::warn(&format!(
                    "Could not store background tool receipts: {error}"
                ));
            }
            result
        });
        (Some(link), work)
    } else {
        (None, work)
    };

    let info = crate::background::global()
        .adopt_with_options(name, display_name, session_id, true, false, work)
        .await;
    let handoff = format!(
        "Tool '{name}' was moved to background {reason} (task_id: {}).\n\n{}",
        info.task_id,
        crate::tool::BACKGROUND_WAIT_GUIDANCE
    );
    if let Some(link) = link
        && link.send(handoff.clone()).is_err()
    {
        crate::logging::debug("The background receipt recorder stopped during handoff");
    }
    handoff
}

/// Captures the turn's receipt observers now, on the executor's task. The
/// returned future may run on a spawned task that cannot see them.
pub(in crate::agent) fn run_tool(
    registry: Registry,
    name: String,
    input: serde_json::Value,
    ctx: ToolContext,
    bash_handoff: Option<BashHandoff>,
) -> impl std::future::Future<Output = Result<crate::tool::ToolOutput>> + Send + use<> {
    let needs_receipt = registry.execution_requires_receipt(&ctx.session_id, &name);
    // A foreground worker can lose its receipt before the parent joins it.
    let report = needs_receipt
        .then(LiveTurnProgress::failure_reporter)
        .flatten()
        .map(|report| Arc::new(report) as crate::tool::ReceiptReporter);
    // A nested call never inherits a coordinator's right to hand off. Only
    // the matching remote receipt can arm this listener after admission.
    let remote_handoff = (needs_receipt
        && ctx.execution_mode == ToolExecutionMode::AgentTurn
        && Registry::resolve_tool_name_for_session(&ctx.session_id, &name) == "bash")
        .then(|| LiveBashHandoff::capture(&ctx.session_id, &ctx.tool_call_id))
        .flatten();
    async move {
        let execution = registry.execute(&name, input, ctx);
        let execution = crate::tool::FOREGROUND_RECEIPTS.scope(report, execution);
        let execution = crate::tool::remote_exec::LIVE_BASH_HANDOFF
            .scope(std::cell::Cell::new(remote_handoff), execution);
        match bash_handoff {
            Some(handoff) => BASH_HANDOFF.scope(handoff, execution).await,
            None => execution.await,
        }
    }
}

async fn wait_for_automatic_handoff(budget: Option<Duration>, bash: Option<&BashHandoff>) {
    let Some(budget) = budget else {
        return std::future::pending().await;
    };
    if let Some(bash) = bash {
        // The registry may spend the entire budget in policy hooks before
        // there is a foreground Bash process that can acknowledge handoff.
        tokio::time::sleep_until(bash.started_at().await + budget).await;
    } else {
        tokio::time::sleep(budget).await;
    }
}

/// Returns true for an automatic handoff, false for a user/reload signal.
pub(super) async fn wait_for_tool_handoff(
    bg: &InterruptSignal,
    shutdown: &InterruptSignal,
    budget: Option<Duration>,
    bash: Option<&BashHandoff>,
) -> bool {
    tokio::select! {
        biased;
        _ = shutdown.notified() => false,
        _ = async {
            bg.notified().await;
            if let Some(bash) = bash {
                bash.started_at().await;
            }
        } => false,
        _ = wait_for_automatic_handoff(budget, bash) => true,
    }
}

impl Agent {
    /// Called only after automatic continuations have been exhausted.
    pub(in crate::agent) fn incomplete_turn_stop(stop_reason: Option<&str>) -> Option<ServerEvent> {
        let reason = stop_reason?;
        if Self::should_continue_after_stop_reason(reason)
            || Self::is_stranded_tool_use_stop(Some(reason))
        {
            Some(ServerEvent::TurnStopped {
                reason: crate::protocol::TurnStopReason::LimitReached,
                message: format!(
                    "The provider stopped with {reason} after automatic continuation attempts were exhausted. Output may be incomplete."
                ),
                provider_stop_reason: Some(reason.to_string()),
            })
        } else {
            None
        }
    }
}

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
        use crate::tool::remote_exec::UnknownToolOutcome;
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
            let needs_receipt = self
                .registry
                .execution_requires_receipt(&ctx.session_id, &tool_name);
            let work = execute_with_background(
                self.registry.clone(),
                tool_name.clone(),
                input.clone(),
                ctx,
            );
            let output = tokio::select! {
                biased;
                _ = self.graceful_shutdown.notified() => anyhow::bail!("{INFERENCE_NO_REPLAY}: native tool cancelled"),
                // Never start on a closed channel. Once started, a ready tool
                // result (including a typed loss) takes precedence over close.
                output = async {
                    if sender.is_closed() {
                        return None;
                    }
                    self.auto_poke_guard = Default::default();
                    crate::telemetry::record_tool_call();
                    Some(work.await)
                } => output,
                _ = sender.closed() => needs_receipt.then(|| {
                    Err(UnknownToolOutcome::new(
                        "The native callback closed before the tool returned a receipt."
                    ).into())
                }),
            };
            let Some(output) = output else {
                anyhow::bail!("{INFERENCE_NO_REPLAY}: native tool receiver closed")
            };
            match output {
                Ok(output) => NativeToolResult::success(request_id, output.output),
                Err(mut error) => {
                    crate::telemetry::record_tool_failure();
                    if error.is::<UnknownToolOutcome>() {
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
}

#[cfg(test)]
#[path = "turn_streaming_mpsc_handoff_tests.rs"]
mod handoff_tests;

pub(super) fn reload_interrupted_tool_result(tc: &ToolCall, elapsed_secs: f64) -> (String, bool) {
    if tc.name == "selfdev" {
        return ("Reload initiated. Process restarting...".to_string(), false);
    }

    let action = tc.input.get("action").and_then(serde_json::Value::as_str);
    let fate = match (tc.name.as_str(), action) {
        ("bg", Some("wait")) => Some(
            "Bash commands keep running across reloads, but other in-process tasks that did not finish within the reload grace period were stopped.",
        ),
        ("swarm", Some("await_members")) => Some("The awaited agents may still be running."),
        _ => None,
    };
    if let Some(fate) = fate {
        return (
            format!(
                "[Tool '{}' wait interrupted by server reload after {:.1}s. {} Rerun the same tool call to resume the wait and see the final status. Input: {}]",
                tc.name, elapsed_secs, fate, tc.input
            ),
            false,
        );
    }

    (
        format!(
            "[Tool '{}' interrupted by server reload after {:.1}s]",
            tc.name, elapsed_secs
        ),
        true,
    )
}
