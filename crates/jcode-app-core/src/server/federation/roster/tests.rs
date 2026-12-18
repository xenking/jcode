use super::super::wire::{
    OpId,
    roster::{SeatEvent, StopProof, StopSeat},
};
use super::*;
use crate::protocol::swarm_roster::{
    CursorRange, RosterLifecycle, RosterLink, RosterPath, RosterRow, RosterStop,
};
use std::{path::Path, time::Duration};

const ROOT: DaemonId = DaemonId::from_bytes([1; 32]);
const WORKER: DaemonId = DaemonId::from_bytes([2; 32]);
const SEAT: SeatId = SeatId(OpId::from_bytes([3; 16]));

fn binding() -> SeatBinding {
    SeatBinding {
        seat: SEAT,
        coordinator: "session_root".parse().unwrap(),
        executor: "session_worker".parse().unwrap(),
    }
}

fn open(path: &Path, role: Role) -> Arc<Roster> {
    let (role, peer, address) = match role {
        Role::Observe => ("observe", WORKER, "fox@worker"),
        Role::Execute => ("execute", ROOT, "root@coordinator session_operator"),
    };
    std::fs::write(
        path.join("roster-seats"),
        format!(
            "{role} {} session_root session_worker {peer} {address}\n",
            SEAT.0
        ),
    )
    .unwrap();
    let roster = Roster::new(path.to_owned());
    roster.refresh_bindings().unwrap();
    roster
}

fn row(roster: &Roster, owner: &str, now: Instant) -> RosterRow {
    roster.rows(now).remove(owner).unwrap().remove(0)
}

fn root_row(roster: &Roster) -> RosterRow {
    row(roster, "session_root", Instant::now())
}

fn receive(roster: &Roster, cursor: u64, lifecycle: SeatLifecycle) -> bool {
    roster
        .ingest(
            WORKER,
            &binding(),
            RosterReply::Event(SeatEvent {
                cursor: Cursor(cursor),
                lifecycle,
            }),
            PathKind::Direct,
        )
        .unwrap()
}

#[test]
fn link_deadline_changes_liveness_not_the_execution() {
    let dir = tempfile::tempdir().unwrap();
    let root = open(dir.path(), Role::Observe);
    assert!(!receive(&root, 1, SeatLifecycle::Running));
    let connected = root_row(&root);
    assert_eq!(connected.link, RosterLink::Connected);
    assert_eq!(connected.path, Some(RosterPath::Direct));
    let cut = row(
        &root,
        "session_root",
        Instant::now() + Duration::from_secs(5),
    );
    assert_eq!(cut.link, RosterLink::Unreachable);
    assert_eq!(cut.execution, connected.execution);
    assert_eq!(cut.last_seen_unix_ms, connected.last_seen_unix_ms);
    assert!(cut.last_seen_unix_ms.is_some());
    assert!(cut.stop.is_none());

    root.ingest(
        WORKER,
        &binding(),
        RosterReply::Pulse { head: Cursor(1) },
        PathKind::Relayed,
    )
    .unwrap();
    let reconnected = root_row(&root);
    assert_eq!(reconnected.link, RosterLink::Connected);
    assert_eq!(reconnected.path, Some(RosterPath::Relayed));
    assert_eq!(reconnected.execution, connected.execution);
    assert!(reconnected.stop.is_none());
}

#[test]
fn snapshot_repairs_visible_gap_without_zeroing_last_known_phase() {
    let dir = tempfile::tempdir().unwrap();
    let root = open(dir.path(), Role::Observe);
    assert!(!receive(&root, 1, SeatLifecycle::Running));
    assert!(receive(&root, 4, SeatLifecycle::Completed));
    let stale = root_row(&root);
    assert_eq!(stale.gap, Some(CursorRange { first: 2, last: 3 }));
    let execution = stale.execution.unwrap();
    assert_eq!(execution.lifecycle, RosterLifecycle::Running);
    assert_eq!(execution.source_cursor, 1);

    let worker_dir = tempfile::tempdir().unwrap();
    let worker = open(worker_dir.path(), Role::Execute);
    for lifecycle in [
        SeatLifecycle::Running,
        SeatLifecycle::Waiting,
        SeatLifecycle::Running,
        SeatLifecycle::Completed,
    ] {
        worker.note_hosted_phase(SEAT, lifecycle).unwrap();
    }
    let Reply::Roster(snapshot @ RosterReply::Snapshot { .. }) =
        worker.handle(ROOT, RosterRequest::Snapshot { binding: binding() })
    else {
        panic!("executor did not serve a snapshot for the bound coordinator");
    };
    assert!(
        !root
            .ingest(WORKER, &binding(), snapshot, PathKind::Direct)
            .unwrap()
    );
    let repaired = root_row(&root);
    assert_eq!(
        repaired.history_hole,
        Some(CursorRange { first: 2, last: 3 })
    );
    assert_eq!(repaired.gap, None);
    let latest = repaired.execution.unwrap();
    assert_eq!(latest.lifecycle, RosterLifecycle::Completed);
    assert_eq!(latest.source_cursor, 4);
}

#[test]
fn observer_replays_and_follows_a_burst_without_requesting_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let root = open(dir.path(), Role::Observe);
    let worker_dir = tempfile::tempdir().unwrap();
    let worker = open(worker_dir.path(), Role::Execute);
    worker.note_hosted_phase(SEAT, SeatLifecycle::Idle).unwrap();
    let (replay, mut live) = worker.hosted_events(ROOT, &binding(), Cursor(0)).unwrap();
    worker
        .note_hosted_phase(SEAT, SeatLifecycle::Running)
        .unwrap();
    worker
        .note_hosted_phase(SEAT, SeatLifecycle::Waiting)
        .unwrap();
    for event in replay
        .into_iter()
        .chain([live.try_recv().unwrap(), live.try_recv().unwrap()])
    {
        assert!(
            !root
                .ingest(
                    WORKER,
                    &binding(),
                    RosterReply::Event(event),
                    PathKind::Direct
                )
                .unwrap()
        );
    }
    assert_eq!(root_row(&root).execution.unwrap().source_cursor, 3);
    assert_eq!(root_row(&root).history_hole, None);
}

#[test]
fn executor_restart_does_not_publish_a_cached_running_status_as_current() {
    let dir = tempfile::tempdir().unwrap();
    let worker = open(dir.path(), Role::Execute);
    worker
        .note_hosted_phase(SEAT, SeatLifecycle::Running)
        .unwrap();
    drop(worker);
    let worker = open(dir.path(), Role::Execute);
    assert!(matches!(
        worker.hosted_event(ROOT, &binding()),
        Err(Refusal {
            kind: RefusalKind::Unavailable,
            ..
        })
    ));
    worker.note_hosted_phase(SEAT, SeatLifecycle::Idle).unwrap();
    let (events, _) = worker.hosted_events(ROOT, &binding(), Cursor(0)).unwrap();
    assert_eq!(
        events,
        [SeatEvent {
            cursor: Cursor(2),
            lifecycle: SeatLifecycle::Idle
        }]
    );
}

#[test]
fn out_of_order_replay_converges_to_the_same_roster() {
    let ordered_dir = tempfile::tempdir().unwrap();
    let shuffled_dir = tempfile::tempdir().unwrap();
    let ordered = open(ordered_dir.path(), Role::Observe);
    let shuffled = open(shuffled_dir.path(), Role::Observe);
    let events = [
        SeatLifecycle::Idle,
        SeatLifecycle::Running,
        SeatLifecycle::Completed,
    ];
    for (roster, order) in [(&ordered, [1, 2, 3]), (&shuffled, [3, 1, 2])] {
        for cursor in order {
            receive(roster, cursor, events[cursor as usize - 1]);
        }
    }
    let mut ordered = root_row(&ordered);
    let mut shuffled = root_row(&shuffled);
    ordered.last_seen_unix_ms = None;
    shuffled.last_seen_unix_ms = None;
    assert_eq!(ordered, shuffled);
    assert_eq!(shuffled.gap, None);
    assert_eq!(shuffled.execution.unwrap().source_cursor, 3);
}

#[test]
fn stop_pending_persists_and_only_executor_proof_closes_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = open(dir.path(), Role::Observe);
    receive(&root, 1, SeatLifecycle::Idle);
    assert!(root.stop_from("session_stranger", "fox@worker").is_none());
    assert!(matches!(
        root.stop_from("session_root", "fox@worker"),
        Some(Ok(StopAcceptance::Pending { host })) if host == "worker"
    ));
    assert_eq!(root_row(&root).stop, Some(RosterStop::Pending));
    drop(root);

    let root = open(dir.path(), Role::Observe);
    assert_eq!(root_row(&root).stop, Some(RosterStop::Pending));
    receive(&root, 2, SeatLifecycle::Completed);
    assert_eq!(root_row(&root).stop, Some(RosterStop::Pending));
    let proof = StopProof {
        op: OpId::from_bytes([9; 16]),
    };
    let stopped = RosterReply::Event(SeatEvent {
        cursor: Cursor(3),
        lifecycle: SeatLifecycle::Stopped { proof },
    });
    assert!(
        root.ingest(ROOT, &binding(), stopped, PathKind::Direct)
            .is_err()
    );
    assert_eq!(root_row(&root).stop, Some(RosterStop::Pending));
    root.ingest(WORKER, &binding(), stopped, PathKind::Direct)
        .unwrap();
    assert!(matches!(
        root.stop_from("session_root", "fox@worker"),
        Some(Ok(StopAcceptance::Confirmed))
    ));
    let stopped = root_row(&root);
    assert_eq!(stopped.stop, None);
    assert_eq!(
        stopped.execution.unwrap().lifecycle,
        RosterLifecycle::Stopped {
            proof_op: proof.op.to_string()
        }
    );
}

#[test]
fn executor_retries_return_same_proof_and_do_not_advance_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let worker = open(dir.path(), Role::Execute);
    worker
        .note_hosted_phase(SEAT, SeatLifecycle::Running)
        .unwrap();
    let op = OpId::from_bytes([6; 16]);
    let stop = StopSeat {
        op,
        binding: binding(),
    };
    assert!(matches!(
        worker.receive_stop(WORKER, stop.clone()),
        Err(Refusal {
            kind: RefusalKind::NotVisible,
            ..
        })
    ));
    for _ in 0..2 {
        assert_eq!(
            worker.receive_stop(ROOT, stop.clone()).unwrap(),
            RosterReply::StopAccepted
        );
    }
    let pending = row(&worker, "session_operator", Instant::now());
    assert_eq!(pending.stop, Some(RosterStop::Pending));
    assert_eq!(
        pending.execution.unwrap().lifecycle,
        RosterLifecycle::Running
    );
    worker
        .record_local_completion(&["session_worker".into()])
        .unwrap();
    let proof = worker.hosted_event(ROOT, &binding()).unwrap().unwrap();
    drop(worker);
    let worker = open(dir.path(), Role::Execute);
    assert_eq!(
        worker.receive_stop(ROOT, stop).unwrap(),
        RosterReply::StopAccepted
    );
    assert_eq!(worker.hosted_event(ROOT, &binding()).unwrap(), Some(proof));
    assert_eq!(proof.cursor, Cursor(2));
    assert_eq!(
        proof.lifecycle,
        SeatLifecycle::Stopped {
            proof: StopProof { op }
        }
    );
}

#[test]
fn local_subtree_completion_proves_bound_executor_stop_without_an_inbound_request() {
    let dir = tempfile::tempdir().unwrap();
    let worker = open(dir.path(), Role::Execute);
    worker
        .note_hosted_phase(SEAT, SeatLifecycle::Running)
        .unwrap();
    worker
        .record_local_completion(&["session_ancestor".into()])
        .unwrap();
    assert_eq!(
        worker
            .hosted_event(ROOT, &binding())
            .unwrap()
            .unwrap()
            .lifecycle,
        SeatLifecycle::Running
    );
    worker
        .record_local_completion(&["session_ancestor".into(), "session_worker".into()])
        .unwrap();
    let stopped = worker.hosted_event(ROOT, &binding()).unwrap().unwrap();
    assert!(matches!(stopped.lifecycle, SeatLifecycle::Stopped { .. }));
    assert_eq!(stopped.cursor, Cursor(2));
    let root_dir = tempfile::tempdir().unwrap();
    let root = open(root_dir.path(), Role::Observe);
    receive(&root, 1, SeatLifecycle::Running);
    assert!(!receive(&root, 2, stopped.lifecycle));
    assert!(matches!(
        root_row(&root).execution.unwrap().lifecycle,
        RosterLifecycle::Stopped { .. }
    ));
}

#[test]
fn only_the_designated_executor_side_owner_can_queue_a_local_stop() {
    let dir = tempfile::tempdir().unwrap();
    let worker = open(dir.path(), Role::Execute);
    worker.note_hosted_phase(SEAT, SeatLifecycle::Idle).unwrap();
    let target = format!("seat:{}", SEAT.0);
    assert!(worker.stop_from("session_worker", &target).is_none());
    assert!(!worker.rows(Instant::now()).contains_key("session_worker"));
    worker
        .stop_from("session_operator", &target)
        .unwrap()
        .unwrap();
    let local = row(&worker, "session_operator", Instant::now());
    assert_eq!(local.stop, Some(RosterStop::Pending));
    assert_eq!(local.coordinator.as_deref(), Some("root@coordinator"));
    assert!(local.hosted_here);
    assert_eq!(local.execution.unwrap().lifecycle, RosterLifecycle::Idle);
}

fn budget_binding(temp: &Path, session: &str) -> (SeatId, DaemonId) {
    super::super::register_bound_session(temp, session);
    let db = rusqlite::Connection::open(temp.join("federation/budgets.sqlite3")).unwrap();
    let (seat, root): (String, String) = db
        .query_row(
            "SELECT seat, root FROM bindings WHERE session=?1",
            [session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    (SeatId(seat.parse().unwrap()), root.parse().unwrap())
}

fn bound_seat(seat: SeatId) -> SeatBinding {
    SeatBinding {
        seat,
        coordinator: "session_root".parse().unwrap(),
        executor: "session_finch".parse().unwrap(),
    }
}

#[test]
fn a_parked_bound_seat_keeps_its_running_roster_lifecycle_across_a_grant() {
    use jcode_federation_types::{
        Command, Operation, Refusal, Request,
        budget::{BudgetOperation, Credit, CreditId, Envelope, UsageCheckpoint},
    };
    use std::time::{Duration, Instant};

    const WORKER: DaemonId = DaemonId::from_bytes([8; 32]);
    let _env = crate::storage::lock_test_env();
    let temp = tempfile::tempdir().unwrap();
    let previous = jcode_env::var_os("JCODE_HOME");
    crate::env::set_var("JCODE_HOME", temp.path());
    let (seat, root) = budget_binding(temp.path(), "session_finch");
    let binding = bound_seat(seat);

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let federation_dir = temp.path().join("federation");
            std::fs::write(
                federation_dir.join("roster-seats"),
                format!(
                    "execute {} session_root session_finch {root} root@coordinator\n",
                    seat.0
                ),
            )
            .unwrap();
            let worker = Roster::new(federation_dir);
            worker.refresh_bindings().unwrap();
            worker
                .note_hosted_phase(seat, SeatLifecycle::Running)
                .unwrap();
            let running = worker.hosted_event(root, &binding).unwrap().unwrap();

            let observer_dir = tempfile::tempdir().unwrap();
            std::fs::write(
                observer_dir.path().join("roster-seats"),
                format!(
                    "observe {} session_root session_finch {WORKER} fox@worker\n",
                    seat.0
                ),
            )
            .unwrap();
            let coordinator = Roster::new(observer_dir.path().to_owned());
            coordinator.refresh_bindings().unwrap();
            coordinator
                .ingest(
                    WORKER,
                    &binding,
                    RosterReply::Event(running),
                    PathKind::Direct,
                )
                .unwrap();
            let execution = |coordinator: &Roster| {
                coordinator
                    .rows(Instant::now())
                    .remove("session_root")
                    .unwrap()
                    .remove(0)
                    .execution
                    .unwrap()
            };
            assert_eq!(execution(&coordinator).lifecycle, RosterLifecycle::Running);
            assert_eq!(execution(&coordinator).source_cursor, 1);

            let (outbox, mut outgoing) = super::super::request::Outbox::channel();
            let budget = super::super::budget::Budget::start(temp.path(), outbox).unwrap();
            let mut parked = tokio::spawn(super::super::BudgetEffect::provider(
                "session_finch",
                std::future::pending::<()>(),
            ));
            let sent = tokio::time::timeout(Duration::from_secs(5), outgoing.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(sent.peer, root);
            let Request::Command(command) = sent.request.clone() else {
                panic!("parked admission did not send a budget command");
            };
            match &command.body {
                Operation::Budget(BudgetOperation::RequestBudget {
                    seat: requested_seat,
                    amount,
                    ..
                }) => {
                    assert_eq!(*requested_seat, seat);
                    assert_eq!(*amount, Envelope::REQUEST);
                }
                other => panic!("parked admission sent {other:?}"),
            }
            sent.reply
                .send(Ok(Reply::Refused(Refusal::new(
                    RefusalKind::NotVisible,
                    "root not present in this test",
                ))))
                .unwrap();
            assert!(!parked.is_finished());
            assert_eq!(worker.hosted_event(root, &binding).unwrap(), Some(running));
            assert_eq!(execution(&coordinator).lifecycle, RosterLifecycle::Running);
            assert_eq!(execution(&coordinator).source_cursor, 1);

            let credit_op = OpId::from_bytes([41; 16]);
            let action = BudgetOperation::Credit {
                credit: Credit {
                    id: CreditId(credit_op),
                    seat,
                    amount: Envelope::REQUEST,
                },
                request: None,
            };
            let grant = Command {
                op: credit_op,
                body: Operation::Budget(action.clone()),
                pull_timeout_ms: None,
            };
            assert!(matches!(
                budget.command(root, grant, action),
                Reply::BudgetReceipt(_)
            ));
            let permit = tokio::time::timeout(Duration::from_secs(10), &mut parked)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            permit.finish(true);
            assert_eq!(worker.hosted_event(root, &binding).unwrap(), Some(running));
            assert_eq!(execution(&coordinator).lifecycle, RosterLifecycle::Running);
            assert_eq!(execution(&coordinator).source_cursor, 1);
            let db =
                rusqlite::Connection::open(temp.path().join("federation/budgets.sqlite3")).unwrap();
            let usage: UsageCheckpoint = serde_json::from_str(
                &db.query_row("SELECT usage FROM credits", [], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap(),
            )
            .unwrap();
            assert_eq!(usage.settled, Envelope::REQUEST);
            if let Some(previous) = previous {
                crate::env::set_var("JCODE_HOME", previous);
            } else {
                crate::env::remove_var("JCODE_HOME");
            }
        });
}

#[tokio::test]
async fn a_stop_of_a_bound_seat_publishes_proof_and_leaves_the_budget_reserved() {
    use jcode_federation_types::{
        Command, Operation,
        budget::{BudgetOperation, Credit, CreditId, Envelope},
    };
    use std::time::Instant;

    const WORKER: DaemonId = DaemonId::from_bytes([8; 32]);
    let temp = tempfile::tempdir().unwrap();
    let (seat, root) = budget_binding(temp.path(), "session_finch");
    let binding = bound_seat(seat);

    let (outbox, _outgoing) = super::super::request::Outbox::channel();
    let budget = super::super::budget::Budget::start(temp.path(), outbox).unwrap();
    let credit_op = OpId::from_bytes([51; 16]);
    let action = BudgetOperation::Credit {
        credit: Credit {
            id: CreditId(credit_op),
            seat,
            amount: Envelope::REQUEST,
        },
        request: None,
    };
    let grant = Command {
        op: credit_op,
        body: Operation::Budget(action.clone()),
        pull_timeout_ms: None,
    };
    assert!(matches!(
        budget.command(root, grant, action),
        Reply::BudgetReceipt(_)
    ));
    let totals = || -> (String, i64) {
        let db =
            rusqlite::Connection::open(temp.path().join("federation/budgets.sqlite3")).unwrap();
        let usage: String = db
            .query_row(
                "SELECT usage FROM credits WHERE id=?1",
                [credit_op.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let bound: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM bindings WHERE session='session_finch'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        (usage, bound)
    };
    let before = totals();

    let work_dir = temp.path().join("federation");
    std::fs::write(
        work_dir.join("roster-seats"),
        format!(
            "execute {} session_root session_finch {root} root@coordinator\n",
            seat.0
        ),
    )
    .unwrap();
    let worker = Roster::new(work_dir);
    worker.refresh_bindings().unwrap();
    worker
        .note_hosted_phase(seat, SeatLifecycle::Running)
        .unwrap();
    let running = worker.hosted_event(root, &binding).unwrap().unwrap();
    let stop_op = OpId::from_bytes([52; 16]);
    assert_eq!(
        worker
            .receive_stop(
                root,
                StopSeat {
                    op: stop_op,
                    binding: binding.clone(),
                },
            )
            .unwrap(),
        RosterReply::StopAccepted
    );
    worker
        .record_local_completion(&["session_finch".into()])
        .unwrap();
    let stopped = worker.hosted_event(root, &binding).unwrap().unwrap();
    assert_eq!(
        stopped.lifecycle,
        SeatLifecycle::Stopped {
            proof: StopProof { op: stop_op }
        }
    );
    assert_eq!(totals(), before);

    let observer_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        observer_dir.path().join("roster-seats"),
        format!(
            "observe {} session_root session_finch {WORKER} fox@worker\n",
            seat.0
        ),
    )
    .unwrap();
    let coordinator = Roster::new(observer_dir.path().to_owned());
    coordinator.refresh_bindings().unwrap();
    coordinator
        .ingest(
            WORKER,
            &binding,
            RosterReply::Event(running),
            PathKind::Direct,
        )
        .unwrap();
    coordinator
        .ingest(
            WORKER,
            &binding,
            RosterReply::Event(SeatEvent {
                cursor: Cursor(2),
                lifecycle: stopped.lifecycle,
            }),
            PathKind::Direct,
        )
        .unwrap();
    let row = coordinator
        .rows(Instant::now())
        .remove("session_root")
        .unwrap()
        .remove(0);
    assert_eq!(
        row.execution.unwrap().lifecycle,
        RosterLifecycle::Stopped {
            proof_op: stop_op.to_string()
        }
    );
}

#[test]
fn a_stop_op_is_claimed_for_its_peer_and_refused_for_another_seat() {
    let dir = tempfile::tempdir().unwrap();
    let other = SeatId(OpId::from_bytes([4; 16]));
    std::fs::write(
        dir.path().join("roster-seats"),
        format!(
            "execute {} session_root session_worker {ROOT} root@coordinator\n\
             execute {} session_root_two session_other {ROOT} root@coordinator\n",
            SEAT.0, other.0
        ),
    )
    .unwrap();
    let worker = Roster::new(dir.path().to_owned());
    worker.refresh_bindings().unwrap();
    worker
        .note_hosted_phase(SEAT, SeatLifecycle::Running)
        .unwrap();
    worker
        .note_hosted_phase(other, SeatLifecycle::Running)
        .unwrap();
    let op = OpId::from_bytes([7; 16]);
    let stop = StopSeat {
        op,
        binding: binding(),
    };
    assert_eq!(
        worker.receive_stop(ROOT, stop.clone()).unwrap(),
        RosterReply::StopAccepted
    );
    assert!(worker.uses_stop_op(ROOT, op));
    assert!(!worker.uses_stop_op(WORKER, op));
    let other_binding = SeatBinding {
        seat: other,
        coordinator: "session_root_two".parse().unwrap(),
        executor: "session_other".parse().unwrap(),
    };
    assert!(matches!(
        worker.receive_stop(
            ROOT,
            StopSeat {
                op,
                binding: other_binding.clone()
            }
        ),
        Err(Refusal {
            kind: RefusalKind::OpConflict,
            ..
        })
    ));
    let coalesced = OpId::from_bytes([8; 16]);
    assert_eq!(
        worker
            .receive_stop(
                ROOT,
                StopSeat {
                    op: coalesced,
                    binding: binding()
                }
            )
            .unwrap(),
        RosterReply::StopAccepted
    );
    assert!(worker.uses_stop_op(ROOT, coalesced));
    assert!(matches!(
        worker.receive_stop(
            ROOT,
            StopSeat {
                op: coalesced,
                binding: other_binding
            }
        ),
        Err(Refusal {
            kind: RefusalKind::OpConflict,
            ..
        })
    ));
    assert_eq!(
        worker.receive_stop(ROOT, stop).unwrap(),
        RosterReply::StopAccepted
    );
}

#[test]
fn stop_op_claims_outlive_removed_bindings() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("roster-seats"),
        format!(
            "execute {} session_root session_worker {ROOT} root@coordinator\n",
            SEAT.0
        ),
    )
    .unwrap();
    let worker = Roster::new(dir.path().to_owned());
    worker.refresh_bindings().unwrap();
    worker
        .note_hosted_phase(SEAT, SeatLifecycle::Running)
        .unwrap();
    let op = OpId::from_bytes([9; 16]);
    assert_eq!(
        worker
            .receive_stop(
                ROOT,
                StopSeat {
                    op,
                    binding: binding()
                }
            )
            .unwrap(),
        RosterReply::StopAccepted
    );
    std::fs::write(dir.path().join("roster-seats"), "").unwrap();
    worker.refresh_bindings().unwrap();
    assert!(worker.uses_stop_op(ROOT, op));

    let restarted = Roster::new(dir.path().to_owned());
    restarted.refresh_bindings().unwrap();
    assert!(restarted.uses_stop_op(ROOT, op));
    assert!(!restarted.uses_stop_op(WORKER, op));

    let other = SeatId(OpId::from_bytes([10; 16]));
    std::fs::write(
        dir.path().join("roster-seats"),
        format!(
            "execute {} session_root_two session_other {ROOT} root@coordinator\n",
            other.0
        ),
    )
    .unwrap();
    restarted.refresh_bindings().unwrap();
    restarted
        .note_hosted_phase(other, SeatLifecycle::Running)
        .unwrap();
    let other_binding = SeatBinding {
        seat: other,
        coordinator: "session_root_two".parse().unwrap(),
        executor: "session_other".parse().unwrap(),
    };
    assert!(matches!(
        restarted.receive_stop(
            ROOT,
            StopSeat {
                op,
                binding: other_binding
            }
        ),
        Err(Refusal {
            kind: RefusalKind::OpConflict,
            ..
        })
    ));
}

#[test]
fn observe_binding_tools_reach_the_row_and_legacy_lines_stay_valid() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("roster-seats"),
        format!(
            "observe {} session_root session_worker {WORKER} fox@worker tools=[\"read\",\"mcp__files__read\"]\n",
            SEAT.0
        ),
    )
    .unwrap();
    let roster = Roster::new(dir.path().to_owned());
    roster.refresh_bindings().unwrap();
    assert_eq!(
        root_row(&roster).tools,
        Some(vec!["read".into(), "mcp__files__read".into()])
    );

    let legacy = tempfile::tempdir().unwrap();
    std::fs::write(
        legacy.path().join("roster-seats"),
        format!(
            "observe {} session_root session_worker {WORKER} fox@worker\n",
            SEAT.0
        ),
    )
    .unwrap();
    let roster = Roster::new(legacy.path().to_owned());
    roster.refresh_bindings().unwrap();
    assert_eq!(root_row(&roster).tools, None);
}
