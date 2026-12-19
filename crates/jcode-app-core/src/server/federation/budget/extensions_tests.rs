use super::extensions::*;
use super::*;
use jcode_federation_types::{
    Command, DaemonId, OpId, Operation, Reply,
    budget::{Credit, CreditId, Envelope, SeatId},
};
use jcode_session_types::budget::{BudgetDecision, BudgetDelta, BudgetRequest};
use jcode_session_types::{SpawnGrant, SpawnLimits};
use serde_json::Value;

const R: DaemonId = DaemonId::from_bytes([7; 32]);
const W: DaemonId = DaemonId::from_bytes([8; 32]);
const SEAT: SeatId = SeatId(OpId::from_bytes([1; 16]));
const PARENT: SeatId = SeatId(OpId::from_bytes([9; 16]));
const SESSION: &str = "session_spawn_test";
const ADDRESS: &str = "fox@ai-core";
const COORDINATOR: &str = "session_root";

fn envelope(requests: u64, tool_calls: u64, runtime_secs: u64) -> Envelope {
    Envelope {
        requests,
        tool_calls,
        runtime_quanta: runtime_secs,
        currency_micros: 0,
    }
}

fn delta(requests: u32, tool_calls: u64, runtime_secs: u64) -> BudgetDelta {
    BudgetDelta {
        requests,
        tool_calls,
        runtime_secs,
    }
}

struct World {
    sandbox: crate::auth::test_sandbox::AuthTestSandbox,
    home_r: std::path::PathBuf,
    home_w: std::path::PathBuf,
    r: Budget,
    w: Budget,
}

impl World {
    fn new(coordinator: Envelope, initial: Envelope, runtime_secs: Option<u64>) -> Self {
        let sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let home_r = sandbox.root().join("r");
        let home_w = sandbox.root().join("w");
        crate::server::harness_listener::federation::spawn::save_coordinator_seat_for_test(
            &home_r,
            SEAT,
            W,
            ADDRESS,
            COORDINATOR,
            initial,
            runtime_secs,
        );
        let parent = PARENT;
        spawn_reserve(&home_r, COORDINATOR, parent, SEAT, W, coordinator, initial).unwrap();
        spawn_bind(&home_w, SEAT, SESSION, R).unwrap();
        crate::server::harness_listener::federation::spawn::save_host_seat_for_test(
            &home_w,
            SEAT,
            SESSION,
            ADDRESS,
            COORDINATOR,
            R,
        );
        let coordinator_grant = SpawnGrant {
            limits: SpawnLimits {
                requests: Some(u32::try_from(coordinator.requests).unwrap_or(u32::MAX)),
                tool_calls: Some(coordinator.tool_calls),
                runtime_secs: Some(coordinator.runtime_quanta),
                ..Default::default()
            },
            ..Default::default()
        };
        jcode_base::worker_budget::register_spawn(COORDINATOR, Some(&coordinator_grant)).unwrap();
        let mut coordinator_session =
            crate::session::Session::create_with_id(COORDINATOR.to_owned(), None, None);
        coordinator_session.save_prepared().unwrap();
        if let Some(runtime_secs) = runtime_secs {
            let grant = SpawnGrant {
                limits: SpawnLimits {
                    runtime_secs: Some(runtime_secs),
                    ..Default::default()
                },
                ..Default::default()
            };
            jcode_base::worker_budget::register_spawn(SESSION, Some(&grant)).unwrap();
        }
        let r = Budget {
            store: Store::new(&home_r),
            home: home_r.clone(),
        };
        let w = Budget {
            store: Store::new(&home_w),
            home: home_w.clone(),
        };
        let credit = Credit {
            id: CreditId(outbox::fresh_id()),
            seat: SEAT,
            amount: initial,
        };
        let action = BudgetOperation::Credit {
            credit,
            request: None,
        };
        let op = credit.id.0;
        let cmd = Command {
            op,
            body: Operation::Budget(action.clone()),
            pull_timeout_ms: None,
        };
        assert!(matches!(w.command(R, cmd, action), Reply::BudgetReceipt(_)));
        Self {
            sandbox,
            home_r,
            home_w,
            r,
            w,
        }
    }

    fn request(&self, extra: BudgetDelta) -> BudgetRequest {
        submit_worker_request(
            &self.home_w,
            SEAT,
            SESSION,
            ADDRESS,
            COORDINATOR,
            R,
            extra,
            "tests remain".into(),
            "finish the checks".into(),
        )
        .unwrap()
    }

    fn deliver_w_to_r(&self) -> Reply {
        let pending = outbox::pending_for_test(&Store::new(&self.home_w)).unwrap();
        let (peer, command) = pending
            .into_iter()
            .rev()
            .find(|(_, command)| {
                matches!(
                    &command.body,
                    Operation::Budget(BudgetOperation::RequestBudget { .. })
                        | Operation::Budget(BudgetOperation::ExtensionRequest { .. })
                )
            })
            .expect("a budget request waiting in W's outbox");
        assert_eq!(peer, R);
        let Operation::Budget(action) = &command.body else {
            unreachable!()
        };
        let action = action.clone();
        self.r.command(W, command, action)
    }

    fn last_r_command(&self, pattern: fn(&BudgetOperation) -> bool) -> Command {
        outbox::pending_for_test(&Store::new(&self.home_r))
            .unwrap()
            .into_iter()
            .rev()
            .find(|(_, command)| match &command.body {
                Operation::Budget(action) => pattern(action),
                _ => false,
            })
            .map(|(_, command)| command)
            .expect("an answer waiting in R's outbox")
    }

    fn deliver_r_to_w(&self, command: Command) -> Reply {
        let Operation::Budget(action) = &command.body else {
            panic!("not a budget command")
        };
        let action = action.clone();
        self.w.command(R, command, action)
    }
}

fn is_answer(action: &BudgetOperation) -> bool {
    matches!(
        action,
        BudgetOperation::Credit { .. } | BudgetOperation::ExtensionDenied { .. }
    )
}

fn coordinator_balance(home: &std::path::Path) -> Value {
    let db = Store::new(home).connect().unwrap();
    serde_json::to_value(store::tree(&db).unwrap().balance(PARENT).unwrap()).unwrap()
}

fn worker_row(home: &std::path::Path) -> (String, Option<String>) {
    let db = Store::new(home).connect().unwrap();
    db.query_row(
        "SELECT status,outcome FROM extension_requests WHERE role='worker'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

fn pending_budget_requests(home: &std::path::Path) -> usize {
    outbox::pending_for_test(&Store::new(home))
        .unwrap()
        .into_iter()
        .filter(|(_, command)| {
            matches!(
                &command.body,
                Operation::Budget(
                    BudgetOperation::RequestBudget { .. }
                        | BudgetOperation::ExtensionRequest { .. }
                )
            )
        })
        .count()
}

fn pending_coordinator_rows(home: &std::path::Path) -> i64 {
    let db = Store::new(home).connect().unwrap();
    db.query_row(
        "SELECT COUNT(*) FROM extension_requests WHERE role='coordinator' AND status='pending'",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn denied_exhausted_seat_creates_no_new_request_on_decision_wake() {
    let world = World::new(envelope(10, 10, 200), envelope(0, 1, 100), Some(100));
    let store = Store::new(&world.home_w);
    assert_eq!(
        journal::admit(&store, SESSION, Envelope::REQUEST).unwrap(),
        journal::Admission::Parked
    );
    assert_eq!(pending_budget_requests(&world.home_w), 1);
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    assert_eq!(pending_coordinator_rows(&world.home_r), 1);
    let pending = extensions::coordinator_pending(
        &Store::new(&world.home_r).connect().unwrap(),
        ADDRESS,
        COORDINATOR,
    )
    .unwrap()
    .expect("automatic request reached R");
    decide_remote(
        &world.home_r,
        ADDRESS,
        COORDINATOR,
        &pending.request_id.to_string(),
        &BudgetDecision::Deny {
            reason: "no more provider requests".into(),
        },
    )
    .unwrap();
    let command = world.last_r_command(is_answer);
    assert!(matches!(
        world.deliver_r_to_w(command),
        Reply::BudgetReceipt(_)
    ));
    // The decision wake's provider admission has no waiting request: it must
    // see the denial instead of creating a fresh automatic request.
    match journal::admit_effect(&store, SESSION, Envelope::REQUEST, &mut None).unwrap() {
        journal::Admission::Denied(reason) => {
            assert_eq!(reason, "no more provider requests");
        }
        other => panic!("denied seat created or waited on a new request: {other:?}"),
    }
    assert_eq!(
        pending_budget_requests(&world.home_w),
        1,
        "no second budget request in W's outbox"
    );
    assert_eq!(
        pending_coordinator_rows(&world.home_r),
        0,
        "no second pending row on R"
    );
    // A later explicit request by the worker can still be granted by the
    // coordinator, which clears the denial and raises the limit.
    let next = world.request(delta(1, 0, 0));
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    decide_remote(
        &world.home_r,
        ADDRESS,
        COORDINATOR,
        &next.id,
        &BudgetDecision::Grant {
            extra: delta(1, 0, 0),
        },
    )
    .unwrap()
    .expect("coordinator can grant a later explicit request");
    let command = world.last_r_command(is_answer);
    assert!(matches!(
        world.deliver_r_to_w(command),
        Reply::BudgetReceipt(_)
    ));
    reconcile_for_test(&world.home_w);
    assert!(matches!(
        journal::admit_effect(&store, SESSION, Envelope::REQUEST, &mut None).unwrap(),
        journal::Admission::Debited(_)
    ));
    let _keep = &world.sandbox;
}

#[test]
fn only_the_seats_coordinator_can_answer_its_request() {
    let world = World::new(envelope(10, 10, 200), envelope(5, 5, 100), Some(100));
    let request = world.request(delta(1, 0, 0));
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    let grant = BudgetDecision::Grant {
        extra: delta(1, 0, 0),
    };
    let error =
        decide_remote(&world.home_r, ADDRESS, "other-session", &request.id, &grant).unwrap_err();
    assert!(
        format!("{error:#}").contains("only the seat's coordinator"),
        "{error:#}"
    );
    let deny = BudgetDecision::Deny {
        reason: "not yours to deny".into(),
    };
    assert!(decide_remote(&world.home_r, ADDRESS, "other-session", &request.id, &deny).is_err());
    assert!(pending_wake_for_test(&world.home_r, SEAT).is_some());
    let answers = outbox::pending_for_test(&Store::new(&world.home_r)).unwrap();
    assert!(
        !answers.iter().any(
            |(_, command)| matches!(&command.body, Operation::Budget(action) if is_answer(action))
        ),
        "an unauthorized answer sends nothing"
    );
    decide_remote(&world.home_r, ADDRESS, COORDINATOR, &request.id, &grant)
        .unwrap()
        .expect("the coordinator answers its own request");
    let _keep = &world.sandbox;
}

#[test]
fn stopped_seat_grant_is_refused_clears_pending_and_keeps_envelope() {
    let world = World::new(envelope(3, 10, 100), envelope(2, 5, 50), Some(50));
    let request = world.request(delta(2, 0, 0));
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    let before = coordinator_balance(&world.home_r);
    crate::server::harness_listener::federation::spawn::mark_coordinator_stopped_for_test(
        &world.home_r,
        SEAT,
    );
    let error = decide_remote(
        &world.home_r,
        ADDRESS,
        COORDINATOR,
        &request.id,
        &BudgetDecision::Grant {
            extra: delta(2, 0, 0),
        },
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("stopped"), "{error:#}");
    assert!(pending_wake_for_test(&world.home_r, SEAT).is_none());
    let db = Store::new(&world.home_r).connect().unwrap();
    let rows: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM extension_requests WHERE role='coordinator'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0, "the pending row is gone");
    assert_eq!(
        coordinator_balance(&world.home_r),
        before,
        "the coordinator keeps the grant amount"
    );
    let answers = outbox::pending_for_test(&Store::new(&world.home_r)).unwrap();
    assert!(
        !answers.iter().any(|(_, command)| matches!(
            &command.body,
            Operation::Budget(BudgetOperation::Credit { .. })
        )),
        "no credit was sent"
    );
    let command = world.last_r_command(is_answer);
    assert!(matches!(
        &command.body,
        Operation::Budget(BudgetOperation::ExtensionDenied { reason, .. })
            if reason.contains("stopped")
    ));
    assert!(matches!(
        world.deliver_r_to_w(command),
        Reply::BudgetReceipt(_)
    ));
    let (status, outcome) = worker_row(&world.home_w);
    assert_eq!(status, "denied");
    let outcome: BudgetDecision = serde_json::from_str(&outcome.unwrap()).unwrap();
    assert!(format!("{outcome:?}").contains("stopped"), "{outcome:?}");
    let _keep = &world.sandbox;
}

#[test]
fn stopped_host_refuses_credit_and_r_refunds_the_envelope() {
    let world = World::new(envelope(5, 10, 100), envelope(2, 5, 50), Some(50));
    let request = world.request(delta(2, 0, 0));
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    let before = coordinator_balance(&world.home_r);
    decide_remote(
        &world.home_r,
        ADDRESS,
        COORDINATOR,
        &request.id,
        &BudgetDecision::Grant {
            extra: delta(2, 0, 0),
        },
    )
    .unwrap()
    .expect("R still thinks the seat runs");
    let command = world.last_r_command(is_answer);
    let credit_op = command.op;
    crate::server::harness_listener::federation::spawn::mark_host_stopped_for_test(
        &world.home_w,
        SESSION,
    );
    assert!(matches!(world.deliver_r_to_w(command), Reply::Refused(_)));
    let db = Store::new(&world.home_w).connect().unwrap();
    let credits: i64 = db
        .query_row("SELECT COUNT(*) FROM credits", [], |row| row.get(0))
        .unwrap();
    assert_eq!(credits, 1, "the stopped host installs no credit");
    drop(db);
    outbox::reject_for_test(
        &Store::new(&world.home_r),
        W,
        credit_op,
        "Unsupported: the seat stopped before the extension credit arrived",
    )
    .unwrap();
    assert_eq!(
        coordinator_balance(&world.home_r),
        before,
        "R takes the reserved amount back"
    );
    let answers = outbox::pending_for_test(&Store::new(&world.home_r)).unwrap();
    assert!(
        !answers.iter().any(|(_, command)| command.op == credit_op),
        "the refused credit is not retried"
    );
    assert!(
        answers.iter().any(|(_, command)| matches!(
            &command.body,
            Operation::Budget(BudgetOperation::ExtensionDenied { .. })
        )),
        "R tells the host the grant was refused"
    );
    let _keep = &world.sandbox;
}

#[test]
fn unsupported_coordinator_rejection_tells_worker_and_stops_retry() {
    let world = World::new(envelope(10, 10, 200), envelope(5, 5, 100), Some(100));
    let request = world.request(delta(1, 0, 0));
    let op: OpId = request.id.parse().unwrap();
    outbox::reject_for_test(
        &Store::new(&world.home_w),
        R,
        op,
        "the peer's daemon cannot extend budgets: federation minor 3 is below 4",
    )
    .unwrap();
    let (status, outcome) = worker_row(&world.home_w);
    assert_eq!(status, "denied");
    let outcome: BudgetDecision = serde_json::from_str(&outcome.unwrap()).unwrap();
    assert!(
        format!("{outcome:?}").contains("cannot extend budgets"),
        "{outcome:?}"
    );
    let db = Store::new(&world.home_w).connect().unwrap();
    let pending: Option<String> = db
        .query_row(
            "SELECT pending FROM bindings WHERE seat=?1",
            [SEAT.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(pending.is_none());
    drop(db);
    let retry = outbox::pending_for_test(&Store::new(&world.home_w)).unwrap();
    assert!(
        !retry.iter().any(|(_, command)| command.op == op),
        "a final refusal is not retried forever"
    );
    reconcile_for_test(&world.home_w);
    assert!(
        !jcode_base::worker_budget::runtime_use(SESSION)
            .unwrap()
            .unwrap()
            .paused,
        "the refusal resumes the runtime clock"
    );
    let _keep = &world.sandbox;
}

#[test]
fn unsupported_host_rejection_of_denial_is_final() {
    let world = World::new(envelope(10, 10, 200), envelope(5, 5, 100), Some(100));
    let request = world.request(delta(1, 0, 0));
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    let outcome = BudgetDecision::Deny {
        reason: "enough".into(),
    };
    decide_remote(&world.home_r, ADDRESS, COORDINATOR, &request.id, &outcome).unwrap();
    let command = world.last_r_command(is_answer);
    let op = command.op;
    outbox::reject_for_test(
        &Store::new(&world.home_r),
        W,
        op,
        "the peer's daemon cannot extend budgets: federation minor 3 is below 4",
    )
    .unwrap();
    let retry = outbox::pending_for_test(&Store::new(&world.home_r)).unwrap();
    assert!(
        !retry.iter().any(|(_, command)| command.op == op),
        "the refused denial is final"
    );
    let _keep = &world.sandbox;
}

#[test]
fn request_arrives_once_when_sent_twice_and_wakes_with_the_local_item() {
    let world = World::new(envelope(10, 10, 100), envelope(2, 2, 10), Some(10));
    let first = world.request(delta(1, 2, 30));
    let second = world.request(delta(1, 2, 30));
    assert_eq!(
        first.id, second.id,
        "second request returns the pending one"
    );
    let pending = outbox::pending_for_test(&Store::new(&world.home_w)).unwrap();
    assert_eq!(
        pending
            .iter()
            .filter(|(_, command)| matches!(
                &command.body,
                Operation::Budget(BudgetOperation::ExtensionRequest { .. })
            ))
            .count(),
        1,
        "one operation is queued under the request identity"
    );
    let reply = world.deliver_w_to_r();
    assert!(matches!(reply, Reply::BudgetReceipt(_)), "{reply:?}");
    // A retry of the same operation returns the stored receipt and adds no row.
    let pending = outbox::pending_for_test(&Store::new(&world.home_w)).unwrap();
    let (_, command) = pending
        .into_iter()
        .find(|(_, command)| command.op.to_string() == first.id)
        .unwrap();
    let Operation::Budget(action) = &command.body else {
        unreachable!()
    };
    let replay = world.r.command(W, command.clone(), action.clone());
    assert_eq!(replay, reply);
    let db = Store::new(&world.home_r).connect().unwrap();
    let rows: i64 = db
        .query_row("SELECT COUNT(*) FROM extension_requests", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1);

    let content = pending_wake_for_test(&world.home_r, SEAT).unwrap();
    let json: Value = serde_json::from_str(content.lines().next().unwrap()).unwrap();
    assert_eq!(json["kind"], "budget_request");
    assert_eq!(json["request"]["id"], first.id);
    assert_eq!(json["request"]["worker"], ADDRESS);
    assert_eq!(json["request"]["coordinator"], COORDINATOR);
    assert_eq!(json["request"]["extra"]["tool_calls"], 2);
    assert_eq!(json["request"]["extra"]["requests"], 1);
    assert_eq!(json["request"]["extra"]["runtime_secs"], 30);
    assert_eq!(json["request"]["reason"], "tests remain");
    assert_eq!(json["request"]["remaining_work"], "finish the checks");
    assert_eq!(json["request_limit"], 2);
    assert_eq!(json["tool_call_limit"], 2);
    assert_eq!(json["runtime_secs_limit"], 10);
    assert_eq!(json["usage"]["tool_calls"], 0);
    assert!(content.contains("swarm grant_budget"));
    let _keep = &world.sandbox;
}

#[test]
fn grant_raises_each_of_the_three_limits_by_the_exact_amount_and_applies_once() {
    let world = World::new(envelope(10, 10, 200), envelope(1, 1, 100), Some(100));
    let store = Store::new(&world.home_w);
    // Initial credit covers one tool call and one provider request.
    assert!(matches!(
        journal::admit(&store, SESSION, Envelope::TOOL_CALL).unwrap(),
        journal::Admission::Debited(_)
    ));
    assert_eq!(
        journal::admit(&store, SESSION, Envelope::TOOL_CALL).unwrap(),
        journal::Admission::Parked
    );
    assert!(matches!(
        journal::admit(&store, SESSION, Envelope::REQUEST).unwrap(),
        journal::Admission::Debited(_)
    ));
    assert_eq!(
        journal::admit(&store, SESSION, Envelope::REQUEST).unwrap(),
        journal::Admission::Parked
    );

    let request = world.request(delta(1, 2, 30));
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    let wake_content = pending_wake_for_test(&world.home_r, SEAT).unwrap();
    let wake: Value = serde_json::from_str(wake_content.lines().next().unwrap()).unwrap();
    assert_eq!(wake["usage"]["tool_calls"], 1);
    assert!(wake["usage"]["requests"].is_null());
    assert_eq!(wake["tool_call_limit"], 1);
    assert_eq!(wake["request_limit"], 1);
    assert_eq!(wake["runtime_secs_limit"], 100);
    let decision = BudgetDecision::Grant {
        extra: delta(1, 2, 30),
    };
    let reply = decide_remote(&world.home_r, ADDRESS, COORDINATOR, &request.id, &decision)
        .unwrap()
        .expect("the remote pending request is found");
    assert_eq!(reply["request_id"], request.id);
    let command = world.last_r_command(is_answer);
    let Operation::Budget(BudgetOperation::Credit {
        credit,
        request: tied,
    }) = &command.body
    else {
        panic!("grant must send a credit")
    };
    assert_eq!(*tied, Some(request.id.parse::<OpId>().unwrap()));
    assert_eq!(
        credit.amount,
        envelope(1, 2, 30),
        "credit carries the exact granted amount"
    );
    assert!(matches!(
        world.deliver_r_to_w(command.clone()),
        Reply::BudgetReceipt(_)
    ));
    // Delivered twice: one receipt, one credit row.
    let replay = world.deliver_r_to_w(command.clone());
    assert!(matches!(replay, Reply::BudgetReceipt(_)));
    let db = store.connect().unwrap();
    let credits: i64 = db
        .query_row("SELECT COUNT(*) FROM credits", [], |row| row.get(0))
        .unwrap();
    assert_eq!(credits, 2, "initial credit plus one granted credit");

    // Exactly the granted tool calls and provider requests now fit.
    assert!(matches!(
        journal::admit(&store, SESSION, Envelope::TOOL_CALL).unwrap(),
        journal::Admission::Debited(_)
    ));
    assert!(matches!(
        journal::admit(&store, SESSION, Envelope::TOOL_CALL).unwrap(),
        journal::Admission::Debited(_)
    ));
    assert_eq!(
        journal::admit(&store, SESSION, Envelope::TOOL_CALL).unwrap(),
        journal::Admission::Parked
    );
    assert!(matches!(
        journal::admit(&store, SESSION, Envelope::REQUEST).unwrap(),
        journal::Admission::Debited(_)
    ));
    assert_eq!(
        journal::admit(&store, SESSION, Envelope::REQUEST).unwrap(),
        journal::Admission::Parked
    );

    reconcile_for_test(&world.home_w);
    assert_eq!(
        jcode_base::worker_budget::effective_limits(SESSION)
            .unwrap()
            .unwrap()
            .runtime_secs,
        Some(130)
    );
    reconcile_for_test(&world.home_w);
    reconcile_for_test(&world.home_w);
    assert_eq!(
        jcode_base::worker_budget::effective_limits(SESSION)
            .unwrap()
            .unwrap()
            .runtime_secs,
        Some(130),
        "runtime grant applies once across replays"
    );
    let _keep = &world.sandbox;
}

#[test]
fn w_restart_between_receiving_and_applying_the_grant_applies_it_once() {
    let world = World::new(envelope(10, 10, 200), envelope(1, 1, 100), Some(100));
    let request = world.request(delta(0, 0, 25));
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    decide_remote(
        &world.home_r,
        ADDRESS,
        COORDINATOR,
        &request.id,
        &BudgetDecision::Grant {
            extra: delta(0, 0, 25),
        },
    )
    .unwrap();
    let command = world.last_r_command(is_answer);
    assert!(matches!(
        world.deliver_r_to_w(command),
        Reply::BudgetReceipt(_)
    ));
    // Received and stored, but the daemon dies before applying the runtime
    // part. A fresh store and a fresh reconcile apply it exactly once.
    let reopened = Budget {
        store: Store::new(&world.home_w),
        home: world.home_w.clone(),
    };
    assert!(reopened.store.exists().unwrap());
    reconcile_for_test(&world.home_w);
    assert_eq!(
        jcode_base::worker_budget::effective_limits(SESSION)
            .unwrap()
            .unwrap()
            .runtime_secs,
        Some(125)
    );
    reconcile_for_test(&world.home_w);
    assert_eq!(
        jcode_base::worker_budget::effective_limits(SESSION)
            .unwrap()
            .unwrap()
            .runtime_secs,
        Some(125)
    );
    let _keep = &world.sandbox;
}

#[test]
fn r_restart_keeps_the_pending_request_under_the_same_id() {
    let world = World::new(envelope(10, 10, 200), envelope(1, 1, 100), Some(100));
    let request = world.request(delta(1, 1, 10));
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    let before = pending_wake_for_test(&world.home_r, SEAT).unwrap();
    drop(world.r);
    let reopened = Budget {
        store: Store::new(&world.home_r),
        home: world.home_r.clone(),
    };
    let after = pending_wake_for_test(&reopened.home, SEAT).unwrap();
    assert_eq!(before, after, "the same request item is announced again");
    let decision = BudgetDecision::Grant {
        extra: delta(1, 1, 10),
    };
    decide_remote(&reopened.home, ADDRESS, COORDINATOR, &request.id, &decision)
        .unwrap()
        .expect("the pending request survived the restart");
    let _keep = &world.sandbox;
}

#[test]
fn grant_above_the_coordinators_envelope_is_refused_with_the_tree_reason() {
    let world = World::new(envelope(3, 10, 100), envelope(2, 5, 50), None);
    let request = world.request(delta(2, 0, 0));
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    let error = decide_remote(
        &world.home_r,
        ADDRESS,
        COORDINATOR,
        &request.id,
        &BudgetDecision::Grant {
            extra: delta(2, 0, 0),
        },
    )
    .unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("allocation exceeds cap"), "{text}");
    assert!(text.contains("cap at"), "{text}");
    // The pending request was not consumed by the refused grant.
    assert!(pending_wake_for_test(&world.home_r, SEAT).is_some());
    let smaller = decide_remote(
        &world.home_r,
        ADDRESS,
        COORDINATOR,
        &request.id,
        &BudgetDecision::Grant {
            extra: delta(1, 0, 0),
        },
    )
    .unwrap();
    assert!(smaller.is_some());
    let _keep = &world.sandbox;
}

#[test]
fn deny_reaches_the_worker_with_its_reason() {
    let world = World::new(envelope(10, 10, 200), envelope(1, 1, 100), Some(100));
    let request = world.request(delta(4, 0, 0));
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    let outcome = BudgetDecision::Deny {
        reason: "the task is covered by the current grant".into(),
    };
    let reply = decide_remote(&world.home_r, ADDRESS, COORDINATOR, &request.id, &outcome)
        .unwrap()
        .expect("deny answers the remote request");
    assert_eq!(reply["outcome"], serde_json::json!(outcome));
    let command = world.last_r_command(is_answer);
    let Operation::Budget(BudgetOperation::ExtensionDenied {
        seat,
        request: denied,
        reason,
    }) = &command.body
    else {
        panic!("deny must send ExtensionDenied")
    };
    assert_eq!(*seat, SEAT);
    assert_eq!(*denied, request.id.parse::<OpId>().unwrap());
    assert_eq!(reason, "the task is covered by the current grant");
    assert!(matches!(
        world.deliver_r_to_w(command),
        Reply::BudgetReceipt(_)
    ));
    let db = Store::new(&world.home_w).connect().unwrap();
    let (status, outcome): (String, String) = db
        .query_row(
            "SELECT status,outcome FROM extension_requests WHERE role='worker'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "denied");
    let outcome: BudgetDecision = serde_json::from_str(&outcome).unwrap();
    assert_eq!(
        outcome,
        BudgetDecision::Deny {
            reason: "the task is covered by the current grant".into()
        }
    );
    let pending: Option<String> = db
        .query_row(
            "SELECT pending FROM bindings WHERE seat=?1",
            [SEAT.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(pending.is_none(), "deny frees the seat for another request");
    let content = decision_wake_content(&request, &outcome).unwrap();
    let json: Value = serde_json::from_str(content.lines().next().unwrap()).unwrap();
    assert_eq!(json["kind"], "budget_decision");
    assert_eq!(
        json["outcome"]["reason"],
        "the task is covered by the current grant"
    );
    reconcile_for_test(&world.home_w);
    // A new request after a denial is a new pending request.
    let next = world.request(delta(1, 0, 0));
    assert_ne!(next.id, request.id);
    let _keep = &world.sandbox;
}

#[test]
fn denial_reaches_a_parked_effect_once_and_does_not_loop() {
    let world = World::new(envelope(10, 10, 200), envelope(1, 1, 100), Some(100));
    let store = Store::new(&world.home_w);
    let (mut first, mut second) = (None, None);
    assert!(matches!(
        journal::admit_effect(&store, SESSION, Envelope::TOOL_CALL, &mut first).unwrap(),
        journal::Admission::Debited(_)
    ));
    assert_eq!(
        journal::admit_effect(&store, SESSION, Envelope::TOOL_CALL, &mut first).unwrap(),
        journal::Admission::Parked
    );
    assert_eq!(
        journal::admit_effect(&store, SESSION, Envelope::TOOL_CALL, &mut second).unwrap(),
        journal::Admission::Parked
    );
    assert_eq!(first, second, "both waiters share the same request");
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    let pending = extensions::coordinator_pending(
        &Store::new(&world.home_r).connect().unwrap(),
        ADDRESS,
        COORDINATOR,
    )
    .unwrap()
    .expect("the automatic request reached R");
    decide_remote(
        &world.home_r,
        ADDRESS,
        COORDINATOR,
        &pending.request_id.to_string(),
        &BudgetDecision::Deny {
            reason: "no more tools for this task".into(),
        },
    )
    .unwrap();
    let command = world.last_r_command(is_answer);
    assert!(matches!(
        world.deliver_r_to_w(command),
        Reply::BudgetReceipt(_)
    ));
    match journal::admit_effect(&store, SESSION, Envelope::TOOL_CALL, &mut first).unwrap() {
        journal::Admission::Denied(reason) => {
            assert_eq!(reason, "no more tools for this task");
        }
        other => panic!("the parked effect must see the denial: {other:?}"),
    }
    match journal::admit_effect(&store, SESSION, Envelope::TOOL_CALL, &mut second).unwrap() {
        journal::Admission::Denied(reason) => {
            assert_eq!(reason, "no more tools for this task");
        }
        other => panic!("the sibling parked effect must see the same denial: {other:?}"),
    }
    // A genuinely later automatic effect also sees the denial until the
    // limits change instead of starting a fresh request.
    match journal::admit(&store, SESSION, Envelope::TOOL_CALL).unwrap() {
        journal::Admission::Denied(reason) => {
            assert_eq!(reason, "no more tools for this task");
        }
        other => panic!("a later automatic effect must not start a new request: {other:?}"),
    }
    let _keep = &world.sandbox;
}

#[test]
fn runtime_meter_pauses_while_a_hosted_request_is_pending_and_resumes_after_grant() {
    let world = World::new(envelope(10, 10, 200), envelope(5, 5, 100), Some(100));
    let runtime = || {
        jcode_base::worker_budget::runtime_use(SESSION)
            .unwrap()
            .unwrap()
    };
    assert!(!runtime().paused);
    let request = world.request(delta(0, 0, 25));
    assert!(
        runtime().paused,
        "waiting for the coordinator pauses runtime"
    );
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    decide_remote(
        &world.home_r,
        ADDRESS,
        COORDINATOR,
        &request.id,
        &BudgetDecision::Grant {
            extra: delta(0, 0, 25),
        },
    )
    .unwrap();
    let command = world.last_r_command(is_answer);
    assert!(matches!(
        world.deliver_r_to_w(command),
        Reply::BudgetReceipt(_)
    ));
    assert!(
        runtime().paused,
        "receipt alone does not resume before apply"
    );
    reconcile_for_test(&world.home_w);
    assert!(
        !runtime().paused,
        "decision apply resumes runtime accounting"
    );
    let _keep = &world.sandbox;
}

#[test]
fn grant_refreshes_the_coordinator_envelope_after_an_owner_extension() {
    let world = World::new(envelope(3, 10, 100), envelope(2, 5, 50), None);
    let request = world.request(delta(2, 0, 0));
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    let decision = BudgetDecision::Grant {
        extra: delta(2, 0, 0),
    };
    assert!(decide_remote(&world.home_r, ADDRESS, COORDINATOR, &request.id, &decision).is_err());
    let mut saved = crate::session::Session::create_with_id(COORDINATOR.to_owned(), None, None);
    saved.save_prepared().unwrap();
    jcode_base::worker_budget::extend_worker_budget(COORDINATOR, delta(2, 0, 0)).unwrap();
    decide_remote(&world.home_r, ADDRESS, COORDINATOR, &request.id, &decision)
        .unwrap()
        .expect("the owner's larger envelope now allows the grant");
    let _keep = &world.sandbox;
}

#[test]
fn r_unreachable_keeps_the_request_pending_and_retries_the_same_identity() {
    let world = World::new(envelope(10, 10, 200), envelope(1, 1, 100), Some(100));
    let request = world.request(delta(1, 1, 5));
    let before = outbox::pending_for_test(&Store::new(&world.home_w)).unwrap();
    let queued = before
        .iter()
        .find(|(_, command)| command.op.to_string() == request.id)
        .expect("request waits in the outbox while R is unreachable");
    // A second status check and time passing leave the same identity queued.
    let again = outbox::pending_for_test(&Store::new(&world.home_w)).unwrap();
    assert_eq!(
        again
            .iter()
            .find(|(_, command)| command.op.to_string() == request.id)
            .map(|(_, command)| &command.body),
        Some(&queued.1.body)
    );
    let db = Store::new(&world.home_w).connect().unwrap();
    let status: String = db
        .query_row(
            "SELECT status FROM extension_requests WHERE role='worker'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "pending");
    // R comes back and accepts the same operation.
    let reply = world.deliver_w_to_r();
    assert!(matches!(reply, Reply::BudgetReceipt(_)), "{reply:?}");
    let _keep = &world.sandbox;
}

#[test]
fn grader_uses_envelope_units() {
    assert_eq!(envelope_from_delta(delta(1, 2, 3)), envelope(1, 2, 3));
    assert_eq!(delta_from_envelope(envelope(1, 2, 3)), delta(1, 2, 3));
}
