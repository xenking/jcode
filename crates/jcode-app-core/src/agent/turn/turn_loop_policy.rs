//! Continuation retry limits and turn-loop nudges.

use super::*;
use crate::turn_cancel_registry::{ActiveTurnGuard, StopIntent};

pub(super) const FINISH_TOOL_REFUSAL: &str =
    "Tool not run: the turn is finishing. Summarize the completed work and what remains.";

#[derive(Default)]
pub(super) enum FinishPhase {
    #[default]
    Open,
    RetryWithoutTools,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FinishRequest {
    Summary,
    NoTools,
}

impl FinishPhase {
    pub(super) fn start(&self, turn: &ActiveTurnGuard) -> Option<(FinishRequest, Message)> {
        let StopIntent::FinishNow { reason } = turn.stop_intent() else {
            return None;
        };
        let mode = match self {
            Self::Open => FinishRequest::Summary,
            Self::RetryWithoutTools => FinishRequest::NoTools,
        };
        Some((mode, finish_instruction(&reason)))
    }
}

pub(in crate::agent) fn finish_instruction(reason: &str) -> Message {
    let mut message = Message::user(&format!(
        "<system-reminder>Finish the current turn now ({reason}). Do not call any tools. Summarize what is done and what remains in your final response.</system-reminder>"
    ));
    message.timestamp = None;
    message.into_request_only()
}

impl Agent {
    /// Stable opening of the continuation injected by
    /// [`Self::maybe_continue_empty_post_tool_response`].
    ///
    /// `messages_end_with_tool_result` treats any User-role text opening with
    /// `<system-reminder>` as evidence that tool results are in play. Without
    /// excluding this one specifically, the injected continuation keeps that
    /// signal true on the following turn by itself, so each whitespace-only
    /// response appends another one and spends another API call.
    pub(crate) const EMPTY_POST_TOOL_CONTINUATION_PREFIX: &str =
        "<system-reminder>The previous provider response was empty after tool results.";

    pub(super) fn count_compaction_retry(retries: &mut u32) -> Result<()> {
        *retries += 1;
        if *retries > Self::MAX_CONTEXT_LIMIT_RETRIES {
            logging::warn("Context-limit compaction retry limit reached; giving up");
            anyhow::bail!(
                "Context limit exceeded after {} compaction retries",
                Self::MAX_CONTEXT_LIMIT_RETRIES
            );
        }
        Ok(())
    }
    /// Maximum number of context-limit compaction retries before giving up.
    pub(in crate::agent) const MAX_CONTEXT_LIMIT_RETRIES: u32 = 5;
    pub(in crate::agent) const MAX_INCOMPLETE_CONTINUATION_ATTEMPTS: u32 = 3;
    /// Retries allowed when the provider returns an empty response right after
    /// tool results. This is a transient provider hiccup, not a signal that the
    /// task is finished, so a single retry is too few: one empty response
    /// observed once in 43 turns silently ended a 20-hour benchmark run with the
    /// task half-done. The counter is per turn-loop, so a genuinely finished
    /// agent still exits promptly.
    pub(crate) const MAX_EMPTY_POST_TOOL_CONTINUATION_ATTEMPTS: u32 = 5;
    pub(in crate::agent) const SEQUENTIAL_TOOL_ROUNDS_BEFORE_BATCH_NUDGE: u32 = 3;
    pub(in crate::agent) const BATCH_NUDGE: &str = "<system-reminder>Several tool calls have been made one at a time. If the next independent operations can run concurrently, use the batch tool instead of making more sequential calls. Keep sequential calls when one result is required to decide the next operation.</system-reminder>";
    pub(in crate::agent) const TOOL_CALLS_BEFORE_TODO_NUDGE: usize = 20;
    pub(in crate::agent) const TODO_NUDGE: &str = "<system-reminder>Many tool calls have been made but this session has no todos. Use the todo tool to plan and track this task.</system-reminder>";
    pub(in crate::agent) fn update_sequential_tool_rounds(
        current: u32,
        tool_count: usize,
        used_batch: bool,
    ) -> u32 {
        if tool_count == 1 && !used_batch {
            current.saturating_add(1)
        } else {
            0
        }
    }

    pub(in crate::agent) fn should_inject_batch_nudge(
        pending: bool,
        batch_available: bool,
    ) -> bool {
        pending && batch_available
    }

    pub(super) fn finalize_request_messages(
        &mut self,
        messages: &mut Vec<Message>,
        tools: &[ToolDefinition],
        ephemeral_memory: Option<Message>,
        guardrail_retry_prompt: &mut Option<Message>,
        budget_notice: Option<String>,
        finish_request: Option<(FinishRequest, Message)>,
    ) -> usize {
        if finish_request.is_none()
            && guardrail_retry_prompt.is_none()
            && budget_notice.is_none()
            && let Some(reminder) = self.stage_reminder(tools)
        {
            messages.push(reminder);
        }
        self.record_client_cache_request(messages);
        let durable_message_count = messages.len();

        // Request-only messages follow every durable block. A reload nudge
        // only makes this particular continuation valid on the wire.
        messages.extend(ephemeral_memory);
        messages.extend(guardrail_retry_prompt.take());
        messages.extend(budget_notice.map(|notice| Message::user(&notice).into_request_only()));
        messages.extend(finish_request.map(|(_, message)| message));
        if let Some(mut nudge) = super::messages::trailing_assistant_nudge(messages) {
            nudge.timestamp = None;
            messages.push(nudge.into_request_only());
        }
        durable_message_count
    }

    pub(super) fn take_plan_limit_reminder(&mut self) -> Option<Message> {
        // Background features (memory recall) can hit a plan limit with no
        // visible failure. Surface it once through the agent so every UI
        // shows the upgrade prompt instead of silently degrading.
        // Agents without memory (auth smoke tests, headless probes) leave
        // the notice for a user-facing session.
        let notice = (self.memory_enabled && !self.provider.owns_agent_loop())
            .then(crate::subscription_notice::take)
            .flatten()?;
        crate::subscription_notice::show_upgrade_card(&notice, self.session.id());
        Some(self.append_model_reminder(&Self::plan_limit_reminder(&notice)))
    }

    pub(in crate::agent) fn plan_limit_reminder(
        notice: &crate::subscription_notice::QuotaExceeded,
    ) -> String {
        format!(
            "<system-reminder>Jcode plan limit: {notice} An upgrade card with a button is already shown to the user in the chat. Mention the limit in one short sentence, including the upgrade link if one is given. Do not open checkout or purchase anything. Continue the task without that feature.</system-reminder>"
        )
    }
}
