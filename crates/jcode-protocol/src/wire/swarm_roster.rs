use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterSnapshot {
    pub session_id: String,
    pub rows: Vec<RosterRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterRow {
    pub seat_id: String,
    pub address: String,
    pub host: String,
    pub execution: Option<Execution>,
    pub link: RosterLink,
    pub path: Option<RosterPath>,
    pub last_seen_unix_ms: Option<u64>,
    pub gap: Option<CursorRange>,
    pub history_hole: Option<CursorRange>,
    pub stop: Option<RosterStop>,
    pub hosted_here: bool,
    pub coordinator: Option<String>,
    /// Effective tool set for a federated seat, when known on this daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// This PR reports a remote worker's stop as best effort on every platform.
    #[serde(default)]
    pub best_effort_stop: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorRange {
    pub first: u64,
    pub last: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Execution {
    pub lifecycle: RosterLifecycle,
    pub source_cursor: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RosterLifecycle {
    Idle,
    Running,
    Waiting,
    Blocked,
    Completed,
    Failed,
    Stopped { proof_op: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RosterLink {
    Local,
    Connecting,
    Connected,
    Unreachable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RosterPath {
    Direct,
    Relayed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RosterStop {
    Pending,
    Refused { detail: String },
    Unconfirmed { detail: String },
}
