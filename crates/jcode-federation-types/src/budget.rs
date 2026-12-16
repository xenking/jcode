use serde::{Deserialize, Serialize};

use crate::{OpId, Receipt};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SeatId(pub OpId);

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
    pub const ZERO: Self = Self::new(0, 0, 0, 0);
    pub const REQUEST: Self = Self::new(1, 0, 0, 0);
    pub const TOOL_CALL: Self = Self::new(0, 1, 0, 0);

    pub const fn new(
        requests: u64,
        tool_calls: u64,
        runtime_quanta: u64,
        currency_micros: u64,
    ) -> Self {
        Self {
            requests,
            tool_calls,
            runtime_quanta,
            currency_micros,
        }
    }

    pub fn checked_add(self, other: Self) -> Option<Self> {
        Some(Self::new(
            self.requests.checked_add(other.requests)?,
            self.tool_calls.checked_add(other.tool_calls)?,
            self.runtime_quanta.checked_add(other.runtime_quanta)?,
            self.currency_micros.checked_add(other.currency_micros)?,
        ))
    }

    pub fn checked_sub(self, other: Self) -> Option<Self> {
        Some(Self::new(
            self.requests.checked_sub(other.requests)?,
            self.tool_calls.checked_sub(other.tool_calls)?,
            self.runtime_quanta.checked_sub(other.runtime_quanta)?,
            self.currency_micros.checked_sub(other.currency_micros)?,
        ))
    }

    pub fn contains(self, other: Self) -> bool {
        self.checked_sub(other).is_some()
    }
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

impl UsageCheckpoint {
    pub fn in_flight(self) -> Option<Envelope> {
        self.debited
            .checked_sub(self.settled)?
            .checked_sub(self.unknown)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BudgetOperation {
    RequestBudget {
        seat: SeatId,
        amount: Envelope,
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
