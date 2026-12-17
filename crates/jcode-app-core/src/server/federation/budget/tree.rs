use std::collections::{BTreeMap, btree_map::Entry};

use anyhow::{Context, Result, ensure};
use jcode_federation_types::{
    DaemonId, OpId,
    budget::{Credit, CreditId, Envelope, SeatId, UsageCheckpoint},
};
use serde::{Deserialize, Serialize};

use super::amount::{CheckedAmount, in_flight};

#[derive(Default, Serialize, Deserialize)]
pub(super) struct BudgetTree {
    seats: BTreeMap<SeatId, Seat>,
    allocations: BTreeMap<CreditId, Allocation>,
}

#[derive(Serialize, Deserialize)]
struct Seat {
    parent: Option<SeatId>,
    executor: DaemonId,
    envelope: Envelope,
    cap: Envelope,
    pending: Option<Extension>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Extension {
    id: OpId,
    amount: Envelope,
}

#[derive(Serialize, Deserialize)]
struct Allocation {
    credit: Credit,
    usage: UsageCheckpoint,
    sealed: bool,
    #[serde(default)]
    restored: bool,
}

impl Allocation {
    fn exposure(&self) -> Envelope {
        if self.sealed {
            self.usage.debited
        } else {
            self.credit.amount
        }
    }

    fn checkpoint(&mut self, next: UsageCheckpoint, seal: bool) -> Result<()> {
        let previous = self.usage;
        if next.sequence < previous.sequence && !seal {
            return Ok(());
        }
        ensure!(
            next.sequence >= previous.sequence,
            "cannot seal at a stale sequence"
        );
        ensure!(
            next.sequence != previous.sequence || next == previous,
            "checkpoint sequence reused with different counters"
        );
        ensure!(!self.sealed || next == previous, "credit already sealed");
        ensure!(
            self.credit.amount.contains(next.debited),
            "debit exceeds credit"
        );
        ensure!(
            next.debited.contains(previous.debited)
                && next.settled.contains(previous.settled)
                && next.unknown.contains(previous.unknown),
            "cumulative counters regressed"
        );
        let in_flight = in_flight(next).context("classified usage exceeds debits")?;
        ensure!(
            !seal || in_flight == Envelope::ZERO,
            "seal has in-flight debits"
        );
        self.usage = next;
        self.sealed |= seal;
        Ok(())
    }
}

/// Held is exposure not yet classified as settled or provably unknown. It
/// includes rights W can still spend even if R cannot reach it.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct SeatBalance {
    own: Envelope,
    children: Envelope,
    unused: Envelope,
    settled: Envelope,
    unknown: Envelope,
    held: Envelope,
}

impl BudgetTree {
    pub(super) fn add_seat(
        &mut self,
        id: SeatId,
        parent: Option<SeatId>,
        executor: DaemonId,
        envelope: Envelope,
    ) -> Result<()> {
        if let Some(parent) = parent {
            self.seat(parent)?;
        }
        let Entry::Vacant(entry) = self.seats.entry(id) else {
            anyhow::bail!("seat already exists");
        };
        entry.insert(Seat {
            parent,
            executor,
            envelope,
            cap: envelope,
            pending: None,
        });
        Ok(())
    }

    fn seat(&self, id: SeatId) -> Result<&Seat> {
        self.seats.get(&id).context("unknown budget seat")
    }

    pub(super) fn executor(&self, id: SeatId) -> Result<DaemonId> {
        Ok(self.seat(id)?.executor)
    }

    #[cfg(debug_assertions)]
    pub(super) fn pending(&self, id: SeatId) -> Result<Option<(SeatId, OpId, Envelope)>> {
        let seat = self.seat(id)?;
        Ok(seat
            .parent
            .zip(seat.pending)
            .map(|(parent, req)| (parent, req.id, req.amount)))
    }

    fn path(&self, id: SeatId) -> impl Iterator<Item = SeatId> + '_ {
        std::iter::successors(Some(id), |seat| self.seats[seat].parent)
    }

    pub(super) fn set_cap(&mut self, id: SeatId, cap: Envelope) -> Result<()> {
        let seat = self.seats.get_mut(&id).context("unknown budget seat")?;
        ensure!(
            seat.envelope.contains(cap),
            "cap exceeds the authorized envelope"
        );
        seat.cap = cap;
        Ok(())
    }

    /// Add rights to a seat's envelope (and its cap when it was not lowered).
    /// Used by the production remote-spawn entrance: a coordinator seat gains
    /// the envelope of each child, and a parent seat gains a child's grant.
    pub(super) fn extend_envelope(&mut self, id: SeatId, amount: Envelope) -> Result<()> {
        let seat = self.seats.get_mut(&id).context("unknown budget seat")?;
        let old_envelope = seat.envelope;
        let raised_cap = seat.cap == old_envelope;
        seat.envelope = add(seat.envelope, amount)?;
        if raised_cap {
            seat.cap = seat.envelope;
        }
        Ok(())
    }

    /// Extend a seat and every ancestor by `amount` for a nested child grant.
    pub(super) fn extend_chain(&mut self, id: SeatId, amount: Envelope) -> Result<()> {
        let chain: Vec<SeatId> = self.path(id).collect();
        for seat in chain {
            self.extend_envelope(seat, amount)?;
        }
        Ok(())
    }

    /// Move part of a parent seat's credit to a nested child. Ancestor
    /// envelopes and caps stay unchanged; the parent keeps the remainder.
    pub(super) fn plan_move_to_child(
        &self,
        parent_credit: CreditId,
        parent: SeatId,
        amount: Envelope,
    ) -> Result<(Envelope, DaemonId)> {
        ensure!(amount != Envelope::ZERO, "empty child budget");
        let allocation = self
            .allocations
            .get(&parent_credit)
            .context("unknown parent credit")?;
        ensure!(
            allocation.credit.seat == parent,
            "parent credit belongs to another seat"
        );
        ensure!(!allocation.sealed, "parent credit is already sealed");
        let remaining = allocation
            .credit
            .amount
            .checked_sub(amount)
            .context("child budget exceeds the parent's credit")?;
        ensure!(
            remaining.contains(allocation.usage.debited),
            "child budget exceeds the parent's unspent credit"
        );
        Ok((remaining, self.executor(parent)?))
    }

    pub(super) fn move_credit_to_child(
        &mut self,
        parent_credit: CreditId,
        child_credit: CreditId,
        child: SeatId,
        parent: SeatId,
        executor: DaemonId,
        amount: Envelope,
    ) -> Result<(Credit, Envelope, DaemonId)> {
        let (remaining, parent_executor) =
            self.plan_move_to_child(parent_credit, parent, amount)?;
        let Entry::Vacant(entry) = self.seats.entry(child) else {
            anyhow::bail!("seat already exists");
        };
        entry.insert(Seat {
            parent: Some(parent),
            executor,
            envelope: amount,
            cap: amount,
            pending: None,
        });
        if let Some(allocation) = self.allocations.get_mut(&parent_credit) {
            allocation.credit.amount = remaining;
        }
        let credit = self.reserve(child_credit, child, parent, amount, None)?;
        Ok((credit, remaining, parent_executor))
    }

    /// A coordinator seat created for a remote spawn. An existing seat gains
    /// the extra envelope (and its cap follows when it was not lowered).
    pub(super) fn ensure_root_seat(
        &mut self,
        id: SeatId,
        executor: DaemonId,
        amount: Envelope,
    ) -> Result<()> {
        if self.seats.contains_key(&id) {
            return self.extend_envelope(id, amount);
        }
        self.add_seat(id, None, executor, amount)
    }

    /// Release a reservation that was never sent to its executor: sealing
    /// with zero debits removes its exposure from every ancestor.
    pub(super) fn seal_unused(&mut self, id: CreditId) -> Result<()> {
        let allocation = self
            .allocations
            .get_mut(&id)
            .context("unknown budget credit")?;
        ensure!(
            allocation.usage.debited == Envelope::ZERO
                && super::amount::in_flight(allocation.usage) == Some(Envelope::ZERO),
            "credit was already used"
        );
        allocation.sealed = true;
        Ok(())
    }

    /// Undo the parent-credit reduction for a child that failed before any
    /// work was funded. The child allocation must already be sealed unused.
    pub(super) fn restore_parent_credit(
        &mut self,
        parent_credit: CreditId,
        child_credit: CreditId,
    ) -> Result<bool> {
        let Some(child) = self.allocations.get(&child_credit) else {
            return Ok(false);
        };
        if child.restored {
            return Ok(false);
        }
        ensure!(child.sealed, "release the child credit before restoring it");
        ensure!(
            child.usage.debited == Envelope::ZERO
                && super::amount::in_flight(child.usage) == Some(Envelope::ZERO),
            "child credit was already used"
        );
        let amount = child.credit.amount;
        let parent = self
            .allocations
            .get_mut(&parent_credit)
            .context("parent credit is missing")?;
        ensure!(!parent.sealed, "parent credit is already sealed");
        parent.credit.amount = add(parent.credit.amount, amount)?;
        if let Some(child) = self.allocations.get_mut(&child_credit) {
            child.restored = true;
        }
        Ok(true)
    }

    pub(super) fn credit_amount(&self, id: CreditId) -> Option<Envelope> {
        self.allocations
            .get(&id)
            .map(|allocation| allocation.credit.amount)
    }

    pub(super) fn request(
        &mut self,
        from: DaemonId,
        seat: SeatId,
        id: OpId,
        amount: Envelope,
    ) -> Result<()> {
        let seat = self.seats.get_mut(&seat).context("unknown budget seat")?;
        ensure!(seat.executor == from, "peer is not the seat's executor");
        ensure!(amount != Envelope::ZERO, "empty extension");
        // One blocked effect per seat. A second effect can ask after the first
        // grant is accepted, but cannot replace the pending parent's decision.
        ensure!(seat.pending.is_none(), "extension already pending");
        seat.pending = Some(Extension { id, amount });
        Ok(())
    }

    pub(super) fn reserve(
        &mut self,
        id: CreditId,
        seat: SeatId,
        parent: SeatId,
        amount: Envelope,
        request: Option<OpId>,
    ) -> Result<Credit> {
        let target = self.seat(seat)?;
        ensure!(
            target.parent == Some(parent),
            "only the parent may grant credit"
        );
        ensure!(amount != Envelope::ZERO, "empty credit");
        ensure!(
            !self.allocations.contains_key(&id),
            "credit already allocated"
        );
        match (request, target.pending) {
            (Some(id), Some(pending)) => ensure!(
                id == pending.id && amount.contains(pending.amount),
                "grant must cover the pending extension"
            ),
            (None, None) => (),
            _ => anyhow::bail!("extension request changed"),
        }
        for ancestor in self.path(seat) {
            let current = self.balance(ancestor)?;
            let exposure = add(current.own, current.children)?;
            ensure!(
                self.seat(ancestor)?.cap.contains(add(exposure, amount)?),
                "allocation exceeds cap at {}",
                ancestor.0
            );
        }
        let credit = Credit { id, seat, amount };
        self.allocations.insert(
            id,
            Allocation {
                credit,
                usage: UsageCheckpoint::default(),
                sealed: false,
                restored: false,
            },
        );
        self.seats
            .get_mut(&seat)
            .context("unknown budget seat")?
            .pending = None;
        Ok(credit)
    }

    pub(super) fn checkpoint(
        &mut self,
        from: DaemonId,
        credit: CreditId,
        usage: UsageCheckpoint,
        seal: bool,
    ) -> Result<()> {
        let seat = self
            .allocations
            .get(&credit)
            .context("unknown budget credit")?
            .credit
            .seat;
        ensure!(
            self.executor(seat)? == from,
            "peer is not the allocation's executor"
        );
        self.allocations
            .get_mut(&credit)
            .context("unknown budget credit")?
            .checkpoint(usage, seal)
    }

    pub(super) fn balance(&self, id: SeatId) -> Result<SeatBalance> {
        let seat = self.seat(id)?;
        let mut balance = SeatBalance::default();
        for a in self.allocations.values() {
            if a.credit.seat == id {
                balance.own = add(balance.own, a.exposure())?;
            } else if self.path(a.credit.seat).any(|ancestor| ancestor == id) {
                balance.children = add(balance.children, a.exposure())?;
            } else {
                continue;
            }
            balance.settled = add(balance.settled, a.usage.settled)?;
            balance.unknown = add(balance.unknown, a.usage.unknown)?;
        }
        let exposure = add(balance.own, balance.children)?;
        balance.unused = seat
            .envelope
            .checked_sub(exposure)
            .context("exposure exceeds envelope")?;
        balance.held = exposure
            .checked_sub(add(balance.settled, balance.unknown)?)
            .context("classified usage exceeds exposure")?;
        Ok(balance)
    }
}

fn add(left: Envelope, right: Envelope) -> Result<Envelope> {
    left.checked_add(right).context("budget counter overflow")
}

#[cfg(test)]
#[path = "tree_tests.rs"]
mod tests;
