use super::Agent;
use crate::message::{Role, StreamEvent, ToolCall};
use crate::network_retry::INFERENCE_NO_REPLAY;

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
        use super::tool_handoff::execute_with_background;
        use super::{NativeToolResult, ToolContext, ToolExecutionMode};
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
