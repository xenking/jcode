//! A remote seat's approval card and the owner's decision about it.
//!
//! W journals the card and sends `RequestApproval`. R stores it, shows it only
//! on its local owner UI, and sends `ApplyDecision` back to W. The digest binds
//! the seat, attempt, class and the canonical payload the owner saw, so a
//! decision for different arguments, another seat or another attempt does not
//! match W's journal.

use serde::{Deserialize, Serialize};

use crate::{Digest, FrameError, OpId, Receipt, SeatId};

/// The receiver's name for one approval card. Fresh for each card: changed
/// arguments are a new card with a new ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ApprovalId(pub OpId);

impl std::fmt::Display for ApprovalId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// The approval classes a remote seat may route to the owner. Premium spawn
/// and depth approval belong to remote spawn and stay local.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalClass {
    Question,
    McpApproval,
    WorkerMcpApproval,
    HookApproval,
    ComputerUse,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalTool {
    pub server: String,
    pub tool: String,
    pub arguments: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    /// Option labels in the order the card offers them.
    pub choices: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalQuestion {
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub options: Vec<ApprovalOption>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default)]
    pub allow_other: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ApprovalTool>,
}

/// The card an owner sees, minus the origin label R adds around it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalPayload {
    pub questions: Vec<ApprovalQuestion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<serde_json::Value>,
    /// The structured arguments the card renders. Never trusted as identity;
    /// the digest covers the whole payload.
    #[serde(default)]
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestApproval {
    pub approval: ApprovalId,
    pub seat: SeatId,
    pub attempt: u64,
    pub class: ApprovalClass,
    /// Display name of the asking host. The authenticated peer names identity.
    pub origin_host: String,
    pub payload: ApprovalPayload,
    pub args_digest: Digest,
    /// R alone counts this timeout on its own clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl RequestApproval {
    /// Fill `args_digest` from the card this request carries and return it.
    pub fn seal(mut self) -> Result<(Self, Digest), FrameError> {
        let digest = self.canonical_digest()?;
        self.args_digest = digest;
        Ok((self, digest))
    }

    /// The digest the decision binds: seat, attempt, class and the whole card.
    pub fn canonical_digest(&self) -> Result<Digest, FrameError> {
        #[derive(Serialize)]
        struct Canonical<'a> {
            seat: SeatId,
            attempt: u64,
            class: ApprovalClass,
            payload: &'a ApprovalPayload,
        }
        let bytes = serde_json::to_vec(&Canonical {
            seat: self.seat,
            attempt: self.attempt,
            class: self.class,
            payload: &self.payload,
        })
        .map_err(FrameError::Json)?;
        Ok(Digest::of(&bytes))
    }
}

/// What the owner did on R. W learns the outcome only from this decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ApprovalDecision {
    /// The owner's card reply, serialized as the client's ask response.
    Answered { response: serde_json::Value },
    /// R withdrew the card without an owner answer.
    Withdrawn { reason: String },
    /// R's own timer expired before an answer.
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerDecision {
    pub approval: ApprovalId,
    pub seat: SeatId,
    pub attempt: u64,
    pub args_digest: Digest,
    pub decision: ApprovalDecision,
}

/// W reports what its own host policy did after an owner approval, so a veto
/// is readable on R.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ReportedOutcome {
    Applied,
    Refused { detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalReport {
    pub approval: ApprovalId,
    pub seat: SeatId,
    pub attempt: u64,
    pub args_digest: Digest,
    pub outcome: ReportedOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ApprovalOperation {
    /// W asks R to show a card for one remote seat.
    RequestApproval(Box<RequestApproval>),
    /// R hands the owner's decision to W. Only R may send this; R refuses it
    /// from every peer.
    ApplyDecision { decision: OwnerDecision },
    /// W reports its local policy result after applying a decision.
    ReportOutcome { report: ApprovalReport },
    /// W withdraws its own parked card on R (for example an open ask that was
    /// withdrawn before anyone answered).
    WithdrawApproval {
        approval: ApprovalId,
        seat: SeatId,
        attempt: u64,
        args_digest: Digest,
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalResult {
    Pending,
    Applied,
    OutcomeRecorded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalReceipt {
    pub receipt: Receipt,
    pub result: ApprovalResult,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(seat: u8, text: &str) -> RequestApproval {
        RequestApproval {
            approval: ApprovalId(OpId::from_bytes([seat; 16])),
            seat: SeatId(OpId::from_bytes([seat; 16])),
            attempt: 1,
            class: ApprovalClass::Question,
            origin_host: "ai-core".into(),
            payload: ApprovalPayload {
                questions: vec![ApprovalQuestion {
                    question: text.into(),
                    header: None,
                    options: vec![],
                    multi_select: false,
                    allow_other: false,
                    approval: None,
                }],
                body: None,
                arguments: serde_json::Value::Null,
            },
            args_digest: Digest::of(b"placeholder"),
            timeout_ms: None,
        }
    }

    #[test]
    fn the_digest_binds_seat_attempt_and_the_whole_card() {
        let a = request(1, "Ship it?");
        assert_eq!(
            a.clone().canonical_digest().unwrap(),
            a.clone().canonical_digest().unwrap()
        );
        assert_ne!(
            a.clone().canonical_digest().unwrap(),
            request(2, "Ship it?").canonical_digest().unwrap()
        );
        assert_ne!(
            a.clone().canonical_digest().unwrap(),
            request(1, "Drop it?").canonical_digest().unwrap()
        );
        let mut other_attempt = a.clone();
        other_attempt.attempt = 2;
        assert_ne!(
            a.canonical_digest().unwrap(),
            other_attempt.canonical_digest().unwrap()
        );
    }
}
