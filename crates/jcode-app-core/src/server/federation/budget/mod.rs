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

use anyhow::{Result, ensure};
use jcode_federation_types::{
    Command, DaemonId, MessageId, OpId, Operation, Receipt, Refusal, RefusalKind, Reply,
    budget::{BudgetOperation, BudgetReceipt, BudgetResult},
};
use rusqlite::Connection;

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

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use tests::register_bound_session;
