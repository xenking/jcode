//! The `jcode/federation/1` protocol between two Jcode daemons.
//!
//! A daemon dials a peer once and keeps one QUIC connection. Every exchange
//! uses its own bidirectional stream: the dialer writes one [`Request`] frame,
//! and the listener answers with one [`Reply`] frame, or, for
//! [`Request::Subscribe`], with a run of [`Reply::Event`] frames that ends when
//! either side closes the stream. A frame is a 4-byte big-endian length
//! followed by that many bytes of JSON.
//!
//! The authenticated connection, never a field in a frame, says which daemon
//! sent a request.

pub mod approval;
pub mod blob;
pub mod budget;
pub mod governance;
mod ids;
pub mod offers;
mod replay;
pub mod roster;
pub mod spawn;

pub use ids::{DaemonId, Digest, GitOid, InvalidId, MessageId, OpId, SeatId, SessionKey};
pub use replay::EventOrder;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

/// The QUIC ALPN. An incompatible major version gets a new ALPN.
pub const FEDERATION_ALPN: &[u8] = b"jcode/federation/1";
/// The highest minor version this build speaks.
pub const MINOR: u16 = offers::MINOR;
/// The largest frame either side sends or accepts.
pub const MAX_FRAME_BYTES: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Hello(Hello),
    /// Apply a command once. A repeat of the same `op` returns its receipt.
    Command(Command),
    /// Ask for the receipt of an operation whose outcome the sender lost.
    GetReceipt {
        op: OpId,
    },
    /// Stream this sender's events after `after`, then new ones as they occur.
    Subscribe {
        after: Cursor,
    },
    Roster(roster::RosterRequest),
    /// Remote spawn operations: prepare, commit, stop and report.
    Spawn(spawn::SpawnCommand),
    /// A worker's one-shot lease challenge to its coordinator.
    SpawnLease(spawn::LeaseChallenge),
    /// The routes and tools W can run for a federation peer.
    DescribeOffers,
    /// R asks W to confirm a placement resolved from its offer table.
    Resolve(Box<offers::ResolveRequest>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    Hello(Hello),
    Receipt(Receipt),
    BudgetReceipt(budget::BudgetReceipt),
    ApprovalReceipt(approval::ApprovalReceipt),
    /// Nothing was stored. The same command may be sent again later.
    Refused(Refusal),
    /// The storage operation failed without proving that the write did not land.
    OutcomeUnknown {
        op: OpId,
    },
    Event(Event),
    Roster(roster::RosterReply),
    Spawn(spawn::SpawnReply),
    Lease(spawn::LeaseAnswer),
    Offers(Box<offers::OfferTable>),
    Resolve(Box<offers::ResolveReply>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// Inclusive range of minor versions the speaker accepts.
    pub minor: (u16, u16),
    /// Increments each time the speaker's daemon starts.
    pub boot: u64,
    /// Direct addresses the speaker listens on. A peer that restarted binds a
    /// new port, so an observer redials these instead of its cached path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addrs: Vec<SocketAddr>,
}

impl Hello {
    pub fn new(boot: u64) -> Self {
        Self {
            minor: (0, MINOR),
            boot,
            addrs: Vec::new(),
        }
    }

    pub fn with_addrs(mut self, addrs: impl IntoIterator<Item = SocketAddr>) -> Self {
        self.addrs = addrs.into_iter().collect();
        self
    }

    /// The highest minor version both sides speak.
    pub fn common_minor(&self, other: &Self) -> Option<u16> {
        let low = self.minor.0.max(other.minor.0);
        let high = self.minor.1.min(other.minor.1);
        (low <= high).then_some(high)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    pub op: OpId,
    pub body: Operation,
    /// Time left on this attempt, after allowing time for its reply.
    /// Receipts bind only `body`, so a retry may have a smaller budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_timeout_ms: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Operation {
    DirectMessage(DirectMessage),
    /// A separate operation so an F2 receiver cannot ignore required bytes
    /// and accept only the text as a complete direct message.
    AttachedDirectMessage(AttachedDirectMessage),
    Budget(budget::BudgetOperation),
    Approval(approval::ApprovalOperation),
}

impl Operation {
    /// The digest a receipt binds to its operation ID. Field order is fixed by
    /// the types, so both daemons compute the same bytes.
    pub fn digest(&self) -> Result<Digest, FrameError> {
        serde_json::to_vec(self)
            .map(|bytes| Digest::of(&bytes))
            .map_err(FrameError::Json)
    }
}

/// A message from one session to one session on the receiving daemon. Both
/// IDs are the owning daemon's own session IDs. Friendly addresses such as
/// `fox@ai-core` never cross the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectMessage {
    pub from: SessionKey,
    pub to: SessionKey,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tldr: Option<String>,
    /// The spawn attempt this message is fenced to, when the recipient is a
    /// spawned remote seat. Absent for ordinary DMs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<spawn::AttemptId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachedDirectMessage {
    pub message: DirectMessage,
    pub attachments: Vec<AttachmentOffer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentOffer {
    pub name: String,
    pub permit: blob::PermitId,
    pub manifest: blob::Manifest,
}

/// Proof the receiver durably accepted an operation. Acceptance is not
/// completion: delivery is reported later as an [`Event`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub op: OpId,
    pub payload: Digest,
    pub message: MessageId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub kind: RefusalKind,
    pub detail: String,
}

impl Refusal {
    pub fn new(kind: RefusalKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalKind {
    /// No configured link lets this sender reach that session.
    NotVisible,
    /// The operation ID was used before with a different payload.
    OpConflict,
    /// `GetReceipt` for an operation the receiver never accepted.
    UnknownOp,
    /// The request is well formed but not one this receiver serves.
    Unsupported,
    /// The receiver could not store the operation. Retry later.
    Unavailable,
    /// The receiver has no room to register all attachments in this command.
    AttachmentQuotaExceeded,
    /// The declared attachment set cannot fit on the selected relay path.
    AttachmentRelayLimit,
    /// Preparing required attachments did not finish before the commit deadline.
    AttachmentDeadlineExceeded,
    /// A peer may not author an owner decision for any approval class.
    ApprovalForbidden,
    /// The decision names a different seat, attempt or card digest.
    ApprovalMismatch,
    /// The single-use decision was already redeemed.
    ApprovalAlreadyRedeemed,
    /// No parked approval with that ID.
    ApprovalNotPending,
}

/// A position in the event stream one receiver keeps for one sender.
/// `Cursor(0)` is before the first event. Positions continue across restarts.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Cursor(pub u64);

impl Cursor {
    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub cursor: Cursor,
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventKind {
    MessageAccepted {
        op: OpId,
        message: MessageId,
    },
    /// The recipient's transcript holds the message as turn input.
    MessageDelivered {
        message: MessageId,
    },
    /// The recipient session stopped or was deleted before the message
    /// reached it.
    MessageDropped {
        message: MessageId,
    },
}

#[derive(Debug)]
pub enum FrameError {
    TooLarge(usize),
    Json(serde_json::Error),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge(len) => write!(f, "frame of {len} bytes exceeds {MAX_FRAME_BYTES}"),
            Self::Json(error) => write!(f, "malformed frame: {error}"),
        }
    }
}

impl std::error::Error for FrameError {}

/// Length prefix and JSON body of one frame.
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, FrameError> {
    let body = serde_json::to_vec(value).map_err(FrameError::Json)?;
    if body.len() > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge(body.len()));
    }
    let len = u32::try_from(body.len()).map_err(|_| FrameError::TooLarge(body.len()))?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// The body length a frame header announces, refused before any body is read
/// if it is too large.
pub fn frame_len(header: [u8; 4]) -> Result<usize, FrameError> {
    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge(len));
    }
    Ok(len)
}

pub fn decode_frame<'a, T: Deserialize<'a>>(body: &'a [u8]) -> Result<T, FrameError> {
    serde_json::from_slice(body).map_err(FrameError::Json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dm(text: &str) -> Operation {
        Operation::DirectMessage(DirectMessage {
            from: "session_owl".parse().unwrap(),
            to: "session_fox".parse().unwrap(),
            text: text.into(),
            tldr: None,
            attempt: None,
        })
    }

    #[test]
    fn frames_round_trip_and_oversized_headers_are_refused() {
        let request = Request::Command(Command {
            op: OpId::from_bytes([1; 16]),
            body: dm("hello"),
            pull_timeout_ms: None,
        });
        let frame = encode_frame(&request).unwrap();
        let len = frame_len(frame[..4].try_into().unwrap()).unwrap();
        assert_eq!(len, frame.len() - 4);
        assert_eq!(decode_frame::<Request>(&frame[4..]).unwrap(), request);
        let huge = u32::try_from(MAX_FRAME_BYTES + 1).unwrap().to_be_bytes();
        assert!(matches!(frame_len(huge), Err(FrameError::TooLarge(_))));
        assert!(matches!(
            encode_frame(&"x".repeat(MAX_FRAME_BYTES)),
            Err(FrameError::TooLarge(_))
        ));
    }

    #[test]
    fn digest_binds_the_payload() {
        assert_eq!(dm("a").digest().unwrap(), dm("a").digest().unwrap());
        assert_ne!(dm("a").digest().unwrap(), dm("b").digest().unwrap());
    }

    #[test]
    fn unknown_request_types_are_errors_not_looser_requests() {
        assert!(decode_frame::<Request>(br#"{"type":"attach_session","id":1}"#).is_err());
        assert!(
            decode_frame::<Request>(
                br#"{"type":"command","op":"01010101010101010101010101010101","body":{"kind":"spawn"}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn hello_picks_the_highest_common_minor() {
        let ours = Hello::new(1);
        let newer = Hello {
            minor: (0, 3),
            boot: 9,
            addrs: Vec::new(),
        };
        assert_eq!(ours.common_minor(&newer), Some(MINOR));
        let disjoint = Hello {
            minor: (MINOR + 1, MINOR + 2),
            boot: 9,
            addrs: Vec::new(),
        };
        assert_eq!(ours.common_minor(&disjoint), None);
    }
}
