//! Pending control reply contracts and terminal error correlation.

use super::{ApiEvent, BridgeState, ErrorCode, ServerFrame, Value};

#[derive(Debug, Clone, PartialEq)]
pub(super) enum SimpleKind {
    QueueControl,
    QueueSnapshot,
    /// A swarm DM: `queued` once jcode kept it instead of waking the recipient.
    AgentMessage {
        queued: bool,
    },
    QueueRemoval,
    QueueEdit,
    RuntimeCommand,
    PersistentBudget(String),
    StoredResult {
        session: String,
        call: String,
        handle: String,
    },
    Detach,
    Tools,
    ToolControl,
    Ping,
    History,
    HistoryPage,
    HistoryImageChunk,
    SessionImages,
    PromptPreviews,
    SessionImage,
    ContextBreakdown,
    ShakeTools,
    CompactedHistory,
    /// Receipt-only controls: cancel, soft interrupts, auth/usage invalidation,
    /// and the legacy background-tool fallback. Their handlers do not reject
    /// the control after ack (an idle interrupt can separately fail its turn).
    Ok,
    /// Fallible controls acknowledge receipt first, then finish with done/error.
    OkOnDone,
    /// Rewind controls finish with a replacement history rather than done.
    OkOnHistory,
    /// Awaiting `model_changed`, which carries its own error field.
    Model,
    /// Awaiting `model_change_cancelled`, the answer to withdrawing a queued
    /// model switch.
    ModelSwitchCancel,
    ContextCap,
    /// Awaiting `compaction_threshold_changed`.
    CompactionThreshold,
    /// Awaiting `routing_status`, the text answer to a routing intent.
    Routing,
    /// Awaiting `reasoning_effort_changed`.
    ReasoningEffort,
    SpeedMode,
    /// Awaiting `compacted_history`.
    Compact,
    /// Awaiting the catalog reply that answers `list_models`.
    Models,
    RuntimeInfo,
    /// Awaiting `background_tool_result`.
    BackgroundTool,
    /// Awaiting `soft_interrupts_cancelled`.
    SoftInterruptCancel,
    /// Awaiting `client_ask_state`, the answer to opening or updating a
    /// client ask.
    ClientAsk,
    /// Awaiting `client_asks`.
    ClientAskList,
    /// Awaiting the daemon's `session_closed` reply to `close_session`.
    SessionClosed,
    Credential {
        provider: String,
        configured: bool,
    },
}

impl BridgeState {
    /// A rejected control is not a failed model turn. Preserve streaming state
    /// and correlate only its request, retiring its completion bookkeeping.
    pub(super) fn control_error_reply(&mut self, id: u64, event: &Value) -> Option<ServerFrame> {
        let index = self
            .pending_simple
            .iter()
            .position(|(pending_id, _, kind)| {
                *pending_id == id
                    && matches!(
                        kind,
                        SimpleKind::QueueControl
                            | SimpleKind::QueueSnapshot
                            | SimpleKind::QueueRemoval
                            | SimpleKind::Tools
                            | SimpleKind::ToolControl
                            | SimpleKind::OkOnDone
                            | SimpleKind::AgentMessage { .. }
                            | SimpleKind::Routing
                            | SimpleKind::OkOnHistory
                            | SimpleKind::CompactedHistory
                            | SimpleKind::HistoryPage
                            | SimpleKind::HistoryImageChunk
                            | SimpleKind::SessionImages
                            | SimpleKind::PromptPreviews
                            | SimpleKind::SessionImage
                            | SimpleKind::ContextBreakdown
                            | SimpleKind::ShakeTools
                            | SimpleKind::StoredResult { .. }
                            | SimpleKind::PersistentBudget(_)
                            | SimpleKind::ClientAsk
                            | SimpleKind::ClientAskList
                    )
            })?;
        let (_, api_id, _) = self.pending_simple.remove(index);
        self.pending_control_done_ids.remove(&id);
        self.pending_activity_snapshots.remove(&id);
        Some(ServerFrame::reply(
            api_id,
            ApiEvent::Error {
                code: ErrorCode::Internal,
                message: event["message"].as_str().unwrap_or("").to_string(),
            },
        ))
    }
}
