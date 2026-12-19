use super::*;
use jcode_federation_types::budget::{Envelope, SeatId};

#[test]
fn temporary_refusals_retry_the_same_op_and_permanent_refusals_stop() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    store.initialize().unwrap();
    let db = store.connect().unwrap();
    let peer = DaemonId::from_bytes([4; 32]);
    let op = fresh_id();
    let body = BudgetOperation::RequestBudget {
        seat: SeatId(op),
        amount: Envelope::REQUEST,
        meter: None,
    };
    enqueue(&db, "request", peer, op, body).unwrap();
    let command = &due(&db, 1).unwrap()[0].1;
    assert_eq!(command.op, op);
    let payload = command.body.digest().unwrap();
    for (now, next) in [(1, 501), (501, 1501)] {
        let retry = classify_reply(
            Reply::Refused(Refusal::new(RefusalKind::Unavailable, "storage busy")),
            op,
            payload,
        );
        assert!(
            record_delivery(&db, peer, op, retry, now)
                .unwrap()
                .is_none()
        );
        assert!(due(&db, next - 1).unwrap().is_empty());
        assert_eq!(due(&db, next).unwrap(), vec![(peer, command.clone())]);
    }
    let refused = classify_reply(
        Reply::Refused(Refusal::new(RefusalKind::OpConflict, "op already used")),
        op,
        payload,
    );
    assert!(
        record_delivery(&db, peer, op, refused, 1501)
            .unwrap()
            .is_none()
    );
    assert!(due(&db, 100_000).unwrap().is_empty());
    let durable: String = db
        .query_row(
            "SELECT rejection FROM outbox WHERE op=?1",
            [op.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert!(durable.contains("OpConflict"));
}
