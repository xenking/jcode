use serde::{Deserialize, Serialize};

use crate::{Cursor, OpId, SeatId, SessionKey};

pub const MINOR: u16 = 1;

/// Both ends must match the binding elected locally. The peer's daemon ID
/// comes from the authenticated connection, not this payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatBinding {
    pub seat: SeatId,
    pub coordinator: SessionKey,
    pub executor: SessionKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RosterRequest {
    Subscribe { binding: SeatBinding, after: Cursor },
    Snapshot { binding: SeatBinding },
    Stop(StopSeat),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopSeat {
    pub op: OpId,
    pub binding: SeatBinding,
}

/// A durable confirmation from the executor after its local stop completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopProof {
    pub op: OpId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SeatLifecycle {
    Idle,
    Running,
    Waiting,
    Blocked,
    Completed,
    Failed,
    Stopped { proof: StopProof },
}

/// One full phase at a source cursor. A source with no known phase emits no
/// event rather than substituting a default lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatEvent {
    pub cursor: Cursor,
    pub lifecycle: SeatLifecycle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RosterReply {
    Event(SeatEvent),
    Pulse {
        head: Cursor,
    },
    Snapshot {
        latest: Option<SeatEvent>,
    },
    /// Acceptance is not stop proof. Proof arrives in the source stream.
    StopAccepted,
}
