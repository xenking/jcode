//! Runtime-backed commands, shared by all non-terminal clients.
use serde::{Deserialize, Serialize};

/// Commands executed by the attached runtime, never submitted as an agent prompt.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeCommand {
    BackgroundOutput,
    /// Read one verified UTF-8 result (at most 1 MiB) on the attached owner's
    /// socket. Arguments are the original call ID and its result handle.
    StoredResult,
    Mode,
    Skills,
    Context,
    Info,
    Cache,
    Memory,
    Swarm,
    Agents,
    SubagentModel,
    Autoreview,
    Autojudge,
    Transport,
    Fast,
    Telemetry,
    Subscription,
    Overnight,
    Productivity,
    UsageStats,
    Initiatives,
    Premium,
    ProviderTestCoverage,
    RefreshModelList,
    Continue,
    ResumeAll,
    Remote,
    ServerReload,
    Review,
    Judge,
    Subagent,
    Auth,
    Logout,
    /// Credential-free OAuth account usage for every routed account.
    Usage,
    /// Skill advice: `status`, `dismiss <id> [--mute]`, `mute`, `unmute`.
    /// Runs without the session lock, so it answers during a turn.
    SkillSuggestion,
    /// Read (no args) or replace (one JSON argument) the session's follow-up policy.
    FollowupPolicy,
    /// Read the attached worker's meters, or add positive amounts with
    /// `extend` followed by `tool_calls=N`, `runtime_secs=N` and/or `requests=N`.
    WorkerBudget,
}

/// Structured runtime data plus a human-readable rendering. Data is command
/// specific and additive. Clients must ignore unknown fields.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuntimeCommandOutput {
    pub session_id: String,
    pub command: RuntimeCommand,
    pub data: serde_json::Value,
    pub message: String,
}
