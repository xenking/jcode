use super::SessionActivitySnapshot;
use serde::{Deserialize, Serialize};

/// Info about an agent
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentInfo {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<jcode_session_types::WorkerIsolation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<jcode_session_types::SwarmUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub friendly_name: Option<String>,
    /// Files this agent has touched
    pub files_touched: Vec<String>,
    /// Current lifecycle status (ready, running, completed, failed, stopped, etc.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Optional status detail (current task, error, etc.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Stable label of the task/role this member was spawned or assigned for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_label: Option<String>,
    /// Role: "agent" or "coordinator"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Whether this member is a headless spawned session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_headless: Option<bool>,
    /// Session that owns report-back/cleanup responsibility for this member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_back_to_session_id: Option<String>,
    /// Latest structured completion report submitted by this member, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_completion_report: Option<String>,
    /// Number of currently attached live client connections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_attachments: Option<usize>,
    /// Seconds since the last status change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_age_secs: Option<u64>,
    /// Seconds since the last observed activity (token usage, turn start,
    /// tool events, or swarm task heartbeats). Unlike `status_age_secs`,
    /// which measures the last lifecycle transition, this reflects whether
    /// the agent is actually doing work right now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_age_secs: Option<u64>,
    /// Set when the stalled-worker watchdog flags this member: seconds it has
    /// been running with no activity and no tool executing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stalled_secs: Option<u64>,
    /// Live activity (whether processing + current tool name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<SessionActivitySnapshot>,
    /// Provider name (e.g. "anthropic").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
    /// Provider model id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_model: Option<String>,
    /// Requested worker route awaiting a safe provider request boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_model: Option<String>,
    /// Reasoning effort the agent's provider is running with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_speed: Option<jcode_message_types::WorkerSpeedStatus>,
    /// Number of turns the agent has run this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_count: Option<u64>,
    /// Tokens churned (total, including cache) within the recent lookback window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_total_tokens: Option<u64>,
    /// Output tokens produced within the recent lookback window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_output_tokens: Option<u64>,
    /// Width of the recent-token lookback window, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_window_secs: Option<u64>,
    /// Cumulative total tokens observed for the session lifetime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cumulative_total_tokens: Option<u64>,
    /// Number of completed todos for this agent's session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todos_completed: Option<usize>,
    /// Total number of todos for this agent's session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todos_total: Option<usize>,
}
