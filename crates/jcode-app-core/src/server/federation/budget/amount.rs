use jcode_federation_types::budget::{Envelope, UsageCheckpoint};

pub(super) trait CheckedAmount: Sized {
    fn checked_add(self, other: Self) -> Option<Self>;
    fn checked_sub(self, other: Self) -> Option<Self>;

    fn contains(self, other: Self) -> bool {
        self.checked_sub(other).is_some()
    }
}

impl CheckedAmount for Envelope {
    fn checked_add(self, other: Self) -> Option<Self> {
        Some(Self {
            requests: self.requests.checked_add(other.requests)?,
            tool_calls: self.tool_calls.checked_add(other.tool_calls)?,
            runtime_quanta: self.runtime_quanta.checked_add(other.runtime_quanta)?,
            currency_micros: self.currency_micros.checked_add(other.currency_micros)?,
        })
    }

    fn checked_sub(self, other: Self) -> Option<Self> {
        Some(Self {
            requests: self.requests.checked_sub(other.requests)?,
            tool_calls: self.tool_calls.checked_sub(other.tool_calls)?,
            runtime_quanta: self.runtime_quanta.checked_sub(other.runtime_quanta)?,
            currency_micros: self.currency_micros.checked_sub(other.currency_micros)?,
        })
    }
}

pub(super) fn in_flight(usage: UsageCheckpoint) -> Option<Envelope> {
    usage
        .debited
        .checked_sub(usage.settled)?
        .checked_sub(usage.unknown)
}
