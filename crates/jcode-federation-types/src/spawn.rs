//! Remote spawn wire types: placement, the two-phase start, the lease and
//! the stop proof.
//!
//! R (the coordinator's daemon) mints the [`SeatId`] and [`AttemptId`] and
//! owns the budget allocation. W (the worker's daemon) owns the staged and
//! committed attempt, the session and its stop proof. Every state change on W
//! is a [`SpawnCommand`]: the receiver stores the reply with the state in one
//! transaction and returns it again for a repeated operation ID.

use serde::{Deserialize, Serialize};

use crate::budget::Envelope;
use crate::{DaemonId, Digest, OpId, SeatId, SessionKey};

/// Highest minor version this build speaks for spawn operations.
pub const MINOR: u16 = 2;
/// How long one lease answer is valid, measured from the challenge start.
pub const LEASE_LENGTH_MS: u64 = 10_000;

/// One execution attempt of one seat. R never reuses a generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AttemptId {
    pub seat: SeatId,
    pub generation: u64,
}

impl AttemptId {
    pub const fn new(seat: SeatId, generation: u64) -> Self {
        Self { seat, generation }
    }
}

/// Where a seat runs. `workspace` is a path on W; absent means W creates a
/// fresh empty directory under its own Jcode home.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    pub peer: DaemonId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

impl SpawnCommand {
    /// The digest a receipt binds to its operation ID.
    pub fn digest(&self) -> Result<Digest, crate::FrameError> {
        serde_json::to_vec(&self.body)
            .map(|bytes| Digest::of(&bytes))
            .map_err(crate::FrameError::Json)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnCommand {
    pub op: OpId,
    pub body: SpawnOperation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpawnOperation {
    Prepare(PrepareRequest),
    Commit(CommitRequest),
    Stop(StopRequest),
    Report(WorkerReport),
    Child(ChildSpawn),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareRequest {
    pub attempt: AttemptId,
    pub coordinator: SessionKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub budget: Envelope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prepared {
    pub attempt: AttemptId,
    pub workspace: String,
    pub model: String,
    pub offered_models: Vec<String>,
    pub lease_length_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitRequest {
    pub attempt: AttemptId,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// How R names the worker, for example `fox@ai-core`.
    pub address: String,
    /// How W names the coordinator, for example `coordinator@1a2b3c4d`.
    pub coordinator_address: String,
    /// Where the worker sends direct messages when that is not the control
    /// coordinator (a nested child's parent worker on another daemon).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_daemon: Option<crate::DaemonId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_address: Option<String>,
    /// Nested spawn depth this worker may delegate (0 disables spawning).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_depth: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Committed {
    pub attempt: AttemptId,
    pub session: SessionKey,
    pub workspace: String,
    pub model: String,
    pub lease_length_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopRequest {
    pub attempt: AttemptId,
    /// Stop every local descendant the executor started as well.
    #[serde(default = "default_true")]
    pub subtree: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopReport {
    pub attempt: AttemptId,
    pub seat: SeatId,
    /// Every session the executor stopped, the seat's session first.
    pub sessions: Vec<SessionKey>,
    pub best_effort: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseChallenge {
    pub attempt: AttemptId,
    pub nonce: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseAnswer {
    pub attempt: AttemptId,
    pub nonce: u64,
    pub length_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerReport {
    pub attempt: AttemptId,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
}

/// A remote seat asking its coordinator to start a child seat on a third
/// daemon. The coordinator owns the child seat and the stop subtree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildSpawn {
    pub parent: AttemptId,
    pub parent_session: SessionKey,
    pub placement: Placement,
    pub label: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub budget: Envelope,
    /// Remaining child allowance the parent's grant permits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_children: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildSpawned {
    pub seat: SeatId,
    pub attempt: AttemptId,
    pub address: String,
    pub session: SessionKey,
    pub workspace: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpawnReply {
    Receipt(SpawnReceipt),
    Refused(SpawnRefusal),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnReceipt {
    pub op: OpId,
    pub payload: Digest,
    pub outcome: SpawnOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpawnOutcome {
    Prepared(Prepared),
    Committed(Committed),
    Stopped(StopReport),
    Reported,
    Child(ChildSpawned),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnRefusal {
    pub kind: SpawnRefusalKind,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
}

impl SpawnRefusal {
    pub fn new(kind: SpawnRefusalKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
            choices: Vec::new(),
        }
    }

    pub fn with_choices(mut self, choices: Vec<String>) -> Self {
        self.choices = choices;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnRefusalKind {
    OpConflict,
    StaleAttempt,
    Stopped,
    WorkspaceUnavailable,
    ModelUnavailable,
    BudgetRequired,
    Unsupported,
    Unavailable,
    NotVisible,
}

impl SpawnRefusalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpConflict => "op_conflict",
            Self::StaleAttempt => "stale_attempt",
            Self::Stopped => "stopped",
            Self::WorkspaceUnavailable => "workspace_unavailable",
            Self::ModelUnavailable => "model_unavailable",
            Self::BudgetRequired => "budget_required",
            Self::Unsupported => "unsupported",
            Self::Unavailable => "unavailable",
            Self::NotVisible => "not_visible",
        }
    }
}
