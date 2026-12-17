//! Worker reports from a hosted seat, deduplicated by operation ID.

use super::stop_helpers::descendants;
use super::store::{CoordinatorSeat, RemoteState, SeatBody, Store, fresh_op};
use jcode_federation_types::{
    DaemonId, OpId, Reply, Request, SeatId,
    budget::Envelope,
    spawn::{SpawnOutcome, SpawnReceipt},
};

pub(super) fn handle_report(
    store: &Store,
    peer: DaemonId,
    op: OpId,
    payload: jcode_federation_types::Digest,
    report: &jcode_federation_types::spawn::WorkerReport,
) -> jcode_federation_types::spawn::SpawnReply {
    use jcode_federation_types::spawn::{SpawnRefusal, SpawnRefusalKind};
    if let Ok(Some(existing)) = store.receipt(peer, op) {
        return if existing.payload == payload {
            jcode_federation_types::spawn::SpawnReply::Receipt(existing)
        } else {
            jcode_federation_types::spawn::SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::OpConflict,
                "this operation ID was used with a different payload",
            ))
        };
    }
    let seat = match store.load_seat_logged(report.attempt.seat, report.attempt.generation) {
        Some(SeatBody::Coordinator(seat)) => seat,
        _ => {
            return jcode_federation_types::spawn::SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::NotVisible,
                "no such seat",
            ));
        }
    };
    if seat.peer != peer {
        return jcode_federation_types::spawn::SpawnReply::Refused(SpawnRefusal::new(
            SpawnRefusalKind::NotVisible,
            "this peer does not host that seat",
        ));
    }
    let receipt = SpawnReceipt {
        op,
        payload,
        outcome: SpawnOutcome::Reported,
    };
    match store.update_report(
        report.attempt,
        peer,
        &report.status,
        report.report.as_deref(),
    ) {
        Ok(true) => {
            if let Err(error) = store.commit(|tx| {
                store.save_receipt(tx, peer, &receipt)?;
                Ok(())
            }) {
                crate::logging::warn(&format!("federation spawn report receipt: {error:#}"));
            }
            jcode_federation_types::spawn::SpawnReply::Receipt(receipt)
        }
        _ => jcode_federation_types::spawn::SpawnReply::Refused(SpawnRefusal::new(
            SpawnRefusalKind::Unavailable,
            "could not store the worker report",
        )),
    }
}
