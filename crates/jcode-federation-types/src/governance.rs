//! Governance requests use the federation length-prefixed framing on a
//! separate listener. A frame never carries its authority or a session ID.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

pub use crate::SeatId;
use crate::{Cursor, Digest, MessageId, OpId};

pub const ALPN: &[u8] = b"jcode/governance/1";
/// While the stream is healthy even an idle swarm sends heartbeats. Apply a
/// client-side read deadline greater than this interval and resume on expiry.
pub const HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct MissionKey(String);

impl FromStr for MissionKey {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.is_empty()
            || value.len() > 96
            || !value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        {
            return Err("mission key must be 1 to 96 ASCII letters, digits, '-', '_' or '.'");
        }
        Ok(Self(value.to_owned()))
    }
}

impl TryFrom<String> for MissionKey {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<MissionKey> for String {
    fn from(key: MissionKey) -> Self {
        key.0
    }
}

impl fmt::Display for MissionKey {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(out)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SwarmId(pub OpId);

/// The manifest digest, identical to the object name in `jcode/blobs/1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ObjectRef(pub Digest);

/// G1 cannot provision a seat. The host binds an existing runtime swarm or
/// leaves this mission's swarm empty until seat provisioning is available.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmSpec {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeatSelector {
    pub swarm: SwarmId,
    pub seat: SeatId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Start {},
    Restore {},
    Send { text: String },
    Stop {},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    EnsureSwarm {
        op: OpId,
        mission: MissionKey,
        spec: SwarmSpec,
    },
    Submit {
        op: OpId,
        seat: SeatSelector,
        command: Command,
    },
    Inspect {
        swarm: SwarmId,
    },
    Subscribe {
        swarm: SwarmId,
        after: Cursor,
    },
    GetObject {
        swarm: SwarmId,
        object: ObjectRef,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    Ensured { swarm: SwarmId },
    Submitted { outcome: SubmitOutcome },
    Snapshot(Snapshot),
    Replay { item: ReplayItem },
    Refused { reason: Refusal },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubmitOutcome {
    Receipt(Receipt),
    /// No effect was committed for this request.
    Refused {
        reason: Refusal,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        op: Option<OpId>,
    },
    /// An effect may have committed. Retry with this operation ID and payload.
    Unknown {
        op: OpId,
    },
    #[serde(untagged)]
    Unrecognized(FutureKind),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub op: OpId,
    pub seat: SeatSelector,
    pub effect: Effect,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Effect {
    MessageAccepted {
        message: MessageId,
    },
    /// Stop intent is durable and the runtime was asked to cancel. Not proof
    /// of process exit or of a tool's external effects ending.
    StopAccepted,
    #[serde(untagged)]
    Unrecognized(FutureKind),
}

/// Common metadata retained when the receiver does not know a reply kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FutureKind {
    pub kind: String,
    #[serde(
        default,
        deserialize_with = "read_known_metadata",
        skip_serializing_if = "Option::is_none"
    )]
    pub cursor: Option<Cursor>,
    #[serde(
        default,
        deserialize_with = "read_known_metadata",
        skip_serializing_if = "Option::is_none"
    )]
    pub op: Option<OpId>,
}

fn read_known_metadata<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    match serde_json::from_value(value) {
        Ok(value) => Ok(Some(value)),
        Err(_) => Ok(None),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub swarm: SwarmId,
    pub seats: Vec<Seat>,
    pub cursor: Cursor,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seat {
    pub id: SeatId,
    pub label: Option<String>,
    pub status: SeatStatus,
}

macro_rules! open_string_enum {
    ($name:ident { $($variant:ident = $text:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
        #[serde(from = "String", into = "String")]
        pub enum $name {
            $($variant,)+
            Unknown(String),
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                match value.as_str() {
                    $($text => Self::$variant,)+
                    _ => Self::Unknown(value),
                }
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                match value {
                    $($name::$variant => $text.to_owned(),)+
                    $name::Unknown(value) => value,
                }
            }
        }
    };
}

open_string_enum! { Refusal {
    NotVisible = "not_visible", SeatStopped = "seat_stopped", OpConflict = "op_conflict",
    InvalidCommand = "invalid_command", InvalidRequest = "invalid_request",
    Unsupported = "unsupported", Unavailable = "unavailable", StartUnavailable = "start_unavailable",
    RestoreUnavailable = "restore_unavailable", ObjectTransferUnavailable = "object_transfer_unavailable",
} }

open_string_enum! { SeatStatus {
    Spawned = "spawned", Ready = "ready", Running = "running", RunningStale = "running_stale",
    Completed = "completed", Done = "done", Failed = "failed", Stopped = "stopped",
    Crashed = "crashed", Queued = "queued", Blocked = "blocked", Pending = "pending",
    Todo = "todo", Cancelled = "cancelled", Idle = "idle", InProgress = "in_progress",
    Streaming = "streaming", Thinking = "thinking", Waiting = "waiting", Disconnected = "disconnected",
    Closed = "closed",
} }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReplayItem {
    SeatStatus {
        cursor: Cursor,
        seat: SeatId,
        status: SeatStatus,
    },
    SeatJoined {
        cursor: Cursor,
        seat: SeatId,
        label: Option<String>,
    },
    SeatLeft {
        cursor: Cursor,
        seat: SeatId,
    },
    /// The cursor was evicted or the daemon restarted. Re-inspect before
    /// applying the retained events that follow this marker.
    Gap {
        resume_after: Cursor,
    },
    /// Liveness only. Does not advance the client's applied cursor.
    Heartbeat,
    #[serde(untagged)]
    Unrecognized(FutureKind),
}

/// Names a derived runtime key in a caller-chosen domain. Length-prefix each
/// component so that two different tuples cannot hash the same input bytes.
pub fn derived_id(domain: &str, parts: &[&str]) -> OpId {
    let mut bytes = domain.as_bytes().to_vec();
    bytes.push(0);
    for part in parts {
        bytes.extend_from_slice(&(part.len() as u64).to_be_bytes());
        bytes.extend_from_slice(part.as_bytes());
    }
    let digest = Digest::of(&bytes);
    let id: [u8; 16] = digest.as_bytes()[..16].try_into().unwrap_or_default();
    OpId::from_bytes(id)
}

pub fn payload_digest(value: &impl Serialize) -> Result<Digest, serde_json::Error> {
    serde_json::to_vec(value).map(|bytes| Digest::of(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn governance_replies_decode_future_kinds_and_refusals() {
        let refusal: Reply =
            serde_json::from_str(r#"{"type":"refused","reason":"temporarily_suspended"}"#).unwrap();
        assert_eq!(
            refusal,
            Reply::Refused {
                reason: Refusal::Unknown("temporarily_suspended".into())
            }
        );
        let replay: Reply = serde_json::from_str(
            r#"{"type":"replay","item":{"kind":"seat_moved","cursor":42,"where":"elsewhere"}}"#,
        )
        .unwrap();
        assert!(
            matches!(replay, Reply::Replay { item: ReplayItem::Unrecognized(FutureKind { kind, cursor: Some(Cursor(42)), .. }) } if kind == "seat_moved")
        );
        let outcome: Reply = serde_json::from_str(r#"{"type":"submitted","outcome":{"kind":"enqueued","op":"07070707070707070707070707070707"}}"#).unwrap();
        assert!(
            matches!(outcome, Reply::Submitted { outcome: SubmitOutcome::Unrecognized(FutureKind { kind, op: Some(op), .. }) } if kind == "enqueued" && op == OpId::from_bytes([7; 16]))
        );
        let receipt: Reply = serde_json::from_str(r#"{"type":"submitted","outcome":{"kind":"receipt","op":"07070707070707070707070707070707","seat":{"swarm":"07070707070707070707070707070707","seat":"07070707070707070707070707070707"},"effect":{"kind":"parked"}}}"#).unwrap();
        assert!(
            matches!(receipt, Reply::Submitted { outcome: SubmitOutcome::Receipt(Receipt { effect: Effect::Unrecognized(FutureKind { kind, .. }), .. }) } if kind == "parked")
        );
    }

    #[test]
    fn governance_seat_status_round_trips_future_values() {
        let encoded = r#"{"kind":"seat_status","cursor":42,"seat":"00000000000000000000000000000000","status":"quiescing_for_migration"}"#;
        let event: ReplayItem = serde_json::from_str(encoded).unwrap();
        assert!(matches!(
            &event,
            ReplayItem::SeatStatus { status: SeatStatus::Unknown(status), .. }
                if status == "quiescing_for_migration"
        ));
        assert_eq!(serde_json::to_string(&event).unwrap(), encoded);
        assert_eq!(
            serde_json::from_str::<SeatStatus>(r#""running""#).unwrap(),
            SeatStatus::Running
        );
    }
}
