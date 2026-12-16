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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Command, Operation, Request, decode_frame, encode_frame};

    #[test]
    fn federation_budget_wire_round_trips_all_operations() {
        let op = OpId::from_bytes([7; 16]);
        let credit = Credit {
            id: CreditId(op),
            seat: SeatId(op),
            amount: Envelope::REQUEST,
        };
        let usage = UsageCheckpoint {
            sequence: 1,
            debited: Envelope::REQUEST,
            settled: Envelope::REQUEST,
            unknown: Envelope::ZERO,
        };
        for action in [
            BudgetOperation::RequestBudget {
                seat: credit.seat,
                amount: Envelope::REQUEST,
            },
            BudgetOperation::Credit {
                credit,
                request: Some(op),
            },
            BudgetOperation::UsageCheckpoint {
                credit: credit.id,
                usage,
            },
            BudgetOperation::SealCredit {
                credit: credit.id,
                usage,
            },
        ] {
            let request = Request::Command(Command {
                op,
                body: Operation::Budget(action),
            });
            let frame = encode_frame(&request).unwrap();
            assert_eq!(decode_frame::<Request>(&frame[4..]).unwrap(), request);
        }
    }
}
