//! Worker reports from a hosted seat, deduplicated by operation ID.

use super::store::{CoordinatorSeat, SeatBody, Store};
use jcode_federation_types::{
    DaemonId, OpId,
    spawn::{SpawnOutcome, SpawnReceipt, SpawnRefusal, SpawnRefusalKind, SpawnReply, WorkerReport},
};

/// Return the stored reply for an already-accepted report, if any.
pub(super) fn existing_reply(
    store: &Store,
    peer: DaemonId,
    op: OpId,
    payload: jcode_federation_types::Digest,
) -> Option<SpawnReply> {
    let existing = match store.receipt(peer, op) {
        Ok(existing) => existing?,
        Err(error) => {
            crate::logging::warn(&format!("federation spawn report receipt read: {error:#}"));
            return None;
        }
    };
    Some(if existing.payload == payload {
        SpawnReply::Receipt(existing)
    } else {
        SpawnReply::Refused(SpawnRefusal::new(
            SpawnRefusalKind::OpConflict,
            "this operation ID was used with a different payload",
        ))
    })
}

pub(super) fn load_seat(
    store: &Store,
    peer: DaemonId,
    report: &WorkerReport,
) -> Result<CoordinatorSeat, Box<SpawnReply>> {
    let seat = match store.load_seat_logged(report.attempt.seat, report.attempt.generation) {
        Some(SeatBody::Coordinator(seat)) => seat,
        _ => {
            return Err(Box::new(SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::NotVisible,
                "no such seat",
            ))));
        }
    };
    if seat.peer != peer {
        return Err(Box::new(SpawnReply::Refused(SpawnRefusal::new(
            SpawnRefusalKind::NotVisible,
            "this peer does not host that seat",
        ))));
    }
    Ok(seat)
}

pub(super) fn store_update(
    store: &Store,
    peer: DaemonId,
    report: &WorkerReport,
) -> Result<(), Box<SpawnReply>> {
    match store.update_report(
        report.attempt,
        peer,
        &report.status,
        report.report.as_deref(),
    ) {
        Ok(true) => Ok(()),
        _ => Err(Box::new(SpawnReply::Refused(SpawnRefusal::new(
            SpawnRefusalKind::Unavailable,
            "could not store the worker report",
        )))),
    }
}

pub(super) fn save_receipt(
    store: &Store,
    peer: DaemonId,
    op: OpId,
    payload: jcode_federation_types::Digest,
) -> Result<SpawnReceipt, Box<SpawnReply>> {
    let receipt = SpawnReceipt {
        op,
        payload,
        outcome: SpawnOutcome::Reported,
    };
    store
        .commit(|tx| {
            store.save_receipt(tx, peer, &receipt)?;
            Ok(())
        })
        .map_err(|error| {
            crate::logging::warn(&format!("federation spawn report receipt: {error:#}"));
            Box::new(SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::Unavailable,
                "could not store the report receipt",
            )))
        })?;
    Ok(receipt)
}

pub(super) fn terminal(status: &str) -> bool {
    matches!(
        status,
        "ready" | "completed" | "failed" | "crashed" | "stopped"
    )
}

/// Wake once per owner seat, and only after a terminal status. Keeping the
/// marker on the seat makes a retried report with a fresh operation ID safe.
pub(super) fn should_wake(previous: &CoordinatorSeat, report: &WorkerReport) -> bool {
    !previous.wake_sent && terminal(&report.status)
}

/// Wake the owner's model for a terminal remote report through the same bus
/// path a local worker report uses.
pub(super) fn publish_wake(seat: &CoordinatorSeat, status: &str, report: Option<&str>) {
    use crate::bus::{Bus, BusEvent, SwarmWorkerReported, WorkerOutcome, WorkerReportMeta};
    let outcome = match status {
        "ready" | "completed" => WorkerOutcome::Ready,
        "failed" => WorkerOutcome::Failed,
        "crashed" => WorkerOutcome::Crashed,
        "stopped" => WorkerOutcome::Stopped,
        _ => return,
    };
    let worker_session_id = seat
        .executor
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_else(|| seat.address.clone());
    let name = seat
        .label
        .clone()
        .filter(|label| !label.trim().is_empty())
        .unwrap_or_else(|| seat.address.clone());
    let notification =
        jcode_swarm_core::completion_notification_with_lane_plan(&name, status, report, None);
    let reported_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    Bus::global().publish(BusEvent::SwarmWorkerReported(SwarmWorkerReported {
        session_id: seat.coordinator.to_string(),
        worker_session_id: worker_session_id.clone(),
        notification,
        meta: Some(WorkerReportMeta {
            worker_session_id,
            reported_at_ms,
            outcome,
            has_report: report.is_some_and(|text| !text.trim().is_empty()),
            lane_open: false,
        }),
    }));
}
