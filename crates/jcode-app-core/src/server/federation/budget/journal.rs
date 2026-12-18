use anyhow::{Context, Result, ensure};
use jcode_federation_types::{
    DaemonId, OpId,
    budget::{BudgetOperation, Credit, CreditId, Envelope, SeatId, UsageCheckpoint},
};
use rusqlite::{Connection, OptionalExtension, params};

use super::amount::CheckedAmount;
use super::{
    outbox,
    store::{self, Store},
};

struct Binding {
    seat: SeatId,
    root: DaemonId,
    pending: Option<OpId>,
    denied: Option<String>,
}

type BindingRow = (String, String, Option<String>, Option<String>);

fn binding(db: &Connection, query: &str, value: &str) -> Result<Option<Binding>> {
    let row: Option<BindingRow> = db
        .query_row(query, [value], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?;
    row.map(|(seat, root, pending, denied)| {
        Ok(Binding {
            seat: SeatId(seat.parse()?),
            root: root.parse()?,
            pending: pending.map(|id| id.parse()).transpose()?,
            denied,
        })
    })
    .transpose()
}

fn binding_for_session(db: &Connection, session: &str) -> Result<Option<Binding>> {
    binding(
        db,
        "SELECT seat,root,pending,denied FROM bindings WHERE session=?1",
        session,
    )
}

fn binding_for_seat(db: &Connection, seat: SeatId) -> Result<Binding> {
    binding(
        db,
        "SELECT seat,root,pending,denied FROM bindings WHERE seat=?1",
        &seat.0.to_string(),
    )?
    .context("seat is not pre-linked for budget credit")
}

/// The seat and coordinator daemon a local session is bound to, if any.
pub(super) fn session_binding(store: &Store, session: &str) -> Result<Option<(SeatId, DaemonId)>> {
    if !store.exists()? {
        return Ok(None);
    }
    Ok(binding_for_session(&store.connect()?, session)?.map(|b| (b.seat, b.root)))
}

pub(super) fn is_bound(store: &Store, session: &str) -> Result<bool> {
    if !store.exists()? {
        return Ok(false);
    }
    Ok(binding_for_session(&store.connect()?, session)?.is_some())
}

pub(super) fn accept(
    db: &Connection,
    root: DaemonId,
    credit: Credit,
    request: Option<OpId>,
    home: &std::path::Path,
) -> Result<()> {
    let binding = binding_for_seat(db, credit.seat)?;
    ensure!(
        binding.root == root,
        "peer is not the coordinator for this seat"
    );
    ensure!(
        credit.amount != Envelope::ZERO,
        "cannot install empty credit"
    );
    ensure!(
        request.is_none() || request == binding.pending,
        "credit does not match the pending extension"
    );
    if request.is_some() {
        let session: String = db.query_row(
            "SELECT session FROM bindings WHERE seat=?1",
            [credit.seat.0.to_string()],
            |row| row.get(0),
        )?;
        ensure!(
            !crate::server::harness_listener::federation::spawn::hosted_seat_stopped(
                home, &session
            ),
            "the seat stopped before the extension credit arrived"
        );
    }
    db.execute(
        "INSERT INTO credits(id,seat,amount,usage) VALUES(?1,?2,?3,?4)",
        params![
            credit.id.0.to_string(),
            credit.seat.0.to_string(),
            serde_json::to_string(&credit.amount)?,
            serde_json::to_string(&UsageCheckpoint::default())?,
        ],
    )?;
    if request.is_some() {
        db.execute(
            "UPDATE bindings SET pending=NULL,denied=NULL WHERE seat=?1",
            [credit.seat.0.to_string()],
        )?;
    }
    Ok(())
}

pub(super) fn deny(
    db: &Connection,
    root: DaemonId,
    seat: SeatId,
    request: OpId,
    reason: &str,
) -> Result<()> {
    let binding = binding_for_seat(db, seat)?;
    ensure!(
        binding.root == root,
        "peer is not the coordinator for this seat"
    );
    ensure!(
        binding.pending.is_none() || binding.pending == Some(request),
        "denial does not match the pending extension"
    );
    super::extensions::mark_denied_from_peer(db, seat, request, reason)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct DebitId(i64);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Admission {
    Unbound,
    Parked,
    Denied(String),
    Debited(DebitId),
}

#[cfg(test)]
pub(super) fn admit(store: &Store, session: &str, amount: Envelope) -> Result<Admission> {
    let mut waiting = None;
    admit_waiting(store, session, amount, &mut waiting)
}

pub(super) fn admit_effect(
    store: &Store,
    session: &str,
    amount: Envelope,
    waiting: &mut Option<OpId>,
) -> Result<Admission> {
    admit_waiting(store, session, amount, waiting)
}

fn admit_waiting(
    store: &Store,
    session: &str,
    amount: Envelope,
    waiting: &mut Option<OpId>,
) -> Result<Admission> {
    ensure!(amount != Envelope::ZERO, "cannot journal an empty debit");
    let mut db = store.connect()?;
    if binding_for_session(&db, session)?.is_none() {
        return Ok(Admission::Unbound);
    }
    store::immediate(&mut db, |db| {
        let Some(binding) = binding_for_session(db, session)? else {
            return Ok(Admission::Unbound);
        };
        let mut credits = db.prepare(
            "SELECT id,amount,usage FROM credits WHERE seat=?1 AND NOT sealed ORDER BY rowid",
        )?;
        let mut rows = credits.query([binding.seat.0.to_string()])?;
        while let Some(row) = rows.next()? {
            let id = CreditId(row.get::<_, String>(0)?.parse()?);
            let total: Envelope = serde_json::from_str(&row.get::<_, String>(1)?)?;
            let mut usage: UsageCheckpoint = serde_json::from_str(&row.get::<_, String>(2)?)?;
            let Some(next) = usage
                .debited
                .checked_add(amount)
                .filter(|next| total.contains(*next))
            else {
                continue;
            };
            usage.debited = next;
            let debit = db.query_row(
                "INSERT INTO debits(credit,amount) VALUES(?1,?2) RETURNING id",
                params![id.0.to_string(), serde_json::to_string(&amount)?],
                |r| r.get(0),
            )?;
            save_usage(db, binding.root, id, usage, false)?;
            return Ok(Admission::Debited(DebitId(debit)));
        }
        let seat = binding.seat;
        if let Some(request) = *waiting
            && let Some(reason) = super::extensions::denial_reason(db, seat, request)?
        {
            return Ok(Admission::Denied(reason));
        }
        if binding.pending.is_none() {
            if let Some(reason) = binding.denied {
                return Ok(Admission::Denied(reason));
            }
            let op = outbox::fresh_id();
            let meter = super::extensions::hosted_meter_snapshot(db, seat, session)?;
            *waiting = Some(op);
            db.execute(
                "UPDATE bindings SET pending=?2,denied=NULL WHERE seat=?1",
                params![seat.0.to_string(), op.to_string()],
            )?;
            outbox::enqueue(
                db,
                &format!("request:{op}"),
                binding.root,
                op,
                BudgetOperation::RequestBudget {
                    seat,
                    amount,
                    meter: Some(meter),
                },
            )?;
            super::extensions::record_auto_park(
                db,
                store.home(),
                seat,
                session,
                op,
                amount,
                &meter,
            )?;
            super::extensions::set_runtime_paused(session, true);
        } else if *waiting != binding.pending {
            *waiting = binding.pending;
        }
        Ok(Admission::Parked)
    })
}

pub(super) fn finish(db: &Connection, id: DebitId, settled: bool) -> Result<()> {
    let row: Option<(String, String)> = db
        .query_row(
            "UPDATE debits SET outcome=?2 WHERE id=?1 AND outcome IS NULL RETURNING credit,amount",
            params![id.0, if settled { "settled" } else { "unknown" }],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((credit, amount)) = row {
        let id = CreditId(credit.parse()?);
        let (root, mut usage) = load_usage(db, id)?;
        let amount = serde_json::from_str(&amount)?;
        let counter = if settled {
            &mut usage.settled
        } else {
            &mut usage.unknown
        };
        *counter = counter
            .checked_add(amount)
            .context("debit counter overflow")?;
        save_usage(db, root, id, usage, false)?;
    }
    Ok(())
}

pub(super) fn recover(store: &Store) -> Result<()> {
    if !store.exists()? {
        return Ok(());
    }
    store.commit(|db| {
        let ids = db
            .prepare("SELECT id FROM debits WHERE outcome IS NULL")?
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in ids {
            finish(db, DebitId(id), false)?;
        }
        Ok(())
    })
}

#[cfg(any(debug_assertions, test))]
pub(super) fn seal(db: &Connection, credit: CreditId) -> Result<()> {
    let (root, usage) = load_usage(db, credit)?;
    ensure!(
        super::amount::in_flight(usage) == Some(Envelope::ZERO),
        "credit still has active debits"
    );
    save_usage(db, root, credit, usage, true)
}

fn load_usage(db: &Connection, credit: CreditId) -> Result<(DaemonId, UsageCheckpoint)> {
    let (root, usage): (String, String) = db.query_row(
        "SELECT bindings.root, credits.usage FROM credits JOIN bindings USING(seat) WHERE id=?1",
        [credit.0.to_string()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((root.parse()?, serde_json::from_str(&usage)?))
}

fn save_usage(
    db: &Connection,
    root: DaemonId,
    credit: CreditId,
    mut usage: UsageCheckpoint,
    seal: bool,
) -> Result<()> {
    usage.sequence = usage
        .sequence
        .checked_add(1)
        .context("checkpoint sequence overflow")?;
    ensure!(
        db.execute(
            "UPDATE credits SET usage=?2,sealed=?3 WHERE id=?1 AND NOT sealed",
            params![credit.0.to_string(), serde_json::to_string(&usage)?, seal]
        )? == 1,
        "credit already sealed"
    );
    let action = if seal {
        BudgetOperation::SealCredit { credit, usage }
    } else {
        BudgetOperation::UsageCheckpoint { credit, usage }
    };
    outbox::enqueue(
        db,
        &format!("usage:{}", credit.0),
        root,
        outbox::fresh_id(),
        action,
    )
}
