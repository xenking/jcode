use jcode_federation_types::budget::{
    Credit, CreditId, Envelope, MeterSnapshot, SeatId, UsageCheckpoint,
};
use jcode_federation_types::{Request, decode_frame, encode_frame};
use rusqlite::params;

use super::*;
use journal::Admission;

const R: DaemonId = DaemonId::from_bytes([7; 32]);
const W: DaemonId = DaemonId::from_bytes([8; 32]);
const ROOT: SeatId = SeatId(OpId::from_bytes([0; 16]));
const SEAT: SeatId = SeatId(OpId::from_bytes([1; 16]));
const CREDIT: CreditId = CreditId(OpId::from_bytes([2; 16]));
const SESSION: &str = "session_finch";

#[tokio::test]
#[ignore = "isolated release benchmark against a loopback fake provider"]
async fn federation_budget_latency_fixture() -> Result<()> {
    use std::time::Instant;

    ensure!(
        jcode_env::var("JCODE_TEST_SESSION").as_deref() == Ok("1")
            && crate::storage::running_with_sandboxed_home(),
        "benchmark must run in its own JCODE_HOME"
    );
    let store = executor(&crate::storage::jcode_dir()?);
    let amount = Envelope {
        requests: 200,
        ..Envelope::ZERO
    };
    let action = grant(amount);
    assert!(matches!(
        Budget::from_store(store.clone()).command(
            R,
            command(CREDIT.0, action.clone()),
            action.clone()
        ),
        Reply::BudgetReceipt(_)
    ));

    let endpoint = reqwest::Url::parse(&jcode_env::var("F4B_BENCH_URL")?)?;
    ensure!(endpoint.scheme() == "http" && endpoint.host_str() == Some("127.0.0.1"));
    let http = reqwest::Client::builder().no_proxy().build()?;
    let request = serde_json::json!({"model":"fake-model","messages":[{"role":"user","content":"f4b latency"}],"stream":false});
    let (mut debit, mut provider, mut settle) = (0, 0, 0);
    for _ in 0..200 {
        let before = Instant::now();
        let permit = Effect::provider(SESSION, std::future::pending()).await?;
        debit += before.elapsed().as_nanos();
        let before = Instant::now();
        http.post(endpoint.clone())
            .json(&request)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        provider += before.elapsed().as_nanos();
        let before = Instant::now();
        permit.finish(true);
        settle += before.elapsed().as_nanos();
    }
    let db = store.connect()?;
    let stored: String = db.query_row(
        "SELECT usage FROM credits WHERE id=?1",
        [CREDIT.0.to_string()],
        |r| r.get(0),
    )?;
    let usage: UsageCheckpoint = serde_json::from_str(&stored)?;
    assert_eq!(usage.settled, amount);
    assert_eq!(usage.debited, usage.settled);
    assert_eq!(usage.unknown, Envelope::ZERO);
    println!("F4B_LATENCY count=200 debit_ns={debit} settle_ns={settle} provider_ns={provider}");

    let mut unbound = Vec::with_capacity(200);
    for _ in 0..200 {
        let before = Instant::now();
        Effect::tool("session_unrelated", false, false)
            .await?
            .finish();
        unbound.push(before.elapsed().as_nanos());
    }
    unbound.sort_unstable();
    println!(
        "F4B_UNBOUND count=200 min_ns={} median_ns={} max_ns={}",
        unbound[0],
        (unbound[99] + unbound[100]) / 2,
        unbound[199]
    );
    Ok(())
}

#[test]
fn federation_budget_wire_round_trips_all_operations() {
    let op = OpId::from_bytes([7; 16]);
    let credit = Credit {
        id: CreditId(op),
        seat: SeatId(op),
        amount: Envelope::REQUEST,
    };
    let usage = UsageCheckpoint {
        sequence: 1,
        debited: Envelope::REQUEST,
        settled: Envelope::REQUEST,
        unknown: Envelope::ZERO,
    };
    for action in [
        BudgetOperation::RequestBudget {
            seat: credit.seat,
            amount: Envelope::REQUEST,
            meter: Some(MeterSnapshot {
                usage_requests: 1,
                limit_requests: Some(2),
                ..MeterSnapshot::default()
            }),
        },
        BudgetOperation::ExtensionRequest {
            seat: credit.seat,
            extra: Envelope::TOOL_CALL,
            reason: "more checks".into(),
            remaining_work: "finish the checks".into(),
            meter: Some(MeterSnapshot::default()),
        },
        BudgetOperation::ExtensionDenied {
            seat: credit.seat,
            request: op,
            reason: "enough".into(),
        },
        BudgetOperation::Credit {
            credit,
            request: Some(op),
        },
        BudgetOperation::UsageCheckpoint {
            credit: credit.id,
            usage,
        },
        BudgetOperation::SealCredit {
            credit: credit.id,
            usage,
        },
    ] {
        let request = Request::Command(Command {
            op,
            body: Operation::Budget(action),
            pull_timeout_ms: None,
        });
        let frame = encode_frame(&request).unwrap();
        assert_eq!(decode_frame::<Request>(&frame[4..]).unwrap(), request);
    }
}

#[test]
fn master_wire_decoder_rejects_budget_extension_operations() {
    #[derive(serde::Deserialize)]
    #[serde(tag = "action", rename_all = "snake_case")]
    #[allow(dead_code)]
    enum OldBudgetOperation {
        RequestBudget {
            seat: SeatId,
            amount: Envelope,
        },
        Credit {
            credit: Credit,
            request: Option<OpId>,
        },
        UsageCheckpoint {
            credit: CreditId,
            usage: UsageCheckpoint,
        },
        SealCredit {
            credit: CreditId,
            usage: UsageCheckpoint,
        },
    }
    let seat = SeatId(OpId::from_bytes([9; 16]));
    for operation in [
        BudgetOperation::ExtensionRequest {
            seat,
            extra: Envelope::TOOL_CALL,
            reason: "need tools".into(),
            remaining_work: "finish".into(),
            meter: None,
        },
        BudgetOperation::ExtensionDenied {
            seat,
            request: OpId::from_bytes([8; 16]),
            reason: "stopped".into(),
        },
    ] {
        let wire = serde_json::to_value(&operation).unwrap();
        assert!(
            serde_json::from_value::<OldBudgetOperation>(wire.clone()).is_err(),
            "master's decoder must reject {wire}"
        );
    }
    let old_hello = jcode_federation_types::Hello {
        minor: (0, 3),
        boot: 1,
        addrs: Vec::new(),
    };
    let current = jcode_federation_types::Hello::new(1);
    assert_eq!(current.common_minor(&old_hello), Some(3));
    assert!(
        current.common_minor(&old_hello).unwrap() < jcode_federation_types::budget::MINOR,
        "a master peer negotiates minor 3, below budget extension support"
    );
}

fn executor(home: &Path) -> Store {
    let store = Store::new(home);
    bind(&store, SESSION);
    store
}

pub(crate) fn register_bound_session(home: &Path, session: &str) {
    bind(&Store::new(home), session);
}

fn bind(store: &Store, session: &str) {
    store.initialize().unwrap();
    store
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO bindings(seat,session,root) VALUES(?1,?2,?3)",
            params![SEAT.0.to_string(), session, R.to_string()],
        )
        .unwrap();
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
        pull_timeout_ms: None,
    }
}

#[test]
fn unrelated_local_call_does_not_wait_for_federated_writer() {
    let dir = tempfile::tempdir().unwrap();
    let store = executor(dir.path());
    let db = store.connect().unwrap();
    db.execute_batch("BEGIN IMMEDIATE;").unwrap();
    assert_eq!(
        journal::admit(&store, "session_local", Envelope::TOOL_CALL).unwrap(),
        Admission::Unbound
    );
    db.execute_batch("ROLLBACK;").unwrap();
}

#[test]
fn credit_acceptance_and_receipt_commit_together_and_replay_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let store = executor(dir.path());
    let action = grant(Envelope::REQUEST);
    let cmd = command(CREDIT.0, action.clone());
    store.connect().unwrap().execute_batch(
        "CREATE TRIGGER fail_receipt BEFORE INSERT ON receipts BEGIN SELECT RAISE(ABORT,'test commit failure'); END;",
    ).unwrap();
    let w = Budget::from_store(store.clone());
    assert!(matches!(
        w.command(R, cmd.clone(), action.clone()),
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
        w.command(W, cmd.clone(), action.clone()),
        Reply::Refused(_)
    ));
    let reply = w.command(R, cmd.clone(), action.clone());
    assert!(matches!(reply, Reply::BudgetReceipt(_)));
    let reopened = Budget::from_store(Store::new(dir.path()));
    assert_eq!(reopened.command(R, cmd, action), reply);
    let modified = grant(Envelope {
        requests: 2,
        ..Envelope::ZERO
    });
    assert_eq!(
        reopened.command(R, command(CREDIT.0, modified.clone()), modified),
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
        Budget::from_store(store.clone()).command(
            R,
            command(CREDIT.0, action.clone()),
            action.clone()
        ),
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
    let root = Budget::from_store(root_store.clone());
    let action = split(&checkpoint).unwrap();
    let reply = root.command(W, checkpoint.clone(), action.clone());
    assert!(matches!(reply, Reply::BudgetReceipt(_)));
    assert_eq!(root.command(W, checkpoint, action.clone()), reply);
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
        Budget::from_store(store.clone()).command(
            R,
            command(CREDIT.0, action.clone()),
            action.clone()
        ),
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
