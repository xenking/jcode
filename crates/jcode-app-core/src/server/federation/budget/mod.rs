//! Coordinator reservations and executor debits share a commit point with
//! their outbound operations or inbound receipts, never with an external effect.

#[cfg(debug_assertions)]
mod admin;
mod amount;
mod effect;
mod extensions;
mod journal;
mod outbox;
mod store;
mod tree;

use std::fs::File;
use std::path::{Path, PathBuf};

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
pub(crate) use extensions::{decide_remote, start_loops, submit_worker_request};

pub(super) struct Budget {
    store: Store,
    home: PathBuf,
}

impl Budget {
    #[cfg(test)]
    fn from_store(store: Store) -> Self {
        let home = store.home().to_path_buf();
        Self { store, home }
    }

    pub(super) fn start(home: &Path, requests: Outbox) -> Result<Self> {
        let store = Store::new(home);
        if store.exists()? {
            store.ensure_extensions()?;
        }
        store.recover_once(|| journal::recover(&store))?;
        reconcile_native_charges(&store)?;
        tokio::spawn(outbox::deliver_forever(store.clone(), requests));
        Ok(Self {
            store,
            home: home.to_path_buf(),
        })
    }

    pub(super) fn receipt(&self, peer: DaemonId, op: OpId) -> Result<Option<BudgetReceipt>> {
        if !self.store.exists()? {
            return Ok(None);
        }
        store::receipt(&self.store.connect()?, peer, op)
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
        ensure!(self.store.exists()?, "no federation budget configured");
        let op = command.op;
        let payload = command.body.digest()?;
        let metadata = match &action {
            BudgetOperation::RequestBudget { seat, .. }
            | BudgetOperation::ExtensionRequest { seat, .. } => {
                crate::server::harness_listener::federation::spawn::coordinator_budget_metadata(
                    &self.home, *seat, peer,
                )
            }
            _ => None,
        };
        if matches!(&action, BudgetOperation::ExtensionRequest { .. }) && metadata.is_none() {
            anyhow::bail!("no such hosted seat for this coordinator");
        }
        self.store.commit(|db| {
            if let Some(existing) = store::receipt(db, peer, op)? {
                return Ok(if existing.receipt.payload == payload {
                    Reply::BudgetReceipt(existing)
                } else {
                    op_conflict()
                });
            }
            let result = apply_action(db, peer, op, action, metadata, &self.home)?;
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

/// One cross-process gate around a native charge and the federation commit
/// that follows it. Another daemon sharing this home runs restart
/// reconciliation under the same gate, so it cannot see a live writer's
/// half-done pair and release its charge.
struct NativeChargeLock {
    _file: File,
}

impl NativeChargeLock {
    fn acquire(home: &Path) -> Result<Self> {
        let dir = home.join("federation");
        std::fs::create_dir_all(&dir)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join("native-charges.lock"))?;
        file.lock()?;
        Ok(Self { _file: file })
    }
}

fn apply_action(
    db: &Connection,
    peer: DaemonId,
    op: OpId,
    action: BudgetOperation,
    metadata: Option<crate::server::harness_listener::federation::spawn::BudgetSeatMetadata>,
    home: &Path,
) -> Result<BudgetResult> {
    let seal = matches!(&action, BudgetOperation::SealCredit { .. });
    let result = match action {
        BudgetOperation::Credit { credit, request } => {
            ensure!(credit.id.0 == op, "credit ID does not match its operation");
            journal::accept(db, peer, credit, request, home)?;
            if let Some(request) = request {
                extensions::mark_granted_from_credit(db, credit, request)?;
            }
            BudgetResult::GrantChanged
        }
        BudgetOperation::RequestBudget {
            seat,
            amount,
            meter,
        } => {
            let mut tree = store::tree(db)?;
            tree.request(peer, seat, op, amount)?;
            if let Some(metadata) = &metadata {
                let (reason, remaining_work) = extensions::auto_park_reason();
                let meter = meter
                    .map(extensions::meter_from_snapshot)
                    .unwrap_or(metadata.meter);
                extensions::insert_request(
                    db,
                    seat,
                    op,
                    "coordinator",
                    &metadata.address,
                    &metadata.coordinator,
                    &metadata.coordinator,
                    extensions::delta_from_envelope(amount),
                    reason,
                    remaining_work,
                    &meter,
                )?;
            }
            store::save_tree(db, &tree)?;
            BudgetResult::BudgetBlocked
        }
        BudgetOperation::ExtensionRequest {
            seat,
            extra,
            reason,
            remaining_work,
            meter,
        } => {
            let metadata = metadata.context("no such hosted seat for this coordinator")?;
            let mut tree = store::tree(db)?;
            tree.request(peer, seat, op, extra)?;
            let meter = meter
                .map(extensions::meter_from_snapshot)
                .unwrap_or(metadata.meter);
            extensions::insert_request(
                db,
                seat,
                op,
                "coordinator",
                &metadata.address,
                &metadata.coordinator,
                &metadata.coordinator,
                extensions::delta_from_envelope(extra),
                &reason,
                &remaining_work,
                &meter,
            )?;
            store::save_tree(db, &tree)?;
            BudgetResult::BudgetBlocked
        }
        BudgetOperation::ExtensionDenied {
            seat,
            request,
            reason,
        } => {
            journal::deny(db, peer, seat, request, &reason)?;
            BudgetResult::GrantChanged
        }
        BudgetOperation::UsageCheckpoint { credit, usage }
        | BudgetOperation::SealCredit { credit, usage } => {
            let mut tree = store::tree(db)?;
            tree.checkpoint(peer, credit, usage, seal)?;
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
    match &command.body {
        Operation::Budget(action) => Some(action.clone()),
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

/// Whether a bound session has received any credit yet. A hosted worker's
/// first turn waits for its spawn credit so the first paid effect does not
/// mistake a delivery race for exhaustion.
pub(super) fn session_has_credit(home: &Path, session: &str) -> bool {
    let store = Store::new(home);
    let has = || -> Result<bool> {
        if !store.exists()? {
            return Ok(false);
        }
        let db = store.connect()?;
        let found: Option<i64> = db
            .query_row(
                "SELECT 1 FROM credits JOIN bindings USING(seat) WHERE bindings.session=?1 LIMIT 1",
                [session],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    };
    match has() {
        Ok(has) => has,
        Err(error) => {
            crate::logging::warn(&format!("federation budget credit check: {error:#}"));
            false
        }
    }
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

/// Production entrance for a remote spawn on R: reserve the worker allocation
/// under its coordinator seat in one transaction. No credit is sent until the
/// commit succeeds and W has bound the seat to its session.
pub(super) fn spawn_reserve(
    home: &Path,
    coordinator: &str,
    parent: SeatId,
    child: SeatId,
    executor: DaemonId,
    coordinator_envelope: Envelope,
    amount: Envelope,
) -> Result<Credit> {
    let _lock = NativeChargeLock::acquire(home)?;
    let op = outbox::fresh_id();
    let credit_id = CreditId(op);
    let native = jcode_base::worker_budget::charge_remote_grant(
        coordinator,
        &op.to_string(),
        extensions::delta_from_envelope(amount),
    )?;
    let charged = matches!(native, jcode_base::worker_budget::RemoteCharge::Charged);
    let result = (|| {
        let store = Store::new(home);
        if !store.exists()? {
            store.initialize()?;
        }
        store.commit(|db| {
            let mut tree = store::tree(db)?;
            if tree.contains(parent) {
                tree.check_parent_cap(parent, coordinator_envelope)?;
            } else {
                tree.add_seat(
                    parent,
                    None,
                    DaemonId::from_bytes([0; 32]),
                    coordinator_envelope,
                )?;
            }
            tree.add_seat(child, Some(parent), executor, amount)?;
            let credit = tree.reserve(credit_id, child, parent, amount, None)?;
            store::save_tree(db, &tree)?;
            Ok(credit)
        })
    })();
    if result.is_err() && charged {
        rollback_native_charge(&op.to_string());
    }
    result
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

pub(super) fn spawn_release_credit(home: &Path, credit: CreditId) -> Result<()> {
    let store = Store::new(home);
    if store.exists()? {
        store.commit(|db| {
            let mut tree = store::tree(db)?;
            tree.seal_unused(credit)?;
            store::save_tree(db, &tree)?;
            Ok(())
        })?;
    }
    jcode_base::worker_budget::release_remote_charge(&credit.0.to_string())?;
    Ok(())
}

fn reconcile_native_charges(store: &Store) -> Result<()> {
    let _lock = NativeChargeLock::acquire(store.home())?;
    let keep = if store.exists()? {
        let db = store.connect()?;
        store::tree(&db)?.keep_native_charge_ids()
    } else {
        Vec::new()
    };
    let released = jcode_base::worker_budget::settle_remote_charges(&keep)?;
    if released > 0 {
        crate::logging::debug(&format!(
            "federation budget restart returned {released} unused native charges"
        ));
    }
    Ok(())
}

pub(super) fn rollback_native_charge(credit: &str) {
    if let Err(error) = jcode_base::worker_budget::release_remote_charge(credit) {
        crate::logging::warn(&format!(
            "federation budget native charge rollback: {error:#}"
        ));
    }
}

#[cfg(test)]
pub(super) fn reconcile_native_charges_for_test(home: &Path) -> Result<()> {
    reconcile_native_charges(&Store::new(home))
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
                "UPDATE bindings SET session=?2, root=?3, pending=NULL, denied=NULL WHERE seat=?1",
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
#[path = "native_ledger_tests.rs"]
mod native_ledger_tests;

#[cfg(test)]
#[path = "extensions_tests.rs"]
mod extensions_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use tests::register_bound_session;
