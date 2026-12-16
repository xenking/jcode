use jcode_federation_types::budget::{Credit, CreditId, Envelope, SeatId, UsageCheckpoint};
use rusqlite::params;

use super::*;
use journal::Admission;

const R: DaemonId = DaemonId::from_bytes([7; 32]);
const W: DaemonId = DaemonId::from_bytes([8; 32]);
const ROOT: SeatId = SeatId(OpId::from_bytes([0; 16]));
const SEAT: SeatId = SeatId(OpId::from_bytes([1; 16]));
const CREDIT: CreditId = CreditId(OpId::from_bytes([2; 16]));
const SESSION: &str = "session_finch";

fn executor(home: &Path) -> Store {
    let store = Store::new(home);
    store.initialize().unwrap();
    store
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO bindings(seat,session,root) VALUES(?1,?2,?3)",
            params![SEAT.0.to_string(), SESSION, R.to_string()],
        )
        .unwrap();
    store
}

fn grant(amount: Envelope) -> BudgetOperation {
    BudgetOperation::Credit {
        credit: Credit {
            id: CREDIT,
            seat: SEAT,
            amount,
        },
        request: None,
    }
}

fn command(op: OpId, action: BudgetOperation) -> Command {
    Command {
        op,
        body: Operation::Budget(action),
    }
}

#[test]
fn credit_acceptance_and_receipt_commit_together_and_replay_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let store = executor(dir.path());
    let action = grant(Envelope::REQUEST);
    let cmd = command(CREDIT.0, action);
    store.connect().unwrap().execute_batch(
        "CREATE TRIGGER fail_receipt BEFORE INSERT ON receipts BEGIN SELECT RAISE(ABORT,'test commit failure'); END;",
    ).unwrap();
    let w = Budget(store.clone());
    assert!(matches!(
        w.command(R, cmd.clone(), action),
        Reply::Refused(_)
    ));
    assert_eq!(w.receipt(R, CREDIT.0).unwrap(), None);
    assert_eq!(
        journal::admit(&store, SESSION, Envelope::REQUEST).unwrap(),
        Admission::Parked
    );
    store
        .connect()
        .unwrap()
        .execute("DROP TRIGGER fail_receipt", [])
        .unwrap();

    assert!(matches!(
        w.command(W, cmd.clone(), action),
        Reply::Refused(_)
    ));
    let reply = w.command(R, cmd.clone(), action);
    assert!(matches!(reply, Reply::BudgetReceipt(_)));
    let reopened = Budget(Store::new(dir.path()));
    assert_eq!(reopened.command(R, cmd, action), reply);
    let modified = grant(Envelope::new(2, 0, 0, 0));
    assert_eq!(
        reopened.command(R, command(CREDIT.0, modified), modified),
        op_conflict()
    );
    assert!(matches!(
        journal::admit(&store, SESSION, Envelope::REQUEST).unwrap(),
        Admission::Debited(_)
    ));
    assert_eq!(
        journal::admit(&store, SESSION, Envelope::REQUEST).unwrap(),
        Admission::Parked
    );
}

#[test]
fn restart_charges_a_journaled_debit_once_and_never_restores_credit() {
    let dir = tempfile::tempdir().unwrap();
    let store = executor(dir.path());
    let action = grant(Envelope::REQUEST);
    assert!(matches!(
        Budget(store.clone()).command(R, command(CREDIT.0, action), action),
        Reply::BudgetReceipt(_)
    ));
    assert!(matches!(
        journal::admit(&store, SESSION, Envelope::REQUEST).unwrap(),
        Admission::Debited(_)
    ));

    let reopened = Store::new(dir.path());
    for _ in 0..2 {
        journal::recover(&reopened).unwrap();
        assert_eq!(
            journal::admit(&reopened, SESSION, Envelope::REQUEST).unwrap(),
            Admission::Parked
        );
    }
    let db = reopened.connect().unwrap();
    let body: String = db
        .query_row(
            "SELECT body FROM outbox WHERE job LIKE 'usage:%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let checkpoint: Command = serde_json::from_str(&body).unwrap();
    assert_eq!(
        split(&checkpoint),
        Some(BudgetOperation::UsageCheckpoint {
            credit: CREDIT,
            usage: UsageCheckpoint {
                sequence: 2,
                debited: Envelope::REQUEST,
                settled: Envelope::ZERO,
                unknown: Envelope::REQUEST,
            }
        })
    );

    let root_dir = tempfile::tempdir().unwrap();
    let root_store = Store::new(root_dir.path());
    root_store.initialize().unwrap();
    root_store
        .commit(|db| {
            let mut tree = store::tree(db)?;
            tree.add_seat(ROOT, None, R, Envelope::REQUEST)?;
            tree.add_seat(SEAT, Some(ROOT), W, Envelope::REQUEST)?;
            tree.reserve(CREDIT, SEAT, ROOT, Envelope::REQUEST, None)?;
            store::save_tree(db, &tree)
        })
        .unwrap();
    let root = Budget(root_store.clone());
    let action = split(&checkpoint).unwrap();
    let reply = root.command(W, checkpoint.clone(), action);
    assert!(matches!(reply, Reply::BudgetReceipt(_)));
    assert_eq!(root.command(W, checkpoint, action), reply);
    let balance = serde_json::to_value(
        store::tree(&root_store.connect().unwrap())
            .unwrap()
            .balance(ROOT)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(balance["settled"]["requests"], 0);
    assert_eq!(balance["unknown"]["requests"], 1);
    assert_eq!(balance["held"]["requests"], 0);
}

#[test]
fn seal_revokes_unused_credit_before_the_release_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let store = executor(dir.path());
    let action = grant(Envelope::REQUEST);
    assert!(matches!(
        Budget(store.clone()).command(R, command(CREDIT.0, action), action),
        Reply::BudgetReceipt(_)
    ));
    store.commit(|db| journal::seal(db, CREDIT)).unwrap();
    assert_eq!(
        journal::admit(&store, SESSION, Envelope::REQUEST).unwrap(),
        Admission::Parked
    );
    let db = store.connect().unwrap();
    let body: String = db
        .query_row(
            "SELECT body FROM outbox WHERE job LIKE 'usage:%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(matches!(
        split(&serde_json::from_str(&body).unwrap()),
        Some(BudgetOperation::SealCredit { credit: CREDIT, .. })
    ));
}
