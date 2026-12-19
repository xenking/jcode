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

    pub(super) fn contains(&self, id: SeatId) -> bool {
        self.seats.contains_key(&id)
    }

    /// Keep a coordinator's root seat bounded by the coordinator's own
    /// envelope. Its cap follows a legitimate change in that envelope; a cap
    /// the owner lowered below it is never raised back.
    pub(super) fn check_parent_cap(&mut self, id: SeatId, envelope: Envelope) -> Result<()> {
        let seat = self.seats.get_mut(&id).context("unknown budget seat")?;
        if seat.cap == seat.envelope {
            seat.envelope = envelope;
            seat.cap = envelope;
        }
        Ok(())
    }

    pub(super) fn refresh_parent_cap(&mut self, seat: SeatId, envelope: Envelope) -> Result<()> {
        let parent = self
            .seat(seat)?
            .parent
            .context("a seat without a parent cannot be granted credit")?;
        self.check_parent_cap(parent, envelope)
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

    /// Grant the pending extension with exactly `amount`, subject to every
    /// ancestor's cap. A grant below the requested amount narrows the pending
    /// extension; a grant above it funds more than the blocked effect, which
    /// this tree has always allowed. The pending extension is consumed.
    pub(super) fn grant_pending(
        &mut self,
        id: CreditId,
        seat: SeatId,
        request: OpId,
        amount: Envelope,
    ) -> Result<Credit> {
        let (parent, requested) = {
            let current = self.seat(seat)?;
            let pending = current.pending.context("no extension pending")?;
            ensure!(pending.id == request, "extension request changed");
            ensure!(amount != Envelope::ZERO, "empty extension grant");
            (
                current
                    .parent
                    .context("a seat without a parent cannot be granted credit")?,
                pending.amount,
            )
        };
        let narrowed = !amount.contains(requested);
        let old = {
            let current = self.seat(seat)?;
            (current.envelope, current.cap)
        };
        // The grant is a transfer from the parent: the seat's own authorized
        // envelope grows by exactly the granted amount before the hold is
        // checked against every ancestor, including this seat itself.
        self.extend_envelope(seat, amount)?;
        if narrowed
            && let Some(seat) = self.seats.get_mut(&seat)
            && let Some(pending) = seat.pending.as_mut()
        {
            pending.amount = amount;
        }
        let granted = self.reserve(id, seat, parent, amount, Some(request));
        if granted.is_err()
            && let Some(seat) = self.seats.get_mut(&seat)
        {
            seat.envelope = old.0;
            seat.cap = old.1;
            if narrowed && let Some(pending) = seat.pending.as_mut() {
                pending.amount = requested;
            }
        }
        granted
    }

    /// Refuse the pending extension, freeing the seat for a later request.
    pub(super) fn deny(&mut self, seat: SeatId, request: OpId) -> Result<()> {
        let current = self.seats.get_mut(&seat).context("unknown budget seat")?;
        let pending = current.pending.context("no extension pending")?;
        ensure!(pending.id == request, "extension request changed");
        current.pending = None;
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

    /// Credits whose native charge must stay: every allocation except one
    /// released with no debit at all, which returns its charge on restart if
    /// the federation commit finished before the native release.
    pub(super) fn keep_native_charge_ids(&self) -> Vec<String> {
        self.allocations
            .iter()
            .filter(|(_, allocation)| {
                !(allocation.sealed && allocation.usage.debited == Envelope::ZERO)
            })
            .map(|(id, _)| id.0.to_string())
            .collect()
    }
}

fn add(left: Envelope, right: Envelope) -> Result<Envelope> {
    left.checked_add(right).context("budget counter overflow")
}

#[cfg(test)]
#[path = "tree_tests.rs"]
mod tests;
