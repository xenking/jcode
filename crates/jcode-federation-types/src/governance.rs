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

/// A per-seat position in the durable transcript journal. Zero is before the
/// first retained item. Positions survive a daemon restart.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Position(pub u64);

impl Position {
    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

/// A client's last consumed transcript position for one seat on `subscribe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptResume {
    pub seat: SeatId,
    pub after: Position,
}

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
        /// Per-seat transcript resume points. Empty replays every retained
        /// transcript item of every in-scope seat.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        transcript: Vec<TranscriptResume>,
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
    StopAccepted {
        /// Present on a federated stop: whether the host proved its local
        /// stop completed now. Absent means only that the stop was accepted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stopped: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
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
    /// Present only for a seat hosted on another daemon. A client built for
    /// the local shape ignores this field and still sees a known status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteSeat>,
}

/// Federation facts about a seat hosted on another daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSeat {
    /// `name@machine`, the address the coordinator uses.
    pub address: String,
    /// The host daemon's label.
    pub host: String,
    pub link: RemoteLink,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_unix_ms: Option<u64>,
    /// Present while the coordinator has queued a stop that the executor has
    /// not proven complete, or when the host refused or did not confirm it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<RemoteStop>,
}

/// A coordinator's stop state for a federated seat. A pending stop is not
/// proof that the host's turn has ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RemoteStop {
    Pending,
    Refused { detail: String },
    Unconfirmed { detail: String },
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

open_string_enum! { TurnStop {
    Completed = "completed", Failed = "failed", Interrupted = "interrupted",
    Crashed = "crashed", LimitReached = "limit_reached", ProviderGuardrail = "provider_guardrail",
} }

open_string_enum! { SeatStatus {
    Spawned = "spawned", Ready = "ready", Running = "running", RunningStale = "running_stale",
    Completed = "completed", Done = "done", Failed = "failed", Stopped = "stopped",
    Crashed = "crashed", Queued = "queued", Blocked = "blocked", Pending = "pending",
    Todo = "todo", Cancelled = "cancelled", Idle = "idle", InProgress = "in_progress",
    Streaming = "streaming", Thinking = "thinking", Waiting = "waiting", Disconnected = "disconnected",
    Closed = "closed",
} }

// Liveness of the coordinator's federation link to a remote seat. Open so
// an older client preserves a future value instead of failing to parse.
open_string_enum! { RemoteLink {
    Connected = "connected", Connecting = "connecting", Unreachable = "unreachable",
} }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReplayItem {
    SeatStatus {
        cursor: Cursor,
        seat: SeatId,
        status: SeatStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote: Option<RemoteSeat>,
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
    /// A prompt stored for a seat. Transcript items carry `seat` and a durable
    /// per-seat `position`; they never carry a status `cursor`.
    TranscriptPrompt {
        seat: SeatId,
        position: Position,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_role: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
    },
    /// A completed assistant message.
    TranscriptMessage {
        seat: SeatId,
        position: Position,
        text: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
    },
    /// A tool call with its name and result.
    TranscriptToolCall {
        seat: SeatId,
        position: Position,
        call_id: String,
        name: String,
        output: String,
        is_error: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
    },
    /// A turn ended. The stop reason is reported by the turn exit.
    TranscriptTurnEnd {
        seat: SeatId,
        position: Position,
        stop_reason: TurnStop,
    },
    /// A failed turn with its error text.
    TranscriptTurnError {
        seat: SeatId,
        position: Position,
        message: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
    },
    /// The usage and model of a turn that opened while the seat was observed.
    TranscriptUsage {
        seat: SeatId,
        position: Position,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        input_tokens: u64,
        output_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_read_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_creation_tokens: Option<u64>,
    },
    /// The daemon cannot serve the requested transcript position. The range
    /// is readable again from `resume_after` (zero is the first retained
    /// item).
    TranscriptGap {
        seat: SeatId,
        resume_after: Position,
    },
    /// This seat runs on another daemon, whose transcript is not part of this
    /// daemon's journal. It is a typed notice, not silence.
    TranscriptUnavailable {
        seat: SeatId,
    },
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
    let mut id = [0u8; 16];
    if let Some(head) = digest.as_bytes().get(..16) {
        id.copy_from_slice(head);
    }
    OpId::from_bytes(id)
}

pub fn payload_digest(value: &impl Serialize) -> Result<Digest, serde_json::Error> {
    serde_json::to_vec(value).map(|bytes| Digest::of(&bytes))
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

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
    fn governance_transcript_items_decode_as_future_kinds_for_a_84_clients() {
        #[derive(Debug, Deserialize, PartialEq)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum LegacyReply {
            Replay { item: LegacyItem },
            Refused { reason: String },
        }

        #[derive(Debug, Deserialize, PartialEq)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum LegacyItem {
            SeatStatus {
                cursor: Cursor,
                seat: SeatId,
                status: String,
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
            Gap {
                resume_after: Cursor,
            },
            Heartbeat,
            #[serde(untagged)]
            Unrecognized(LegacyFuture),
        }

        #[derive(Debug, Deserialize, PartialEq)]
        struct LegacyFuture {
            kind: String,
            #[serde(default)]
            cursor: Option<Cursor>,
        }

        let seat = SeatId(OpId::from_bytes([3; 16]));
        let position = Position(4);
        let items = vec![
            ReplayItem::TranscriptPrompt {
                seat,
                position,
                text: "hello".into(),
                display_role: None,
                truncated: false,
            },
            ReplayItem::TranscriptMessage {
                seat,
                position,
                text: "answer".into(),
                truncated: false,
            },
            ReplayItem::TranscriptToolCall {
                seat,
                position,
                call_id: "call-1".into(),
                name: "probe".into(),
                output: "done".into(),
                is_error: false,
                truncated: false,
            },
            ReplayItem::TranscriptTurnEnd {
                seat,
                position,
                stop_reason: TurnStop::Completed,
            },
            ReplayItem::TranscriptTurnError {
                seat,
                position,
                message: "failed".into(),
                truncated: false,
            },
            ReplayItem::TranscriptUsage {
                seat,
                position,
                model: Some("fake".into()),
                input_tokens: 1,
                output_tokens: 2,
                cache_read_tokens: None,
                cache_creation_tokens: None,
            },
            ReplayItem::TranscriptGap {
                seat,
                resume_after: Position(0),
            },
        ];
        for item in items {
            let expected = match &item {
                ReplayItem::TranscriptPrompt { .. } => "transcript_prompt",
                ReplayItem::TranscriptMessage { .. } => "transcript_message",
                ReplayItem::TranscriptToolCall { .. } => "transcript_tool_call",
                ReplayItem::TranscriptTurnEnd { .. } => "transcript_turn_end",
                ReplayItem::TranscriptTurnError { .. } => "transcript_turn_error",
                ReplayItem::TranscriptUsage { .. } => "transcript_usage",
                ReplayItem::TranscriptGap { .. } => "transcript_gap",
                other => panic!("not a transcript item: {other:?}"),
            };
            let encoded = serde_json::to_string(&Reply::Replay { item }).unwrap();
            let decoded: LegacyReply = serde_json::from_str(&encoded).unwrap();
            assert_eq!(
                decoded,
                LegacyReply::Replay {
                    item: LegacyItem::Unrecognized(LegacyFuture {
                        kind: expected.into(),
                        cursor: None,
                    })
                }
            );
        }
        let legacy_status: LegacyReply = serde_json::from_str(
            r#"{"type":"replay","item":{"kind":"seat_status","cursor":4294967296,"seat":"03030303030303030303030303030303","status":"ready"}}"#,
        )
        .unwrap();
        assert!(matches!(
            legacy_status,
            LegacyReply::Replay { item: LegacyItem::SeatStatus { status, .. } } if status == "ready"
        ));
    }

    #[test]
    fn governance_subscribe_transcript_resume_is_optional() {
        let legacy: Request = serde_json::from_str(
            r#"{"type":"subscribe","swarm":"01010101010101010101010101010101","after":7}"#,
        )
        .unwrap();
        assert!(matches!(
            legacy,
            Request::Subscribe {
                after: Cursor(7),
                ref transcript,
                ..
            } if transcript.is_empty()
        ));
        let encoded = serde_json::to_string(&legacy).unwrap();
        assert!(!encoded.contains("transcript"), "{encoded}");
        let seat = SeatId(OpId::from_bytes([3; 16]));
        let request = Request::Subscribe {
            swarm: SwarmId(OpId::from_bytes([1; 16])),
            after: Cursor(7),
            transcript: vec![TranscriptResume {
                seat,
                after: Position(4),
            }],
        };
        let decoded: Request =
            serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
        assert_eq!(decoded, request);
        let future: TurnStop = serde_json::from_str(r#""quiescing""#).unwrap();
        assert_eq!(future, TurnStop::Unknown("quiescing".into()));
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

    #[test]
    fn governance_remote_seat_fields_are_additive_and_old_shapes_still_parse() {
        let seat = Seat {
            id: SeatId(OpId::from_bytes([3; 16])),
            label: Some("fox".into()),
            status: SeatStatus::Running,
            remote: Some(RemoteSeat {
                address: "fox@ai-core".into(),
                host: "ai-core".into(),
                link: RemoteLink::Connected,
                last_seen_unix_ms: Some(5),
                stop: Some(RemoteStop::Pending),
            }),
        };
        let snapshot = Snapshot {
            swarm: SwarmId(OpId::from_bytes([1; 16])),
            seats: vec![seat.clone()],
            cursor: Cursor(9),
        };
        #[allow(dead_code)]
        #[derive(Deserialize)]
        struct LegacySnapshot {
            seats: Vec<LegacySeat>,
            cursor: Cursor,
        }
        #[allow(dead_code)]
        #[derive(Deserialize)]
        struct LegacySeat {
            id: SeatId,
            status: String,
        }
        let encoded = serde_json::to_value(Reply::Snapshot(snapshot)).unwrap();
        let legacy: LegacySnapshot = serde_json::from_value(encoded).unwrap();
        assert_eq!(legacy.cursor, Cursor(9));
        assert_eq!(legacy.seats[0].status, "running");
        assert_eq!(legacy.seats[0].id, seat.id);

        let item = ReplayItem::SeatStatus {
            cursor: Cursor(10),
            seat: seat.id,
            status: SeatStatus::Running,
            remote: seat.remote.clone(),
        };
        let encoded = serde_json::to_string(&Reply::Replay { item }).unwrap();
        #[allow(dead_code)]
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum LegacyReply {
            Replay { item: LegacyItem },
        }
        #[allow(dead_code)]
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum LegacyItem {
            SeatStatus {
                cursor: Cursor,
                seat: SeatId,
                status: String,
            },
        }
        let legacy: LegacyReply = serde_json::from_str(&encoded).unwrap();
        match legacy {
            LegacyReply::Replay {
                item: LegacyItem::SeatStatus { status, .. },
            } => assert_eq!(status, "running"),
        }

        let receipt = Receipt {
            op: OpId::from_bytes([7; 16]),
            seat: SeatSelector {
                swarm: SwarmId(OpId::from_bytes([1; 16])),
                seat: seat.id,
            },
            effect: Effect::StopAccepted {
                stopped: Some(false),
                detail: Some("Stop pending".into()),
            },
        };
        let encoded = serde_json::to_string(&Reply::Submitted {
            outcome: SubmitOutcome::Receipt(receipt),
        })
        .unwrap();
        #[allow(dead_code)]
        #[derive(Debug, Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum LegacyEffect {
            MessageAccepted {
                message: MessageId,
            },
            StopAccepted,
            #[serde(untagged)]
            Unrecognized(FutureKind),
        }
        #[allow(dead_code)]
        #[derive(Debug, Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum LegacyOutcome {
            Receipt {
                op: OpId,
                seat: SeatSelector,
                effect: LegacyEffect,
            },
        }
        #[allow(dead_code)]
        #[derive(Debug, Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum LegacySubmitted {
            Submitted { outcome: LegacyOutcome },
        }
        let legacy: LegacySubmitted = serde_json::from_str(&encoded).unwrap();
        match legacy {
            LegacySubmitted::Submitted {
                outcome:
                    LegacyOutcome::Receipt {
                        effect: LegacyEffect::StopAccepted,
                        ..
                    },
            } => {}
            other => panic!("old client did not see stop_accepted: {other:?}"),
        }

        let old = r#"{"type":"snapshot","swarm":"01010101010101010101010101010101","seats":[{"id":"03030303030303030303030303030303","label":"fox","status":"running"}],"cursor":9}"#;
        match serde_json::from_str::<Reply>(old).unwrap() {
            Reply::Snapshot(snapshot) => {
                assert_eq!(snapshot.seats[0].remote, None);
                assert_eq!(snapshot.seats[0].status, SeatStatus::Running);
            }
            other => panic!("expected snapshot: {other:?}"),
        }
        let link: RemoteLink = serde_json::from_str(r#""degraded""#).unwrap();
        assert_eq!(link, RemoteLink::Unknown("degraded".into()));
    }
}
