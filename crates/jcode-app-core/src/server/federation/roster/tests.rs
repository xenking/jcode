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
    assert!(worker.rows(Instant::now()).get("session_worker").is_none());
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
