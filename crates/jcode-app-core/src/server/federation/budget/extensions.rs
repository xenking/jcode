//! Cross-daemon budget extension requests.
//!
//! W stores a hosted worker's request in its own budget database and sends one
//! `ExtensionRequest` operation through the budget outbox until R returns a
//! receipt. R records the request in the same transaction as the budget tree's
//! pending extension, announces it to the coordinator with the local
//! `BudgetWake::BudgetRequest` item, and answers with a `Credit` or an
//! `ExtensionDenied` operation through the same outbox.

use std::{collections::HashSet, path::Path, time::Duration};

use anyhow::{Result, ensure};
use jcode_federation_types::{
    Command, DaemonId, OpId, Operation,
    budget::{BudgetOperation, Credit, CreditId, Envelope, MeterSnapshot, SeatId},
};
use jcode_session_types::budget::{
    BudgetDecision, BudgetDelta, BudgetMeter, BudgetRequest, BudgetWake,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    outbox,
    store::{self, Store},
};

pub(super) const REQUEST_GUIDANCE: &str = "Weigh progress so far, the work remaining, and the amount requested. Resolve with swarm grant_budget and an amount, or deny_budget and a reason. Use to_session and request_id from this request. Keep the worker's existing session.";
pub(super) const DECISION_GUIDANCE: &str = "Continue the same task if granted. If denied, wrap up and report what is done and what remains.";
const AUTO_PARK_REASON: &str = "Worker reached its budget limit on a paid effect.";
const AUTO_PARK_REMAINING: &str = "Continue the blocked work after the extension.";

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct StoredMeter {
    usage: BudgetDelta,
    request_limit: Option<u32>,
    tool_call_limit: Option<u64>,
    runtime_secs_limit: Option<u64>,
}

impl From<&BudgetMeter> for StoredMeter {
    fn from(meter: &BudgetMeter) -> Self {
        Self {
            usage: meter.usage,
            request_limit: meter.request_limit,
            tool_call_limit: meter.tool_call_limit,
            runtime_secs_limit: meter.runtime_secs_limit,
        }
    }
}

impl From<StoredMeter> for BudgetMeter {
    fn from(meter: StoredMeter) -> Self {
        Self {
            usage: meter.usage,
            request_limit: meter.request_limit,
            tool_call_limit: meter.tool_call_limit,
            runtime_secs_limit: meter.runtime_secs_limit,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct StoredRequest {
    pub seat: SeatId,
    pub request_id: OpId,
    pub worker: String,
    pub coordinator: String,
    pub session: String,
    pub extra: BudgetDelta,
    pub reason: String,
    pub remaining_work: String,
    pub meter: BudgetMeter,
    pub status: String,
    pub outcome: Option<BudgetDecision>,
    pub credit_id: Option<String>,
    pub applied: bool,
    pub wake_delivered: bool,
}

impl StoredRequest {
    pub(super) fn budget_request(&self) -> BudgetRequest {
        BudgetRequest {
            id: self.request_id.to_string(),
            worker: self.worker.clone(),
            coordinator: self.coordinator.clone(),
            extra: self.extra,
            reason: self.reason.clone(),
            remaining_work: self.remaining_work.clone(),
        }
    }
}

pub(super) fn envelope_from_delta(extra: BudgetDelta) -> Envelope {
    Envelope {
        requests: u64::from(extra.requests),
        tool_calls: extra.tool_calls,
        runtime_quanta: extra.runtime_secs,
        currency_micros: 0,
    }
}

pub(super) fn delta_from_envelope(amount: Envelope) -> BudgetDelta {
    BudgetDelta {
        requests: u32::try_from(amount.requests).unwrap_or(u32::MAX),
        tool_calls: amount.tool_calls,
        runtime_secs: amount.runtime_quanta,
    }
}

fn validate_extra(extra: BudgetDelta, reason: &str, remaining_work: &str) -> Result<()> {
    ensure!(
        extra != BudgetDelta::default() && extra.fits(BudgetDelta::MAX_EXTENSION),
        "extension must be positive and at most {} calls / {} seconds / {} provider requests",
        BudgetDelta::MAX_EXTENSION.tool_calls,
        BudgetDelta::MAX_EXTENSION.runtime_secs,
        BudgetDelta::MAX_EXTENSION.requests,
    );
    ensure!(
        [reason, remaining_work]
            .into_iter()
            .all(|text| !text.trim().is_empty() && text.len() <= 2000),
        "reason and remaining_work each require 1 to 2000 bytes"
    );
    Ok(())
}

fn parse_row(row: &rusqlite::Row<'_>) -> Result<StoredRequest> {
    let seat: String = row.get(0)?;
    let request_id: String = row.get(1)?;
    let extra: String = row.get(6)?;
    let meter: Option<String> = row.get(9)?;
    let outcome: Option<String> = row.get(11)?;
    Ok(StoredRequest {
        seat: SeatId(seat.parse()?),
        request_id: request_id.parse()?,
        worker: row.get(3)?,
        coordinator: row.get(4)?,
        session: row.get(5)?,
        extra: serde_json::from_str(&extra)?,
        reason: row.get(7)?,
        remaining_work: row.get(8)?,
        meter: match meter {
            Some(text) => serde_json::from_str::<StoredMeter>(&text)?.into(),
            None => StoredMeter::default().into(),
        },
        status: row.get(10)?,
        outcome: outcome
            .map(|text| serde_json::from_str(&text))
            .transpose()?,
        credit_id: row.get(12)?,
        applied: row.get(13)?,
        wake_delivered: row.get(14)?,
    })
}

fn mapped_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredRequest> {
    parse_row(row).map_err(|error| {
        rusqlite::Error::InvalidColumnType(0, error.to_string(), rusqlite::types::Type::Text)
    })
}

const COLUMNS: &str = "seat,request_id,role,worker,coordinator,session,extra,reason,remaining_work,meter,status,outcome,credit_id,applied,wake_delivered";

#[allow(clippy::too_many_arguments)]
pub(super) fn insert_request(
    db: &Connection,
    seat: SeatId,
    request_id: OpId,
    role: &str,
    worker: &str,
    coordinator: &str,
    session: &str,
    extra: BudgetDelta,
    reason: &str,
    remaining_work: &str,
    meter: &BudgetMeter,
) -> Result<()> {
    let existing: Option<String> = db
        .query_row(
            "SELECT request_id FROM extension_requests WHERE seat=?1 AND status='pending'",
            [seat.0.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(existing) = existing {
        ensure!(
            existing == request_id.to_string(),
            "extension already pending"
        );
        return Ok(());
    }
    db.execute(
        "INSERT INTO extension_requests(seat,request_id,role,worker,coordinator,session,extra,reason,remaining_work,meter,status) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'pending')",
        params![
            seat.0.to_string(),
            request_id.to_string(),
            role,
            worker,
            coordinator,
            session,
            serde_json::to_string(&extra)?,
            reason,
            remaining_work,
        serde_json::to_string(&StoredMeter::from(meter))?,
        ],
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn insert_new(
    db: &Connection,
    seat: SeatId,
    request_id: OpId,
    role: &str,
    worker: &str,
    coordinator: &str,
    session: &str,
    extra: BudgetDelta,
    reason: &str,
    remaining_work: &str,
    meter: &BudgetMeter,
) -> Result<()> {
    db.execute(
        "INSERT INTO extension_requests(seat,request_id,role,worker,coordinator,session,extra,reason,remaining_work,meter,status) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'pending')",
        params![
            seat.0.to_string(),
            request_id.to_string(),
            role,
            worker,
            coordinator,
            session,
            serde_json::to_string(&extra)?,
            reason,
            remaining_work,
            serde_json::to_string(&StoredMeter::from(meter))?,
        ],
    )?;
    Ok(())
}

pub(super) fn by_seat(db: &Connection, seat: SeatId, role: &str) -> Result<Option<StoredRequest>> {
    Ok(db
        .query_row(
            &format!("SELECT {COLUMNS} FROM extension_requests WHERE seat=?1 AND role=?2 AND status='pending'"),
            params![seat.0.to_string(), role],
            mapped_row,
        )
        .optional()?)
}

/// Find a coordinator-side pending request by the address the coordinator sees.
#[cfg(test)]
pub(super) fn coordinator_pending(
    db: &Connection,
    worker: &str,
    coordinator: &str,
) -> Result<Option<StoredRequest>> {
    Ok(db.query_row(
        &format!("SELECT {COLUMNS} FROM extension_requests WHERE role='coordinator' AND worker=?1 AND coordinator=?2 AND status='pending'"),
        params![worker, coordinator],
        mapped_row,
    )
    .optional()?)
}

fn pending_by_request_id(
    db: &Connection,
    worker: &str,
    request_id: &str,
) -> Result<Option<StoredRequest>> {
    Ok(db
        .query_row(
            &format!("SELECT {COLUMNS} FROM extension_requests WHERE role='coordinator' AND worker=?1 AND request_id=?2 AND status='pending'"),
            params![worker, request_id],
            mapped_row,
        )
        .optional()?)
}

pub(super) fn list_pending(home: &Path, role: &str) -> Result<Vec<StoredRequest>> {
    let store = Store::new(home);
    if !store.exists()? {
        return Ok(Vec::new());
    }
    store.ensure_extensions()?;
    let db = store.connect()?;
    let mut query = db.prepare(&format!(
        "SELECT {COLUMNS} FROM extension_requests WHERE role=?1 AND status='pending' ORDER BY rowid"
    ))?;
    let rows = query.query_map([role], mapped_row)?;
    let mut out = Vec::new();
    for value in rows {
        out.push(value?);
    }
    Ok(out)
}

pub(super) fn mark_resolved(
    db: &Connection,
    seat: SeatId,
    request: OpId,
    decision: &BudgetDecision,
    credit_id: Option<&str>,
) -> Result<()> {
    let status = match decision {
        BudgetDecision::Grant { .. } => "granted",
        BudgetDecision::Deny { .. } => "denied",
    };
    let updated = db.execute(
        "UPDATE extension_requests SET status=?3, outcome=?4, credit_id=?5, applied=0, wake_delivered=0 WHERE seat=?1 AND request_id=?2 AND status='pending'",
        params![
            seat.0.to_string(),
            request.to_string(),
            status,
            serde_json::to_string(decision)?,
            credit_id,
        ],
    )?;
    if updated == 0 {
        ensure!(false, "no pending extension request");
    }
    Ok(())
}

pub(super) fn mark_granted_from_credit(
    db: &Connection,
    credit: Credit,
    request: OpId,
) -> Result<()> {
    let decision = BudgetDecision::Grant {
        extra: delta_from_envelope(credit.amount),
    };
    db.execute(
        "UPDATE extension_requests SET status='granted', outcome=?3, credit_id=?4, applied=0, wake_delivered=0 WHERE seat=?1 AND request_id=?2 AND role='worker' AND status='pending'",
        params![
            credit.seat.0.to_string(),
            request.to_string(),
            serde_json::to_string(&decision)?,
            credit.id.0.to_string(),
        ],
    )?;
    Ok(())
}

pub(super) fn mark_denied_from_peer(
    db: &Connection,
    seat: SeatId,
    request: OpId,
    reason: &str,
) -> Result<()> {
    let decision = BudgetDecision::Deny {
        reason: reason.to_owned(),
    };
    let updated = db.execute(
        "UPDATE extension_requests SET status='denied', outcome=?3, applied=0, wake_delivered=0 WHERE seat=?1 AND request_id=?2 AND role='worker' AND status='pending'",
        params![
            seat.0.to_string(),
            request.to_string(),
            serde_json::to_string(&decision)?,
        ],
    )?;
    ensure!(updated == 1, "no pending extension request");
    db.execute(
        "UPDATE bindings SET pending=NULL,denied=?2 WHERE seat=?1",
        params![seat.0.to_string(), reason],
    )?;
    Ok(())
}

/// Record the request a hosted worker just made and enqueue one operation for
/// R. A second call while the first is pending returns the same request.
#[allow(clippy::too_many_arguments)]
pub(crate) fn submit_worker_request(
    home: &Path,
    seat: SeatId,
    session: &str,
    worker: &str,
    coordinator: &str,
    root: DaemonId,
    extra: BudgetDelta,
    reason: String,
    remaining_work: String,
) -> Result<BudgetRequest> {
    validate_extra(extra, &reason, &remaining_work)?;
    let store = Store::new(home);
    if !store.exists()? {
        store.initialize()?;
    }
    store.ensure_extensions()?;
    store
        .commit(|db| {
            if let Some(existing) = by_seat(db, seat, "worker")?
                && existing.status == "pending"
            {
                return Ok(existing.budget_request());
            }
            let request_id = outbox::fresh_id();
            let snapshot = hosted_meter_snapshot(db, seat, session)?;
            let meter = meter_from_snapshot(snapshot);
            insert_new(
                db,
                seat,
                request_id,
                "worker",
                worker,
                coordinator,
                session,
                extra,
                &reason,
                &remaining_work,
                &meter,
            )?;
            db.execute(
                "UPDATE bindings SET pending=?2 WHERE seat=?1",
                params![seat.0.to_string(), request_id.to_string()],
            )?;
            outbox::enqueue(
                db,
                &format!("extension-request:{}", request_id),
                root,
                request_id,
                BudgetOperation::ExtensionRequest {
                    seat,
                    extra: envelope_from_delta(extra),
                    reason: reason.clone(),
                    remaining_work: remaining_work.clone(),
                    meter: Some(snapshot),
                },
            )?;
            Ok(BudgetRequest {
                id: request_id.to_string(),
                worker: worker.to_owned(),
                coordinator: coordinator.to_owned(),
                extra,
                reason,
                remaining_work,
            })
        })
        .inspect(|_| set_runtime_paused(session, true))
}

/// Record W's automatic park request so the coordinator can see and answer it
/// through the same per-seat request row.
pub(super) fn record_auto_park(
    db: &Connection,
    home: &Path,
    seat: SeatId,
    session: &str,
    request_id: OpId,
    amount: Envelope,
    snapshot: &MeterSnapshot,
) -> Result<()> {
    let Some(hosted) =
        crate::server::harness_listener::federation::spawn::hosted_budget_seat(home, session)
    else {
        return Ok(());
    };
    if hosted.address.is_empty() {
        return Ok(());
    }
    let meter = meter_from_snapshot(*snapshot);
    insert_new(
        db,
        seat,
        request_id,
        "worker",
        &hosted.address,
        hosted.coordinator.as_str(),
        session,
        delta_from_envelope(amount),
        AUTO_PARK_REASON,
        AUTO_PARK_REMAINING,
        &meter,
    )
}

pub(super) fn denial_reason(
    db: &Connection,
    seat: SeatId,
    request: OpId,
) -> Result<Option<String>> {
    let outcome: Option<String> = db
        .query_row(
            "SELECT outcome FROM extension_requests WHERE seat=?1 AND request_id=?2 AND role='worker' AND status='denied'",
            params![seat.0.to_string(), request.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(outcome) = outcome else {
        return Ok(None);
    };
    let decision: BudgetDecision = serde_json::from_str(&outcome)?;
    match decision {
        BudgetDecision::Deny { reason } => Ok(Some(reason)),
        BudgetDecision::Grant { .. } => Ok(None),
    }
}

pub(super) fn handle_rejected_command(
    db: &Connection,
    op: OpId,
    reason: &str,
) -> Result<Option<CreditId>> {
    let body: Option<String> = db
        .query_row(
            "SELECT body FROM outbox WHERE op=?1",
            [op.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(body) = body else {
        return Ok(None);
    };
    let command: Command = serde_json::from_str(&body)?;
    match command.body {
        Operation::Budget(BudgetOperation::Credit {
            credit,
            request: Some(request),
        }) => {
            refund_rejected_credit(db, credit, request, reason)?;
            Ok(Some(credit.id))
        }
        Operation::Budget(BudgetOperation::ExtensionRequest { seat, .. }) => {
            let denial_reason = format!("the coordinator's daemon cannot extend budgets: {reason}");
            let decision = BudgetDecision::Deny {
                reason: denial_reason.clone(),
            };
            db.execute(
                "UPDATE extension_requests SET status='denied', outcome=?3, applied=0, wake_delivered=0 WHERE seat=?1 AND request_id=?2 AND role='worker' AND status='pending'",
                params![
                    seat.0.to_string(),
                    op.to_string(),
                    serde_json::to_string(&decision)?,
                ],
            )?;
            db.execute(
                "UPDATE bindings SET pending=NULL,denied=?3 WHERE seat=?1 AND pending=?2",
                params![seat.0.to_string(), op.to_string(), denial_reason],
            )?;
            Ok(None)
        }
        _ => Ok(None),
    }
}

fn refund_rejected_credit(
    db: &Connection,
    credit: Credit,
    request: OpId,
    reason: &str,
) -> Result<()> {
    let mut tree = store::tree(db)?;
    tree.seal_unused(credit.id)?;
    let executor = tree.executor(credit.seat)?;
    let stop_reason =
        format!("the host refused the extension credit because the seat stopped: {reason}");
    let decision = BudgetDecision::Deny {
        reason: stop_reason.clone(),
    };
    db.execute(
        "UPDATE extension_requests SET status='denied', outcome=?3, credit_id=NULL, applied=0, wake_delivered=0 WHERE seat=?1 AND request_id=?2 AND role='coordinator'",
        params![
            credit.seat.0.to_string(),
            request.to_string(),
            serde_json::to_string(&decision)?,
        ],
    )?;
    outbox::enqueue(
        db,
        &format!("extension-denied:{request}"),
        executor,
        outbox::fresh_id(),
        BudgetOperation::ExtensionDenied {
            seat: credit.seat,
            request,
            reason: stop_reason,
        },
    )?;
    store::save_tree(db, &tree)
}

pub(super) fn hosted_meter_snapshot(
    db: &Connection,
    seat: SeatId,
    session: &str,
) -> Result<MeterSnapshot> {
    let mut query = db.prepare("SELECT amount,usage FROM credits WHERE seat=?1 ORDER BY rowid")?;
    let rows = query.query_map([seat.0.to_string()], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let (mut limit_requests, mut limit_tool_calls) = (0u64, 0u64);
    let (mut used_requests, mut used_tool_calls) = (0u64, 0u64);
    for row in rows {
        let (amount, usage) = row?;
        let amount: Envelope = serde_json::from_str(&amount)?;
        let usage: jcode_federation_types::budget::UsageCheckpoint = serde_json::from_str(&usage)?;
        limit_requests = limit_requests.saturating_add(amount.requests);
        limit_tool_calls = limit_tool_calls.saturating_add(amount.tool_calls);
        used_requests = used_requests.saturating_add(usage.debited.requests);
        used_tool_calls = used_tool_calls.saturating_add(usage.debited.tool_calls);
    }
    let runtime = session_meter(session);
    Ok(MeterSnapshot {
        usage_requests: used_requests,
        usage_tool_calls: used_tool_calls,
        usage_runtime_quanta: runtime.usage.runtime_secs,
        limit_requests: Some(limit_requests),
        limit_tool_calls: Some(limit_tool_calls),
        limit_runtime_quanta: runtime.runtime_secs_limit,
    })
}

pub(super) fn meter_from_snapshot(snapshot: MeterSnapshot) -> BudgetMeter {
    BudgetMeter {
        usage: BudgetDelta {
            requests: u32::try_from(snapshot.usage_requests).unwrap_or(u32::MAX),
            tool_calls: snapshot.usage_tool_calls,
            runtime_secs: snapshot.usage_runtime_quanta,
        },
        request_limit: snapshot
            .limit_requests
            .map(|limit| u32::try_from(limit).unwrap_or(u32::MAX)),
        tool_call_limit: snapshot.limit_tool_calls,
        runtime_secs_limit: snapshot.limit_runtime_quanta,
    }
}

pub(super) fn auto_park_reason() -> (&'static str, &'static str) {
    (AUTO_PARK_REASON, AUTO_PARK_REMAINING)
}

pub(super) fn request_wake_content(request: &BudgetRequest, meter: &BudgetMeter) -> Result<String> {
    let payload = BudgetWake::BudgetRequest {
        request,
        meter: *meter,
    };
    Ok(format!(
        "{}\n{REQUEST_GUIDANCE}",
        serde_json::to_string(&payload)?
    ))
}

fn session_meter(session: &str) -> BudgetMeter {
    match jcode_base::worker_budget::worker_budget_meter(session) {
        Ok(Some(meter)) => meter,
        Ok(None) => StoredMeter::default().into(),
        Err(error) => {
            crate::logging::warn(&format!("federation budget meter read: {error:#}"));
            StoredMeter::default().into()
        }
    }
}

pub(super) fn decision_wake_content(
    request: &BudgetRequest,
    outcome: &BudgetDecision,
) -> Result<String> {
    let payload = BudgetWake::BudgetDecision { request, outcome };
    Ok(format!(
        "{}\n{DECISION_GUIDANCE}",
        serde_json::to_string(&payload)?
    ))
}

/// Resolve a coordinator decision for a hosted worker's request. Returns None
/// when the target is not a pending remote request, so the local path runs.
pub(crate) fn decide_remote(
    home: &Path,
    worker: &str,
    coordinator: &str,
    request_id: &str,
    decision: &BudgetDecision,
) -> Result<Option<Value>> {
    let store = Store::new(home);
    if !store.exists()? {
        return Ok(None);
    }
    store.ensure_extensions()?;
    let db = store.connect()?;
    let Some(pending) = pending_by_request_id(&db, worker, request_id)? else {
        return Ok(None);
    };
    if pending.coordinator != coordinator {
        anyhow::bail!(
            "only the seat's coordinator session {} can answer budget request {request_id}",
            pending.coordinator
        );
    }
    match decision {
        BudgetDecision::Grant { extra } => {
            ensure!(
                *extra != BudgetDelta::default(),
                "grant must be positive and within the requested extension"
            );
            if let Some(stop) =
                crate::server::harness_listener::federation::spawn::coordinator_seat_stop_reason(
                    home,
                    pending.seat,
                )
            {
                refuse_stopped_grant(home, pending.seat, pending.request_id, stop)?;
                anyhow::bail!(
                    "cannot grant budget to {}: {stop}; the pending request was cleared",
                    pending.worker
                );
            }
            grant_request(
                home,
                &pending.coordinator,
                pending.seat,
                pending.request_id,
                *extra,
            )?;
        }
        BudgetDecision::Deny { reason } => {
            ensure!(
                !reason.trim().is_empty() && reason.len() <= 2000,
                "denial reason requires 1 to 2000 bytes"
            );
            deny_request(home, pending.seat, pending.request_id, reason)?;
        }
    }
    Ok(Some(json!({
        "request_id": pending.request_id.to_string(),
        "worker": pending.worker,
        "outcome": decision,
        "wake_delivered": true,
    })))
}

fn refuse_stopped_grant(home: &Path, seat: SeatId, request: OpId, stop: &str) -> Result<()> {
    let store = Store::new(home);
    let reason = format!("grant refused: {stop}; the budget extension is refused");
    store.commit(|db| {
        let mut tree = store::tree(db)?;
        tree.deny(seat, request)?;
        let executor = tree.executor(seat)?;
        db.execute(
            "DELETE FROM extension_requests WHERE seat=?1 AND request_id=?2 AND role='coordinator'",
            params![seat.0.to_string(), request.to_string()],
        )?;
        outbox::enqueue(
            db,
            &format!("extension-denied:{request}"),
            executor,
            outbox::fresh_id(),
            BudgetOperation::ExtensionDenied {
                seat,
                request,
                reason: reason.clone(),
            },
        )?;
        store::save_tree(db, &tree)?;
        Ok(())
    })
}

pub(super) fn grant_request(
    home: &Path,
    coordinator: &str,
    seat: SeatId,
    request: OpId,
    extra: BudgetDelta,
) -> Result<Credit> {
    let store = Store::new(home);
    let _lock = super::NativeChargeLock::acquire(home)?;
    let credit_id = CreditId(outbox::fresh_id());
    let amount = envelope_from_delta(extra);
    let coordinator_envelope =
        crate::server::harness_listener::federation::spawn::coordinator_envelope_for_seat(
            home, seat,
        );
    let native = jcode_base::worker_budget::charge_remote_grant(
        coordinator,
        &credit_id.0.to_string(),
        extra,
    )?;
    let charged = matches!(native, jcode_base::worker_budget::RemoteCharge::Charged);
    let result = store.commit(|db| {
        let mut tree = store::tree(db)?;
        if let Some(envelope) = coordinator_envelope {
            tree.refresh_parent_cap(seat, envelope)?;
        }
        let credit = tree.grant_pending(credit_id, seat, request, amount)?;
        let executor = tree.executor(seat)?;
        let decision = BudgetDecision::Grant { extra };
        mark_resolved(db, seat, request, &decision, Some(&credit_id.0.to_string()))?;
        outbox::enqueue(
            db,
            &format!("extension-credit:{}", credit_id.0),
            executor,
            credit_id.0,
            BudgetOperation::Credit {
                credit,
                request: Some(request),
            },
        )?;
        store::save_tree(db, &tree)?;
        Ok(credit)
    });
    if result.is_err() && charged {
        super::rollback_native_charge(&credit_id.0.to_string());
    }
    result
}

pub(super) fn deny_request(home: &Path, seat: SeatId, request: OpId, reason: &str) -> Result<()> {
    let store = Store::new(home);
    store.commit(|db| {
        let mut tree = store::tree(db)?;
        tree.deny(seat, request)?;
        let executor = tree.executor(seat)?;
        let decision = BudgetDecision::Deny {
            reason: reason.to_owned(),
        };
        mark_resolved(db, seat, request, &decision, None)?;
        outbox::enqueue(
            db,
            &format!("extension-denied:{request}"),
            executor,
            outbox::fresh_id(),
            BudgetOperation::ExtensionDenied {
                seat,
                request,
                reason: reason.to_owned(),
            },
        )?;
        store::save_tree(db, &tree)?;
        Ok(())
    })
}

/// Start the two background loops: R announces pending requests to its
/// coordinator, W applies resolved answers to its worker and wakes it.
pub(crate) fn start_loops(home: &Path, handles: crate::server::ServerHandles) {
    let coordinator_home = home.to_path_buf();
    let coordinator_handles = handles.clone();
    tokio::spawn(async move {
        let mut announced = HashSet::new();
        loop {
            match list_pending(&coordinator_home, "coordinator") {
                Ok(rows) => {
                    for row in &rows {
                        let key = (row.seat, row.request_id);
                        if announced.contains(&key) {
                            continue;
                        }
                        let request = row.budget_request();
                        let content = match request_wake_content(&request, &row.meter) {
                            Ok(content) => content,
                            Err(error) => {
                                crate::logging::warn(&format!(
                                    "federation budget wake payload: {error:#}"
                                ));
                                continue;
                            }
                        };
                        if crate::server::comm_session::worker_budget_control::wake_budget_target(
                            &coordinator_handles,
                            row.session.as_str(),
                            content,
                            &request.id,
                            true,
                            false,
                        )
                        .await
                        {
                            announced.insert(key);
                        }
                    }
                    announced
                        .retain(|key| rows.iter().any(|row| (row.seat, row.request_id) == *key));
                }
                Err(error) => {
                    crate::logging::warn(&format!("federation budget pending read: {error:#}"));
                }
            }
            reconcile_worker(&coordinator_home, &coordinator_handles).await;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    });
}

async fn reconcile_worker(home: &Path, handles: &crate::server::ServerHandles) {
    let store = Store::new(home);
    if !store.exists().unwrap_or(false) || store.ensure_extensions().is_err() {
        return;
    }
    let rows = match resolved_worker_rows(&store) {
        Ok(rows) => rows,
        Err(error) => {
            crate::logging::warn(&format!("federation budget answer read: {error:#}"));
            return;
        }
    };
    for row in rows {
        if row.status == "granted"
            && !row.applied
            && let Some(credit_id) = row.credit_id.clone()
        {
            let secs = match &row.outcome {
                Some(BudgetDecision::Grant { extra }) => extra.runtime_secs,
                _ => 0,
            };
            match jcode_base::worker_budget::apply_runtime_extension_once(
                &row.session,
                &credit_id,
                secs,
            ) {
                Ok(_) => mark_flag(&store, row.seat, row.request_id, "applied"),
                Err(error) => crate::logging::warn(&format!(
                    "federation budget runtime grant apply: {error:#}"
                )),
            }
            refresh_runtime_pause(home, &row.session);
        }
        if row.status == "denied" && !row.applied {
            refresh_runtime_pause(home, &row.session);
            mark_flag(&store, row.seat, row.request_id, "applied");
        }
        if !row.wake_delivered
            && let Some(outcome) = &row.outcome
        {
            ensure_hosted_member(home, handles, &row.session).await;
            let request = row.budget_request();
            let content = match decision_wake_content(&request, outcome) {
                Ok(content) => content,
                Err(error) => {
                    crate::logging::warn(&format!("federation budget decision payload: {error:#}"));
                    continue;
                }
            };
            let delivered = crate::server::comm_session::worker_budget_control::wake_budget_target(
                handles,
                &row.session,
                content,
                &format!("{}-decision", request.id),
                false,
                true,
            )
            .await;
            let stopped = crate::turn_activity::session_is_stopped(&row.session)
                || crate::session::Session::load_startup_stub(&row.session).is_err();
            if delivered || stopped {
                mark_wake(&store, row.seat, row.request_id);
            }
        }
    }
}

/// A daemon restart loses the in-memory swarm member of a hosted worker. Put
/// it back before waking the worker so the turn's completion report reaches
/// R, and use an open event channel so revival can drive the session.
async fn ensure_hosted_member(home: &Path, handles: &crate::server::ServerHandles, session: &str) {
    let existing = {
        let members = handles.swarm_state.members.read().await;
        members
            .get(session)
            .map(|member| member.event_tx.is_closed())
    };
    if existing == Some(false) {
        return;
    }
    let Some(seat) =
        crate::server::harness_listener::federation::spawn::hosted_budget_seat(home, session)
    else {
        return;
    };
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move { while event_rx.recv().await.is_some() {} });
    if existing == Some(true) {
        let mut members = handles.swarm_state.members.write().await;
        if let Some(member) = members.get_mut(session) {
            member.event_tx = event_tx;
            return;
        }
    }
    let now = std::time::Instant::now();
    let swarm_id = crate::server::swarm_id_for_session(session);
    let friendly_name = seat
        .label
        .clone()
        .or_else(|| crate::id::extract_session_name(session).map(str::to_owned));
    let member = crate::server::SwarmMember {
        session_id: session.to_owned(),
        event_tx,
        event_txs: std::collections::HashMap::new(),
        working_dir: Some(std::path::PathBuf::from(&seat.workspace)),
        swarm_id: swarm_id.clone(),
        swarm_enabled: true,
        status: "ready".into(),
        detail: None,
        task_label: None,
        friendly_name,
        report_back_to_session_id: Some(seat.coordinator.to_string()),
        latest_completion_report: None,
        role: "agent".into(),
        joined_at: now,
        last_status_change: now,
        is_headless: true,
        output_tail: None,
        todo_progress: None,
        todo_items: Vec::new(),
        runtime: crate::protocol::SwarmMemberRuntime {
            isolation: jcode_session_types::WorkerIsolation::Shared,
            model: Some(seat.model.clone()),
            provider: Some(seat.route_provider.clone()),
            effort: seat.effort.clone(),
            elapsed_secs: Some(0),
            ..Default::default()
        },
    };
    handles
        .swarm_state
        .members
        .write()
        .await
        .insert(session.to_owned(), member);
    if let Some(swarm_id) = swarm_id {
        handles
            .swarm_state
            .swarms_by_id
            .write()
            .await
            .entry(swarm_id)
            .or_default()
            .insert(session.to_owned());
    }
}

fn resolved_worker_rows(store: &Store) -> Result<Vec<StoredRequest>> {
    let db = store.connect()?;
    let mut query = db.prepare(&format!(
        "SELECT {COLUMNS} FROM extension_requests WHERE role='worker' AND status IN ('granted','denied') AND (applied=0 OR wake_delivered=0)"
    ))?;
    let mapped = query.query_map([], mapped_row)?;
    let mut rows = Vec::new();
    for value in mapped {
        rows.push(value?);
    }
    Ok(rows)
}

fn mark_flag(store: &Store, seat: SeatId, request: OpId, column: &str) {
    let sql = format!("UPDATE extension_requests SET {column}=1 WHERE seat=?1 AND request_id=?2");
    if let Err(error) = store.commit(|db| {
        db.execute(&sql, params![seat.0.to_string(), request.to_string()])?;
        Ok(())
    }) {
        crate::logging::warn(&format!("federation budget {column} mark: {error:#}"));
    }
}

fn mark_wake(store: &Store, seat: SeatId, request: OpId) {
    mark_flag(store, seat, request, "wake_delivered");
}

/// Re-check W rows after a restart. Exposed for behavior tests without a live
/// server.
#[cfg(test)]
pub(crate) fn reconcile_for_test(home: &Path) {
    let store = Store::new(home);
    if !store.exists().unwrap_or(false) || store.ensure_extensions().is_err() {
        return;
    }
    let Ok(rows) = resolved_worker_rows(&store) else {
        return;
    };
    for row in rows {
        if row.status == "granted"
            && !row.applied
            && let Some(credit_id) = row.credit_id.clone()
        {
            let secs = match &row.outcome {
                Some(BudgetDecision::Grant { extra }) => extra.runtime_secs,
                _ => 0,
            };
            if jcode_base::worker_budget::apply_runtime_extension_once(
                &row.session,
                &credit_id,
                secs,
            )
            .is_ok()
            {
                mark_flag(&store, row.seat, row.request_id, "applied");
            }
            refresh_runtime_pause(home, &row.session);
        }
        if row.status == "denied" && !row.applied {
            refresh_runtime_pause(home, &row.session);
            mark_flag(&store, row.seat, row.request_id, "applied");
        }
    }
}

pub(super) fn set_runtime_paused(session: &str, paused: bool) {
    if let Err(error) = jcode_base::worker_budget::set_runtime_paused(session, paused) {
        crate::logging::warn(&format!("federation budget runtime pause: {error:#}"));
    }
}

fn refresh_runtime_pause(home: &Path, session: &str) {
    let store = Store::new(home);
    let pending = || -> Result<bool> {
        if !store.exists()? {
            return Ok(false);
        }
        store.ensure_extensions()?;
        let db = store.connect()?;
        let found: Option<i64> = db
            .query_row(
                "SELECT 1 FROM extension_requests WHERE role='worker' AND session=?1 AND status='pending' LIMIT 1",
                [session],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    };
    match pending() {
        Ok(pending) => set_runtime_paused(session, pending),
        Err(error) => {
            crate::logging::warn(&format!("federation budget pending check: {error:#}"));
            set_runtime_paused(session, false);
        }
    }
}

/// Re-announce helper for tests: the identical request item built for the
/// coordinator wake.
#[cfg(test)]
pub(super) fn pending_wake_for_test(home: &Path, seat: SeatId) -> Option<String> {
    let store = Store::new(home);
    if store.ensure_extensions().is_err() {
        return None;
    }
    let db = match store.connect() {
        Ok(db) => db,
        Err(_) => return None,
    };
    let row = match by_seat(&db, seat, "coordinator") {
        Ok(Some(row)) => row,
        _ => return None,
    };
    if row.status != "pending" {
        return None;
    }
    Some(
        match request_wake_content(&row.budget_request(), &row.meter) {
            Ok(content) => content,
            Err(_) => return None,
        },
    )
}
