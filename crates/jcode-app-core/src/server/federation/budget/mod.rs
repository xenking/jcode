//! Coordinator reservations and executor debits share a commit point with
//! their outbound operations or inbound receipts, never with an external effect.

#[cfg(debug_assertions)]
mod admin;
mod amount;
mod effect;
mod journal;
mod outbox;
mod store;
mod tree;

use std::path::Path;

use anyhow::{Context, Result, ensure};
use jcode_federation_types::{
    Command, DaemonId, MessageId, OpId, Operation, Receipt, Refusal, RefusalKind, Reply,
    budget::{BudgetOperation, BudgetReceipt, BudgetResult, Credit, CreditId, Envelope, SeatId},
};
use rusqlite::{Connection, OptionalExtension};

use super::request::Outbox;
use store::Store;

#[cfg(debug_assertions)]
pub use admin::budget_test;
pub(crate) use effect::{Effect, Permit, has_binding};

pub(super) struct Budget(Store);

impl Budget {
    pub(super) fn start(home: &Path, requests: Outbox) -> Result<Self> {
        let store = Store::new(home);
        store.recover_once(|| journal::recover(&store))?;
        tokio::spawn(outbox::deliver_forever(store.clone(), requests));
        Ok(Self(store))
    }

    pub(super) fn receipt(&self, peer: DaemonId, op: OpId) -> Result<Option<BudgetReceipt>> {
        if !self.0.exists()? {
            return Ok(None);
        }
        store::receipt(&self.0.connect()?, peer, op)
    }

    pub(super) fn command(
        &self,
        peer: DaemonId,
        command: Command,
        action: BudgetOperation,
    ) -> Reply {
        match self.apply(peer, command, action) {
            Ok(reply) => reply,
            Err(error) => {
                crate::logging::warn(&format!("federation budget command refused: {error:#}"));
                let reason = if error.is::<rusqlite::Error>()
                    || error.is::<std::io::Error>()
                    || error.is::<serde_json::Error>()
                {
                    RefusalKind::Unavailable
                } else {
                    RefusalKind::NotVisible
                };
                Reply::Refused(Refusal::new(reason, "budget operation not applied"))
            }
        }
    }

    fn apply(&self, peer: DaemonId, command: Command, action: BudgetOperation) -> Result<Reply> {
        ensure!(self.0.exists()?, "no federation budget configured");
        let op = command.op;
        let payload = command.body.digest()?;
        self.0.commit(|db| {
            if let Some(existing) = store::receipt(db, peer, op)? {
                return Ok(if existing.receipt.payload == payload {
                    Reply::BudgetReceipt(existing)
                } else {
                    op_conflict()
                });
            }
            let result = apply_action(db, peer, op, action)?;
            let receipt = BudgetReceipt {
                receipt: Receipt {
                    op,
                    payload,
                    message: MessageId::derive(peer, op),
                },
                result,
            };
            store::save_receipt(db, peer, &receipt)?;
            Ok(Reply::BudgetReceipt(receipt))
        })
    }
}

fn apply_action(
    db: &Connection,
    peer: DaemonId,
    op: OpId,
    action: BudgetOperation,
) -> Result<BudgetResult> {
    let result = match action {
        BudgetOperation::Credit { credit, request } => {
            ensure!(credit.id.0 == op, "credit ID does not match its operation");
            journal::accept(db, peer, credit, request)?;
            BudgetResult::GrantChanged
        }
        BudgetOperation::ReduceCredit { credit, amount } => {
            journal::reduce(db, peer, credit, amount)?;
            BudgetResult::GrantChanged
        }
        BudgetOperation::RestoreCredit { credit, amount } => {
            journal::restore(db, peer, credit, amount)?;
            BudgetResult::GrantChanged
        }
        BudgetOperation::RequestBudget { seat, amount } => {
            let mut tree = store::tree(db)?;
            tree.request(peer, seat, op, amount)?;
            store::save_tree(db, &tree)?;
            BudgetResult::BudgetBlocked
        }
        BudgetOperation::UsageCheckpoint { credit, usage }
        | BudgetOperation::SealCredit { credit, usage } => {
            let mut tree = store::tree(db)?;
            tree.checkpoint(
                peer,
                credit,
                usage,
                matches!(action, BudgetOperation::SealCredit { .. }),
            )?;
            store::save_tree(db, &tree)?;
            BudgetResult::UsageChanged
        }
    };
    Ok(result)
}

pub(super) fn op_conflict() -> Reply {
    Reply::Refused(Refusal::new(
        RefusalKind::OpConflict,
        "this operation ID was used with a different payload",
    ))
}

pub(super) fn unavailable(error: anyhow::Error) -> Reply {
    crate::logging::warn(&format!("federation budget receipt unavailable: {error:#}"));
    Reply::Refused(Refusal::new(
        RefusalKind::Unavailable,
        "the receiver could not read the receipt",
    ))
}

pub(super) fn split(command: &Command) -> Option<BudgetOperation> {
    match command.body {
        Operation::Budget(action) => Some(action),
        _ => None,
    }
}

/// The seat and coordinator daemon a local session is bound to, if any.
pub(super) fn session_binding(
    home: &Path,
    session: &str,
) -> Result<Option<(jcode_federation_types::SeatId, DaemonId)>> {
    journal::session_binding(&Store::new(home), session)
}

/// The executor daemon that owns a seat, when R has one configured.
pub(super) fn seat_executor(
    home: &Path,
    seat: jcode_federation_types::SeatId,
) -> Result<Option<DaemonId>> {
    let store = Store::new(home);
    if !store.exists()? {
        return Ok(None);
    }
    let tree = store::tree(&store.connect()?)?;
    match tree.executor(seat) {
        Ok(executor) => Ok(Some(executor)),
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
pub(crate) fn register_binding_for_test(
    home: &Path,
    seat: jcode_federation_types::SeatId,
    root: DaemonId,
    session: &str,
) -> Result<()> {
    let store = Store::new(home);
    if !store.exists()? {
        store.initialize()?;
    }
    store.commit(|db| {
        db.execute(
            "INSERT INTO bindings(seat,session,root) VALUES(?1,?2,?3)",
            rusqlite::params![seat.0.to_string(), session, root.to_string()],
        )?;
        Ok(())
    })
}

#[cfg(test)]
pub(crate) fn register_seat_for_test(
    home: &Path,
    seat: jcode_federation_types::SeatId,
    executor: DaemonId,
) -> Result<()> {
    let store = Store::new(home);
    if !store.exists()? {
        store.initialize()?;
    }
    store.commit(|db| {
        let mut tree = store::tree(db)?;
        tree.add_seat(
            seat,
            None,
            executor,
            jcode_federation_types::budget::Envelope::ZERO,
        )?;
        store::save_tree(db, &tree)
    })
}

/// Production entrance for a remote spawn on R: reserve the child allocation
/// against its parent chain in one transaction. No credit is sent until the
/// commit succeeds and W has bound the seat to its session.
pub(super) fn spawn_reserve(
    home: &Path,
    parent: SeatId,
    parent_is_root: bool,
    child: SeatId,
    executor: DaemonId,
    amount: Envelope,
) -> Result<Credit> {
    let store = Store::new(home);
    if !store.exists()? {
        store.initialize()?;
    }
    store.commit(|db| {
        let mut tree = store::tree(db)?;
        if parent_is_root {
            tree.ensure_root_seat(parent, DaemonId::from_bytes([0; 32]), amount)?;
        } else {
            tree.extend_chain(parent, amount)?;
        }
        tree.add_seat(child, Some(parent), executor, amount)?;
        let op = outbox::fresh_id();
        let credit = tree.reserve(CreditId(op), child, parent, amount, None)?;
        store::save_tree(db, &tree)?;
        Ok(credit)
    })
}

pub(super) fn spawn_send_credit(home: &Path, credit: Credit, executor: DaemonId) -> Result<()> {
    let store = Store::new(home);
    store.commit(|db| {
        outbox::enqueue(
            db,
            &format!("spawn-credit:{}", credit.id.0),
            executor,
            credit.id.0,
            BudgetOperation::Credit {
                credit,
                request: None,
            },
        )
    })
}

/// Plan a nested child's budget transfer from the parent's existing credit.
/// The caller must get this reduction acknowledged by the parent's executor
/// before calling [`apply_child_move`] and funding the child.
pub(super) fn child_move_plan(
    home: &Path,
    parent: SeatId,
    parent_credit: CreditId,
    amount: Envelope,
) -> Result<(Envelope, DaemonId)> {
    let store = Store::new(home);
    if !store.exists()? {
        store.initialize()?;
    }
    let tree = store::tree(&store.connect()?)?;
    tree.plan_move_to_child(parent_credit, parent, amount)
}

/// Apply an acknowledged nested child budget transfer. Ancestor envelopes
/// and caps do not grow; the parent's credit keeps the remainder.
pub(super) fn apply_child_move(
    home: &Path,
    parent: SeatId,
    parent_credit: CreditId,
    child: SeatId,
    executor: DaemonId,
    amount: Envelope,
) -> Result<Credit> {
    let store = Store::new(home);
    store.commit(|db| {
        let mut tree = store::tree(db)?;
        let op = outbox::fresh_id();
        let (credit, _, _) = tree.move_credit_to_child(
            parent_credit,
            CreditId(op),
            child,
            parent,
            executor,
            amount,
        )?;
        store::save_tree(db, &tree)?;
        Ok(credit)
    })
}

pub(super) fn spawn_release_credit(home: &Path, credit: CreditId) -> Result<()> {
    let store = Store::new(home);
    if !store.exists()? {
        return Ok(());
    }
    store.commit(|db| {
        let mut tree = store::tree(db)?;
        tree.seal_unused(credit)?;
        store::save_tree(db, &tree)?;
        Ok(())
    })
}

/// Give a failed nested child's reserved amount back to its parent credit on
/// both daemons. The tree marker makes repeats idempotent and the outbox job
/// retries delivery to the parent's executor.
pub(super) fn spawn_restore_parent_credit(
    home: &Path,
    parent_credit: CreditId,
    child_credit: CreditId,
    executor: DaemonId,
) -> Result<()> {
    let store = Store::new(home);
    if !store.exists()? {
        return Ok(());
    }
    store.commit(|db| {
        let mut tree = store::tree(db)?;
        if !tree.restore_parent_credit(parent_credit, child_credit)? {
            return Ok(());
        }
        let amount = tree
            .credit_amount(child_credit)
            .context("restored child credit is missing")?;
        outbox::enqueue(
            db,
            &format!("spawn-restore:{}", child_credit.0),
            executor,
            outbox::fresh_id(),
            BudgetOperation::RestoreCredit {
                credit: parent_credit,
                amount,
            },
        )?;
        store::save_tree(db, &tree)
    })
}

/// Production entrance on W: bind the seat to its session before any credit
/// can be accepted for it. Idempotent for a repeated commit.
pub(super) fn spawn_bind(home: &Path, seat: SeatId, session: &str, root: DaemonId) -> Result<()> {
    let store = Store::new(home);
    if !store.exists()? {
        store.initialize()?;
    }
    store.commit(|db| {
        let existing: Option<(String, String)> = db
            .query_row(
                "SELECT session,root FROM bindings WHERE seat=?1",
                [seat.0.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((bound_session, bound_root)) = existing {
            ensure!(
                bound_root == root.to_string(),
                "seat is already bound to another coordinator"
            );
            if bound_session == session {
                return Ok(());
            }
            db.execute(
                "UPDATE credits SET sealed=1 WHERE seat=?1 AND NOT sealed",
                [seat.0.to_string()],
            )?;
            db.execute(
                "UPDATE bindings SET session=?2, root=?3, pending=NULL WHERE seat=?1",
                rusqlite::params![seat.0.to_string(), session, root.to_string()],
            )?;
            return Ok(());
        }
        db.execute(
            "INSERT INTO bindings(seat,session,root) VALUES(?1,?2,?3)",
            rusqlite::params![seat.0.to_string(), session, root.to_string()],
        )?;
        Ok(())
    })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use tests::register_bound_session;
