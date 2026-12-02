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
    Closed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FinishRequest {
    Summary,
    NoTools,
}

impl FinishPhase {
    pub(super) fn start(&mut self, turn: &ActiveTurnGuard) -> Option<(FinishRequest, Message)> {
        let StopIntent::FinishNow { reason } = turn.stop_intent() else {
            return None;
        };
        let mode = match self {
            Self::Open => FinishRequest::Summary,
            Self::RetryWithoutTools => FinishRequest::NoTools,
            Self::Closed => return None,
        };
        *self = Self::Closed;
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
    pub(super) fn refuse_finish_tools(&mut self, calls: &[ToolCall]) -> Result<()> {
        if !calls.is_empty() {
            self.add_message(
                Role::User,
                calls
                    .iter()
                    .map(|call| ContentBlock::ToolResult {
                        tool_use_id: call.id.clone(),
                        content: FINISH_TOOL_REFUSAL.into(),
                        is_error: Some(true),
                    })
                    .collect::<Vec<_>>(),
            );
            self.session.save()?;
        }
        Ok(())
    }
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

    pub(in crate::agent) fn plan_limit_reminder(
        notice: &crate::subscription_notice::QuotaExceeded,
    ) -> String {
        format!(
            "<system-reminder>Jcode plan limit: {notice} An upgrade card with a button is already shown to the user in the chat. Mention the limit in one short sentence, including the upgrade link if one is given. Do not open checkout or purchase anything. Continue the task without that feature.</system-reminder>"
        )
    }
}
