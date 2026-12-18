use super::extensions::*;
use super::*;
use jcode_federation_types::{
    Command, DaemonId, OpId, Operation, Reply,
    budget::{Credit, CreditId, Envelope, SeatId},
};
use jcode_session_types::budget::{BudgetDecision, BudgetDelta, BudgetRequest};
use jcode_session_types::{SpawnGrant, SpawnLimits};

const R: DaemonId = DaemonId::from_bytes([17; 32]);
const W: DaemonId = DaemonId::from_bytes([18; 32]);
const SEAT: SeatId = SeatId(OpId::from_bytes([21; 16]));
const PARENT: SeatId = SeatId(OpId::from_bytes([29; 16]));
const SESSION: &str = "session_native_ledger_worker";
const ADDRESS: &str = "fox@ai-core";
const COORDINATOR: &str = "session_native_ledger_root";
const LOCAL: &str = "session_native_ledger_local";

fn envelope(requests: u64, tool_calls: u64, runtime_secs: u64) -> Envelope {
    Envelope {
        requests,
        tool_calls,
        runtime_quanta: runtime_secs,
        currency_micros: 0,
    }
}

fn delta(tool_calls: u64) -> BudgetDelta {
    BudgetDelta {
        tool_calls,
        ..Default::default()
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
    fn new(coordinator_tools: u64, initial: Envelope) -> Self {
        Self::with_root(coordinator_tools, initial, false)
    }

    fn root(coordinator_tools: u64, initial: Envelope) -> Self {
        Self::with_root(coordinator_tools, initial, true)
    }

    fn with_root(coordinator_tools: u64, initial: Envelope, root: bool) -> Self {
        let sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let home_r = sandbox.root().join("r");
        let home_w = sandbox.root().join("w");
        let coordinator_envelope = envelope(600, coordinator_tools, 28_800);
        crate::server::harness_listener::federation::spawn::save_coordinator_seat_for_test(
            &home_r,
            SEAT,
            W,
            ADDRESS,
            COORDINATOR,
            initial,
            None,
        );
        spawn_reserve(
            &home_r,
            COORDINATOR,
            PARENT,
            SEAT,
            W,
            coordinator_envelope,
            initial,
        )
        .unwrap();
        spawn_bind(&home_w, SEAT, SESSION, R).unwrap();
        crate::server::harness_listener::federation::spawn::save_host_seat_for_test(
            &home_w,
            SEAT,
            SESSION,
            ADDRESS,
            COORDINATOR,
            R,
        );
        if !root {
            register_coordinator(coordinator_tools);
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

    fn meter(&self) -> jcode_session_types::budget::BudgetMeter {
        jcode_base::worker_budget::worker_budget_meter(COORDINATOR)
            .unwrap()
            .expect("coordinator native ledger row")
    }
}

fn is_answer(action: &BudgetOperation) -> bool {
    matches!(
        action,
        BudgetOperation::Credit { .. } | BudgetOperation::ExtensionDenied { .. }
    )
}

fn register_coordinator(tool_calls: u64) {
    let grant = SpawnGrant {
        limits: SpawnLimits {
            tool_calls: Some(tool_calls),
            ..Default::default()
        },
        ..Default::default()
    };
    jcode_base::worker_budget::register_spawn(COORDINATOR, Some(&grant)).unwrap();
}

fn register_local(tool_calls: u64) -> Option<SpawnGrant> {
    let grant = SpawnGrant {
        limits: SpawnLimits {
            tool_calls: Some(tool_calls),
            ..Default::default()
        },
        ..Default::default()
    };
    jcode_base::worker_budget::register_spawn(LOCAL, Some(&grant)).unwrap()
}

fn local_request(extra: BudgetDelta) -> BudgetRequest {
    let request = BudgetRequest {
        id: format!("local-request-{}", extra.tool_calls),
        worker: LOCAL.into(),
        coordinator: COORDINATOR.into(),
        extra,
        reason: "one more check".into(),
        remaining_work: "finish the task".into(),
    };
    jcode_base::worker_budget::submit(request.clone()).unwrap();
    request
}

fn spawn_balance(
    home: &std::path::Path,
    seat: SeatId,
    amount: Envelope,
    coordinator_envelope: Envelope,
) -> Result<Credit> {
    spawn_reserve(
        home,
        COORDINATOR,
        PARENT,
        seat,
        W,
        coordinator_envelope,
        amount,
    )
}

#[test]
fn remote_spawn_reserve_is_refused_above_the_coordinators_remaining_native_budget() {
    let world = World::new(100, envelope(1, 0, 10));
    for _ in 0..90 {
        jcode_base::worker_budget::admit_tool(COORDINATOR, false).unwrap();
    }
    assert_eq!(world.meter().usage.tool_calls, 90);

    let coordinator_envelope = envelope(600, 100, 28_800);
    let refused = spawn_balance(
        &world.home_r,
        SeatId(OpId::from_bytes([31; 16])),
        envelope(1, 100, 0),
        coordinator_envelope,
    )
    .unwrap_err();
    assert!(
        format!("{refused:#}").contains("grant exceeds the coordinator's remaining budget"),
        "{refused:#}"
    );

    spawn_balance(
        &world.home_r,
        SeatId(OpId::from_bytes([32; 16])),
        envelope(1, 10, 0),
        coordinator_envelope,
    )
    .unwrap();
    let meter = world.meter();
    assert_eq!(meter.usage.tool_calls, 100);
    assert_eq!(meter.tool_call_limit, Some(100));
    assert_eq!(meter.usage.tool_calls, meter.tool_call_limit.unwrap());
    let exhausted = spawn_balance(
        &world.home_r,
        SeatId(OpId::from_bytes([33; 16])),
        envelope(1, 1, 0),
        coordinator_envelope,
    )
    .unwrap_err();
    assert!(
        format!("{exhausted:#}").contains("grant exceeds the coordinator's remaining budget"),
        "{exhausted:#}"
    );
    let _keep = &world.sandbox;
}

#[test]
fn remote_extension_grant_is_refused_above_the_coordinators_remaining_native_budget() {
    let world = World::new(100, envelope(1, 0, 10));
    for _ in 0..90 {
        jcode_base::worker_budget::admit_tool(COORDINATOR, false).unwrap();
    }
    let request = world.request(delta(100));
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));

    let refusal = decide_remote(
        &world.home_r,
        ADDRESS,
        COORDINATOR,
        &request.id,
        &BudgetDecision::Grant { extra: delta(100) },
    )
    .unwrap_err();
    assert!(
        format!("{refusal:#}").contains("grant exceeds the coordinator's remaining budget"),
        "{refusal:#}"
    );
    assert!(pending_wake_for_test(&world.home_r, SEAT).is_some());
    assert_eq!(world.meter().usage.tool_calls, 90);

    let granted = decide_remote(
        &world.home_r,
        ADDRESS,
        COORDINATOR,
        &request.id,
        &BudgetDecision::Grant { extra: delta(10) },
    )
    .unwrap();
    assert!(granted.is_some());
    let meter = world.meter();
    assert_eq!(meter.usage.tool_calls, 100);
    assert_eq!(meter.tool_call_limit, Some(100));
    let _keep = &world.sandbox;
}

#[test]
fn coordinator_limit_is_shared_by_local_and_remote_grants_in_either_order() {
    {
        let world = World::new(10, envelope(1, 0, 10));
        let _local = register_local(10);
        let local = local_request(delta(6));
        jcode_base::worker_budget::decide(
            LOCAL,
            COORDINATOR,
            &local.id,
            &BudgetDecision::Grant { extra: delta(6) },
        )
        .unwrap();
        assert_eq!(world.meter().usage.tool_calls, 6);
        let coordinator_envelope = envelope(600, 10, 28_800);
        let refused = spawn_balance(
            &world.home_r,
            SeatId(OpId::from_bytes([41; 16])),
            envelope(1, 5, 0),
            coordinator_envelope,
        )
        .unwrap_err();
        assert!(
            format!("{refused:#}").contains("remaining budget"),
            "{refused:#}"
        );
        spawn_balance(
            &world.home_r,
            SeatId(OpId::from_bytes([42; 16])),
            envelope(1, 4, 0),
            coordinator_envelope,
        )
        .unwrap();
        assert_eq!(world.meter().usage.tool_calls, 10);
        let _keep = &world.sandbox;
    }
    {
        let world = World::new(10, envelope(1, 0, 10));
        let _local = register_local(10);
        let coordinator_envelope = envelope(600, 10, 28_800);
        spawn_balance(
            &world.home_r,
            SeatId(OpId::from_bytes([43; 16])),
            envelope(1, 6, 0),
            coordinator_envelope,
        )
        .unwrap();
        assert_eq!(world.meter().usage.tool_calls, 6);
        let local = local_request(delta(5));
        let refused = jcode_base::worker_budget::decide(
            LOCAL,
            COORDINATOR,
            &local.id,
            &BudgetDecision::Grant { extra: delta(5) },
        )
        .unwrap_err();
        assert!(
            format!("{refused:#}").contains("remaining budget"),
            "{refused:#}"
        );
        jcode_base::worker_budget::decide(
            LOCAL,
            COORDINATOR,
            &local.id,
            &BudgetDecision::Grant { extra: delta(4) },
        )
        .unwrap();
        assert_eq!(world.meter().usage.tool_calls, 10);
        let _keep = &world.sandbox;
    }
}

#[test]
fn remote_grant_is_charged_once_across_duplicates_and_restart() {
    let world = World::new(10, envelope(1, 0, 10));
    let request = world.request(delta(4));
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    let orphan = jcode_base::worker_budget::charge_remote_grant(
        COORDINATOR,
        "crash-before-commit",
        delta(4),
    )
    .unwrap();
    assert_eq!(orphan, jcode_base::worker_budget::RemoteCharge::Charged);
    assert_eq!(world.meter().usage.tool_calls, 4);
    super::reconcile_native_charges_for_test(&world.home_r).unwrap();
    assert_eq!(
        world.meter().usage.tool_calls,
        0,
        "a restart releases a native charge with no federation credit"
    );
    decide_remote(
        &world.home_r,
        ADDRESS,
        COORDINATOR,
        &request.id,
        &BudgetDecision::Grant { extra: delta(4) },
    )
    .unwrap()
    .expect("the pending request survived the restart");
    assert_eq!(world.meter().usage.tool_calls, 4);
    let credit_id = world.last_r_command(is_answer).op.to_string();
    let replay =
        jcode_base::worker_budget::charge_remote_grant(COORDINATOR, &credit_id, delta(4)).unwrap();
    assert_eq!(
        replay,
        jcode_base::worker_budget::RemoteCharge::AlreadyCharged
    );
    assert_eq!(world.meter().usage.tool_calls, 4);
    let duplicate = decide_remote(
        &world.home_r,
        ADDRESS,
        COORDINATOR,
        &request.id,
        &BudgetDecision::Grant { extra: delta(4) },
    );
    assert!(
        matches!(duplicate, Ok(None)),
        "a repeated grant cannot resolve the same request twice"
    );
    let reopened = Budget {
        store: Store::new(&world.home_r),
        home: world.home_r.clone(),
    };
    assert!(reopened.store.exists().unwrap());
    super::reconcile_native_charges_for_test(&world.home_r).unwrap();
    assert_eq!(world.meter().usage.tool_calls, 4);
    let _keep = &world.sandbox;
}

#[test]
fn unused_credits_are_returned_exactly_once_and_used_credits_stay_charged() {
    {
        let world = World::new(10, envelope(1, 0, 10));
        let coordinator_envelope = envelope(600, 10, 28_800);
        let released = spawn_balance(
            &world.home_r,
            SeatId(OpId::from_bytes([51; 16])),
            envelope(1, 4, 0),
            coordinator_envelope,
        )
        .unwrap();
        let kept = spawn_balance(
            &world.home_r,
            SeatId(OpId::from_bytes([52; 16])),
            envelope(1, 3, 0),
            coordinator_envelope,
        )
        .unwrap();
        assert_eq!(world.meter().usage.tool_calls, 7);
        spawn_release_credit(&world.home_r, released.id).unwrap();
        assert_eq!(world.meter().usage.tool_calls, 3);
        spawn_release_credit(&world.home_r, released.id).unwrap();
        assert_eq!(world.meter().usage.tool_calls, 3);
        spawn_release_credit(&world.home_r, kept.id).unwrap();
        assert_eq!(world.meter().usage.tool_calls, 0);
        let _keep = &world.sandbox;
    }
    {
        let world = World::new(10, envelope(1, 0, 10));
        let coordinator_envelope = envelope(600, 10, 28_800);
        spawn_balance(
            &world.home_r,
            SeatId(OpId::from_bytes([53; 16])),
            envelope(1, 3, 0),
            coordinator_envelope,
        )
        .unwrap();
        let request = world.request(delta(2));
        assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
        decide_remote(
            &world.home_r,
            ADDRESS,
            COORDINATOR,
            &request.id,
            &BudgetDecision::Grant { extra: delta(2) },
        )
        .unwrap()
        .unwrap();
        assert_eq!(world.meter().usage.tool_calls, 5);
        let command = world.last_r_command(is_answer);
        let credit_op = command.op;
        outbox::reject_for_test(
            &Store::new(&world.home_r),
            W,
            credit_op,
            "Unsupported: the seat stopped before the extension credit arrived",
        )
        .unwrap();
        assert_eq!(world.meter().usage.tool_calls, 3);
        outbox::reject_for_test(
            &Store::new(&world.home_r),
            W,
            credit_op,
            "Unsupported: the seat stopped before the extension credit arrived",
        )
        .unwrap();
        assert_eq!(world.meter().usage.tool_calls, 3);
        let _keep = &world.sandbox;
    }
    {
        let world = World::new(10, envelope(1, 0, 10));
        let request = world.request(delta(2));
        assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
        decide_remote(
            &world.home_r,
            ADDRESS,
            COORDINATOR,
            &request.id,
            &BudgetDecision::Grant { extra: delta(2) },
        )
        .unwrap()
        .unwrap();
        let command = world.last_r_command(is_answer);
        assert!(matches!(
            world.deliver_r_to_w(command),
            Reply::BudgetReceipt(_)
        ));
        crate::server::harness_listener::federation::spawn::mark_host_stopped_for_test(
            &world.home_w,
            SESSION,
        );
        assert_eq!(world.meter().usage.tool_calls, 2);
        let _keep = &world.sandbox;
    }
    {
        let world = World::new(10, envelope(1, 0, 10));
        let coordinator_envelope = envelope(600, 10, 28_800);
        let credit = spawn_balance(
            &world.home_r,
            SeatId(OpId::from_bytes([54; 16])),
            envelope(1, 4, 0),
            coordinator_envelope,
        )
        .unwrap();
        let store = Store::new(&world.home_r);
        store
            .commit(|db| {
                let mut tree = super::store::tree(db)?;
                tree.seal_unused(credit.id)?;
                super::store::save_tree(db, &tree)?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            world.meter().usage.tool_calls,
            4,
            "the federation release committed before the native release crashed"
        );
        super::reconcile_native_charges_for_test(&world.home_r).unwrap();
        assert_eq!(world.meter().usage.tool_calls, 0);
        let _keep = &world.sandbox;
    }
}

#[test]
fn root_coordinator_without_native_ledger_spawns_and_extends_as_before() {
    let world = World::root(10, envelope(1, 0, 10));
    let coordinator_envelope = envelope(600, 600, 28_800);
    spawn_balance(
        &world.home_r,
        SeatId(OpId::from_bytes([61; 16])),
        envelope(1, 5, 0),
        coordinator_envelope,
    )
    .unwrap();
    let request = world.request(delta(2));
    assert!(matches!(world.deliver_w_to_r(), Reply::BudgetReceipt(_)));
    decide_remote(
        &world.home_r,
        ADDRESS,
        COORDINATOR,
        &request.id,
        &BudgetDecision::Grant { extra: delta(2) },
    )
    .unwrap()
    .expect("a root coordinator grants without a native ledger");
    assert!(
        jcode_base::worker_budget::worker_budget_meter(COORDINATOR)
            .unwrap()
            .is_none()
    );
    assert!(
        !world
            .sandbox
            .root()
            .join(jcode_base::worker_budget::LEDGER_FILENAME)
            .exists(),
        "the root path writes no native ledger"
    );
    let _keep = &world.sandbox;
}
