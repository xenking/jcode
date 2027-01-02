//! Stable, versioned client API for the jcode harness (agent runtime).
//!
//! This crate defines the *public* boundary between the harness and any UI
//! (TUI, desktop, web, scripts). It is deliberately smaller than the internal
//! `jcode-protocol`: only curated, stable surface lives here.
//!
//! Design rules (see docs/HARNESS_API_AND_DESKTOP_REWRITE.md):
//! - Every frame is one JSON object on one line (NDJSON).
//! - Every frame carries `v`, the protocol major version.
//! - Clients must ignore unknown fields and skip unknown event kinds
//!   (both enums carry an `Unknown` catch-all via `#[serde(other)]`-style
//!   fallback on deserialization).
//! - Additive changes bump `API_VERSION_MINOR`; breaking changes bump
//!   `API_VERSION_MAJOR` and must be negotiated in the handshake.
#![deny(unsafe_code)]

use serde::{Deserialize, Serialize};

mod await_state;
mod client;
pub mod desktop_control;
mod edit_stats;
mod events;
pub mod inline_html;
mod memory_activity;
pub mod project_mcp;
pub use edit_stats::{
    enrich_sessions_from_edit_stats, enrich_sessions_from_local_edit_stats, record_session_edit,
};
pub use memory_activity::{
    MemoryActivitySnapshot, MemoryPipeline, MemoryState, MemoryStepResult, MemoryStepStatus,
};
mod requests;
mod transcription;
pub use transcription::{
    MAX_TRANSCRIBE_STREAM_SAMPLES, TRANSCRIBE_STREAM_CAPABILITY, TranscribeOp, TranscribeStream,
    TranscriptStream,
};
mod runtime_commands;
pub use jcode_protocol::SessionFollowupPolicy;
pub use jcode_protocol::{MAX_PROMPT_PREVIEWS, PromptPreview};
pub use runtime_commands::{
    ModelRouteInfo, PERSISTENT_BUDGET_CAPABILITY, PersistentBudget, RuntimeCommand,
    RuntimeCommandOutput,
};
mod search;
pub use search::{
    SessionSearchHighlight, SessionSearchHit, SessionSearchResults, SessionSearchRole,
};
mod blocking_io;
mod sockets;
mod swarm_metadata;
pub mod transcript;
mod worker_meta;
mod workspace;

pub use await_state::{PendingAwait, pending_awaits_for_session, pending_awaits_in};
pub use blocking_io::forbid_blocking_local_io;
pub use client::{FrameError, HarnessClient, read_frame, write_frame};
pub use events::*;
pub use jcode_applet_types;
pub use jcode_message_types::{ConversationPart, PersistentTurnState};
pub use jcode_message_types::{SpeedAvailability, SpeedMode, SpeedOption};
pub use jcode_protocol::AskBody;
pub use jcode_protocol::{
    AttachedReply, REPLY_ATTACHMENTS_CAPABILITY, ReplyAttachment, ReplyTarget,
};
pub use jcode_protocol::{ModeState, ModeStateSource, SkillAdvice, SkillSuggestion};
pub use jcode_selfdev_types::ServingIdentity;
pub use jcode_session_types::SessionImageRef;
pub use jcode_session_types::desktop_state::{
    DESKTOP_STATE_CAPABILITY, DesktopStateChange, DesktopStateEntry, DesktopStateRejection,
};
pub use jcode_session_types::routing::{
    ROUTE_PIN_CAPABILITY, ROUTING_CAPABILITY, RoutingAccountView, RoutingApiKeyView,
    RoutingBudgetView, RoutingCapacityView, RoutingGateChoice, RoutingGateLimit,
    RoutingGateModelChoice, RoutingGateOption, RoutingGateTarget, RoutingGateWait,
    RoutingIntentAction, RoutingKeyView, RoutingRoutePin, RoutingRoutePinScope, RoutingView,
    RoutingWindowView,
};
pub use jcode_session_types::{
    ApprovalChoice, AskAnswer, AskOption, AskQuestion, AskResponse, CONTEXT_BREAKDOWN_CAPABILITY,
    ContextActionForecast, ContextActionMeasurement, ContextActionSavings, ContextActionStatus,
    ContextBreakdown, ContextBreakdownCategory, ContextBreakdownKind, ContextConversationBreakdown,
    ContextConversationPart, ContextConversationTool, ContextMeter, ContextMeterState,
    ContextOccupancySource, ContextOnDemandTools, SHAKE_TOOLS_CAPABILITY, SessionCatalogActivity,
    SessionCatalogContext, SessionOrigin, ShakeToolsAction, ShakeToolsResult, ShakeToolsStats,
    ToolApproval,
};
pub use jcode_session_types::{AskOpener, ClientAskResolution, OpenClientAsk};
pub use jcode_session_types::{
    Attachment, FILE_ATTACHMENTS_CAPABILITY, RewindAnchor, RewindMessageKey, StoredAttachment,
    TurnStopReason,
};
pub use jcode_session_types::{
    CodemodeCall, CodemodeCallStatus, CodemodeDirection, CodemodeStatus, CodemodeSubject,
    CodemodeSummary, MemoryDisplay, MemoryDisplayAction, MemoryDisplayItem,
};
pub use jcode_session_types::{SIDE_QUESTIONS_CAPABILITY, SideQuestionTopic};
pub use jcode_side_panel_types::{
    SidePanelPage, SidePanelPageFormat, SidePanelPageSource, SidePanelSnapshot,
};
pub use jcode_usage_types::{ModelUsage, compare_model_usage};
pub use jcode_usage_types::{
    ModelUsageStats, SessionUsageStats, USAGE_STATS_CAPABILITY, UsageStats, UsageStatsQuery,
    UsageTotals,
};
pub use requests::*;
pub use sockets::{api_socket_path, legacy_socket_path, runtime_dir};
pub use swarm_metadata::{
    enrich_sessions_from_local_swarm_state, enrich_sessions_from_swarm_state,
};
pub use worker_meta::{local_worker_meta, worker_ids, worker_meta, worker_meta_for};
pub use workspace::*;

#[cfg(test)]
#[path = "harness_api_tests/schema_snapshot.rs"]
mod schema_snapshot_tests;

#[cfg(test)]
#[path = "harness_api_tests/history_row_ids.rs"]
mod history_row_ids_tests;

#[cfg(test)]
#[path = "harness_api_tests/history_tool.rs"]
mod history_tool_tests;

#[cfg(test)]
#[path = "harness_api_tests/capability_coverage.rs"]
mod capability_coverage_tests;

#[cfg(test)]
#[path = "harness_api_tests/routing.rs"]
mod routing_tests;

#[cfg(test)]
#[path = "harness_api_tests/close_session.rs"]
mod close_session_tests;

/// Protocol major version. Breaking changes only.
pub const API_VERSION_MAJOR: u32 = 1;
/// Protocol minor version. Additive changes.
pub const API_VERSION_MINOR: u32 = 37;

pub use jcode_background_types::{
    BACKGROUND_TASKS_CAPABILITY, BackgroundTaskOutput, BackgroundTaskStatus, BackgroundTaskSummary,
    BackgroundTasksSnapshot, PERSISTENT_BACKGROUND_TASKS_CAPABILITY, format_progress_summary,
};

/// The daemon names sessions (`set_agent_name`) and sends swarm DMs from them
/// (`send_agent_message`).
pub const AGENT_MESSAGES_CAPABILITY: &str = "agent_messages_v1";
/// Send an exact-session DM in the recipient's live swarm without naming that swarm separately.
pub const AGENT_MESSAGES_RECIPIENT_SWARM_CAPABILITY: &str = "agent_messages_recipient_swarm_v1";
/// An Iroh owner-device peer may send `install_rig_skill` to install one
/// OpenRig skill projection into a root this daemon granted to that peer, seat
/// and generation. Never offered on the local socket.
pub const RIG_SKILL_INSTALL_CAPABILITY: &str = "rig_skill_install_v1";
/// An Iroh owner-device peer may send `merge_rig_agents` for its explicitly
/// granted seat, generation and root. Never offered on the local socket.
pub const RIG_AGENTS_MERGE_CAPABILITY: &str = "rig_agents_merge_v1";

/// An Iroh owner-device peer with a rig-scoped grant can prune stale managed skills.
pub const RIG_SKILLS_PRUNE_CAPABILITY: &str = "rig_skills_prune_v1";

/// Envelope wrapping every client-to-server frame.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ClientFrame {
    /// Protocol major version.
    pub v: u32,
    /// Client-chosen id echoed in acks/replies. Monotonic per connection.
    pub id: u64,
    #[serde(flatten)]
    pub request: ApiRequest,
}

/// Envelope wrapping every server-to-client frame.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerFrame {
    /// Protocol major version.
    pub v: u32,
    /// The request id this frame replies to, if any. Streaming events that
    /// are not direct replies omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<u64>,
    #[serde(flatten)]
    pub event: ApiEvent,
}

impl ClientFrame {
    pub fn new(id: u64, request: ApiRequest) -> Self {
        Self {
            v: API_VERSION_MAJOR,
            id,
            request,
        }
    }
}

impl ServerFrame {
    pub fn event(event: ApiEvent) -> Self {
        Self {
            v: API_VERSION_MAJOR,
            reply_to: None,
            event,
        }
    }

    pub fn reply(reply_to: u64, event: ApiEvent) -> Self {
        Self {
            v: API_VERSION_MAJOR,
            reply_to: Some(reply_to),
            event,
        }
    }
}
pub use jcode_protocol::{AccountUsageSnapshot, AccountUsageWindow, is_waiting_for_egress_phase};
pub use jcode_protocol::{RolloutAdmissionHold, RolloutBlocker, RolloutHoldPhase};
pub use jcode_usage_types::{RemoteProviderUsage, RemoteUsageLimit};
