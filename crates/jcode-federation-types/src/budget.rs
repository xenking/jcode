use serde::{Deserialize, Serialize};

pub use crate::SeatId;
use crate::{OpId, Receipt};

/// Highest federation minor version that carries budget extension operations.
pub const MINOR: u16 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CreditId(pub OpId);

/// Quantities, never tariffs, floating-point amounts or wall clock deadlines.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub requests: u64,
    pub tool_calls: u64,
    pub runtime_quanta: u64,
    pub currency_micros: u64,
}

impl Envelope {
    pub const ZERO: Self = Self {
        requests: 0,
        tool_calls: 0,
        runtime_quanta: 0,
        currency_micros: 0,
    };
    pub const REQUEST: Self = Self {
        requests: 1,
        ..Self::ZERO
    };
    pub const TOOL_CALL: Self = Self {
        tool_calls: 1,
        ..Self::ZERO
    };
}

/// A copy of one reservation, addressed to an already paired seat. Receiving
/// a credit does not pair a session or authorize remote execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credit {
    pub id: CreditId,
    pub seat: SeatId,
    pub amount: Envelope,
}

/// All counters are cumulative. `debited - settled - unknown` is still in
/// flight. An unknown debit stays charged even if no effect reached its target.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCheckpoint {
    pub sequence: u64,
    pub debited: Envelope,
    pub settled: Envelope,
    pub unknown: Envelope,
}

/// The requester's own meter at the moment it asks, so the coordinator wakes
/// with the real usage and current limits.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeterSnapshot {
    pub usage_requests: u64,
    pub usage_tool_calls: u64,
    pub usage_runtime_quanta: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_requests: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_tool_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_runtime_quanta: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BudgetOperation {
    RequestBudget {
        seat: SeatId,
        amount: Envelope,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meter: Option<MeterSnapshot>,
    },
    /// A hosted worker asks its coordinator for more budget. The operation ID
    /// is the request ID the coordinator names in grant_budget/deny_budget.
    ExtensionRequest {
        seat: SeatId,
        extra: Envelope,
        reason: String,
        remaining_work: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meter: Option<MeterSnapshot>,
    },
    /// One extension refused; the requester's worker wakes with this reason.
    ExtensionDenied {
        seat: SeatId,
        request: OpId,
        reason: String,
    },
    Credit {
        credit: Credit,
        request: Option<OpId>,
    },
    UsageCheckpoint {
        credit: CreditId,
        usage: UsageCheckpoint,
    },
    SealCredit {
        credit: CreditId,
        usage: UsageCheckpoint,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetResult {
    BudgetBlocked,
    GrantChanged,
    UsageChanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetReceipt {
    pub receipt: Receipt,
    pub result: BudgetResult,
}
