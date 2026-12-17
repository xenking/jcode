use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use jcode_federation_types::{
    DaemonId, MessageId, OpId, Operation, Receipt, Refusal, RefusalKind, Reply, Request, SeatId,
    SessionKey,
    budget::{BudgetOperation, BudgetReceipt, BudgetResult, Envelope},
    spawn::{
        AttemptId, ChildSpawned, CommitRequest, LeaseChallenge, Placement, PrepareRequest,
        SpawnCommand, SpawnOperation, SpawnOutcome, SpawnReceipt, SpawnRefusalKind, SpawnReply,
        StopReport, StopRequest, WorkerReport,
    },
};

use super::enroll;
use super::hosted::{Hosted, WorkerRuntime};
use super::model::ModelRequest;
use super::remote::{Coordinator, SpawnSpec, StopOutcome, Transport};
use super::store::{CoordinatorSeat, RemoteState, SeatBody, Store};
use super::write_roster_line;
use crate::protocol::swarm_roster::{Execution, RosterLifecycle, RosterLink, RosterRow};
use crate::server::harness_listener::federation::roster::Roster;

const R: DaemonId = DaemonId::from_bytes([1; 32]);
const W: DaemonId = DaemonId::from_bytes([2; 32]);
const W2: DaemonId = DaemonId::from_bytes([3; 32]);

#[derive(Default)]
struct FakeRuntime {
    created: Mutex<Vec<String>>,
    stopped: Mutex<Vec<String>>,
    starts: Mutex<Vec<String>>,
    grandchild: bool,
}

impl WorkerRuntime for FakeRuntime {
    fn model_request(&self, requested: Option<String>) -> ModelRequest {
        ModelRequest {
            requested,
            offered: vec!["fake-model".into(), "other".into()],
            default: Some("fake-model".into()),
        }
    }

    fn ensure_session(
        &self,
        _seat: &super::store::HostSeat,
        session: &SessionKey,
        _prompt: &str,
    ) -> anyhow::Result<()> {
        let mut created = self.created.lock().unwrap();
        if !created.iter().any(|known| known == session.as_str()) {
            created.push(session.to_string());
        }
        Ok(())
    }

    fn stop_tree(&self, session: &SessionKey, _subtree: bool) -> anyhow::Result<Vec<SessionKey>> {
        self.stopped.lock().unwrap().push(session.to_string());
        let mut out = vec![session.clone()];
        if self.grandchild {
            out.push("session_grandchild".parse().unwrap());
        }
        Ok(out)
    }

    fn write_execute_binding(&self, _seat: &super::store::HostSeat) {}
    fn bind_budget(
        &self,
        _seat: &super::store::HostSeat,
        _session: &SessionKey,
        _root: DaemonId,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    fn roster_waiting(&self, _seat: &super::store::HostSeat, _restart: bool) -> bool {
        true
    }
    fn roster_stopped(&self, _seat: &super::store::HostSeat, _op: OpId) {}
    fn start_first_turn(
        &self,
        _seat: &super::store::HostSeat,
        session: &SessionKey,
        _prompt: &str,
    ) {
        self.starts.lock().unwrap().push(session.to_string());
    }
    fn resume_wakes(&self, _session: &SessionKey) {}
    fn mark_restarted(&self, _seat: &super::store::HostSeat) {}
}

struct Loopback {
    hosts: Mutex<HashMap<DaemonId, Arc<Hosted>>>,
    fail: std::sync::atomic::AtomicBool,
}

impl Loopback {
    fn new(hosts: HashMap<DaemonId, Arc<Hosted>>) -> Self {
        Self {
            hosts: Mutex::new(hosts),
            fail: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn cut(&self) {
        self.fail.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn restore(&self) {
        self.fail.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Transport for Loopback {
    fn request(
        &self,
        peer: DaemonId,
        request: Request,
    ) -> futures::future::BoxFuture<'_, anyhow::Result<Reply>> {
        Box::pin(async move {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("link cut");
            }
            match request {
                Request::Spawn(command) => {
                    let host = self
                        .hosts
                        .lock()
                        .unwrap()
                        .get(&peer)
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("no host {peer}"))?;
                    Ok(Reply::Spawn(host.handle(R, command)))
                }
                Request::SpawnLease(_) => Ok(Reply::Refused(Refusal::new(
                    RefusalKind::Unsupported,
                    "no lease in loopback",
                ))),
                Request::Command(command) => match &command.body {
                    Operation::Budget(BudgetOperation::ReduceCredit { .. }) => {
                        let payload = command.body.digest()?;
                        Ok(Reply::BudgetReceipt(BudgetReceipt {
                            receipt: Receipt {
                                op: command.op,
                                payload,
                                message: MessageId::derive(peer, command.op),
                            },
                            result: BudgetResult::GrantChanged,
                        }))
                    }
                    _ => Ok(Reply::Refused(Refusal::new(
                        RefusalKind::Unsupported,
                        "unsupported",
                    ))),
                },
                _ => Ok(Reply::Refused(Refusal::new(
                    RefusalKind::Unsupported,
                    "unsupported",
                ))),
            }
        })
    }
}

/// Wraps the loopback transport and answers forwarded report requests for
/// `forward_peer`, recording that the owner daemon was contacted.
struct ReportForwarding {
    inner: Arc<Loopback>,
    forward_peer: DaemonId,
    seen: Mutex<Vec<(DaemonId, SpawnOperation)>>,
}

impl Transport for ReportForwarding {
    fn request(
        &self,
        peer: DaemonId,
        request: Request,
    ) -> futures::future::BoxFuture<'_, anyhow::Result<Reply>> {
        match request {
            Request::Spawn(command) if matches!(command.body, SpawnOperation::Report(_)) => {
                let forwarded = peer == self.forward_peer;
                if forwarded {
                    self.seen.lock().unwrap().push((peer, command.body.clone()));
                }
                Box::pin(async move {
                    if !forwarded {
                        return Ok(Reply::Spawn(SpawnReply::Refused(
                            jcode_federation_types::spawn::SpawnRefusal::new(
                                SpawnRefusalKind::NotVisible,
                                "unexpected report peer",
                            ),
                        )));
                    }
                    Ok(Reply::Spawn(SpawnReply::Receipt(SpawnReceipt {
                        op: command.op,
                        payload: command.digest()?,
                        outcome: SpawnOutcome::Reported,
                    })))
                })
            }
            other => self.inner.request(peer, other),
        }
    }
}

/// Records each request and answers a nested child stop with its proof.
struct NestedRelay {
    attempt: AttemptId,
    seat: SeatId,
    session: SessionKey,
    seen: Mutex<Vec<(DaemonId, SpawnOperation)>>,
}

impl Transport for NestedRelay {
    fn request(
        &self,
        peer: DaemonId,
        request: Request,
    ) -> futures::future::BoxFuture<'_, anyhow::Result<Reply>> {
        Box::pin(async move {
            match request {
                Request::Spawn(command) => {
                    self.seen.lock().unwrap().push((peer, command.body.clone()));
                    Ok(Reply::Spawn(SpawnReply::Receipt(SpawnReceipt {
                        op: command.op,
                        payload: command.digest()?,
                        outcome: SpawnOutcome::Stopped(StopReport {
                            attempt: self.attempt,
                            seat: self.seat,
                            sessions: vec![self.session.clone()],
                            best_effort: true,
                        }),
                    })))
                }
                _ => Ok(Reply::Refused(Refusal::new(
                    RefusalKind::Unsupported,
                    "unsupported",
                ))),
            }
        })
    }
}

fn key(text: &str) -> SessionKey {
    text.parse().unwrap()
}

fn peer_env() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let home_r = temp.path().join("r");
    let home_w = temp.path().join("w");
    std::fs::create_dir_all(home_r.join("federation")).unwrap();
    std::fs::create_dir_all(home_w.join("federation")).unwrap();
    (temp, home_r, home_w)
}

fn hosted(home_w: &std::path::Path, runtime: Arc<FakeRuntime>) -> Arc<Hosted> {
    let store = Store::new(home_w);
    store.initialize().unwrap();
    enroll::enroll(home_w, R, &[]).unwrap();
    Arc::new(Hosted::new(home_w.to_path_buf(), runtime))
}

fn prepare_cmd(op: u8, seat: SeatId, generation: u64) -> SpawnCommand {
    SpawnCommand {
        op: OpId::from_bytes([op; 16]),
        body: SpawnOperation::Prepare(PrepareRequest {
            attempt: AttemptId::new(seat, generation),
            coordinator: key("session_root"),
            model: None,
            effort: None,
            workspace: None,
            budget: Envelope {
                requests: 5,
                ..Envelope::ZERO
            },
            label: Some("fox".into()),
        }),
    }
}

fn commit_cmd(op: u8, seat: SeatId, generation: u64) -> SpawnCommand {
    SpawnCommand {
        op: OpId::from_bytes([op; 16]),
        body: SpawnOperation::Commit(CommitRequest {
            attempt: AttemptId::new(seat, generation),
            prompt: "do the task".into(),
            label: Some("fox".into()),
            address: "fox@w".into(),
            coordinator_address: "coordinator@11111111".into(),
            message_daemon: None,
            message_address: None,
            spawn_depth: None,
        }),
    }
}

fn stop_cmd(op: u8, seat: SeatId, generation: u64) -> SpawnCommand {
    SpawnCommand {
        op: OpId::from_bytes([op; 16]),
        body: SpawnOperation::Stop(StopRequest {
            attempt: AttemptId::new(seat, generation),
            subtree: true,
        }),
    }
}

fn coordinator(
    home_r: &std::path::Path,
    hosts: HashMap<DaemonId, Arc<Hosted>>,
) -> (Coordinator, Arc<Loopback>) {
    Store::new(home_r).initialize().unwrap();
    let roster = Roster::new(home_r.to_path_buf());
    let transport = Arc::new(Loopback::new(hosts));
    (
        Coordinator::new(home_r.to_path_buf(), roster, transport.clone()),
        transport,
    )
}

fn spec(coordinator: &str, label: &str, peer: DaemonId, budget: Envelope) -> SpawnSpec {
    SpawnSpec {
        coordinator: key(coordinator),
        parent: None,
        placement: Placement {
            peer,
            workspace: None,
        },
        host_label: "w".into(),
        label: label.into(),
        prompt: "do the task".into(),
        model: None,
        effort: None,
        budget,
        isolation: None,
    }
}

#[test]
fn stop_before_commit_forbids_the_commit() {
    let (_temp, _home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let seat = SeatId(OpId::from_bytes([9; 16]));
    let prepared = host.handle(R, prepare_cmd(1, seat, 1));
    assert!(matches!(
        prepared,
        jcode_federation_types::spawn::SpawnReply::Receipt(_)
    ));
    let stopped = host.handle(R, stop_cmd(2, seat, 1));
    assert!(matches!(
        stopped,
        jcode_federation_types::spawn::SpawnReply::Receipt(ref receipt)
            if matches!(receipt.outcome, SpawnOutcome::Stopped(_))
    ));
    let refused = host.handle(R, commit_cmd(3, seat, 1));
    let jcode_federation_types::spawn::SpawnReply::Refused(refusal) = refused else {
        panic!("commit after stop must be refused");
    };
    assert_eq!(refusal.kind, SpawnRefusalKind::Stopped);
    assert!(
        refusal.detail.contains("stopped before commit"),
        "{}",
        refusal.detail
    );
    assert!(runtime.created.lock().unwrap().is_empty());
}

#[test]
fn lost_commit_reply_and_same_op_retry_give_one_session() {
    let (_temp, _home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let seat = SeatId(OpId::from_bytes([8; 16]));
    assert!(matches!(
        host.handle(R, prepare_cmd(1, seat, 1)),
        jcode_federation_types::spawn::SpawnReply::Receipt(_)
    ));
    let first = host.handle(R, commit_cmd(2, seat, 1));
    drop(first); // the reply is lost on the way back to R
    let retry = host.handle(R, commit_cmd(2, seat, 1));
    let jcode_federation_types::spawn::SpawnReply::Receipt(receipt) = retry else {
        panic!("same-op retry must return the stored receipt");
    };
    let SpawnOutcome::Committed(committed) = receipt.outcome else {
        panic!("expected committed");
    };
    assert_eq!(runtime.created.lock().unwrap().len(), 1);
    assert_eq!(
        runtime.created.lock().unwrap()[0],
        committed.session.as_str()
    );
    // A different operation for the same attempt cannot create a second session.
    let second_op = host.handle(R, commit_cmd(4, seat, 1));
    assert!(matches!(
        second_op,
        jcode_federation_types::spawn::SpawnReply::Refused(refusal)
            if refusal.kind == SpawnRefusalKind::OpConflict
    ));
    assert_eq!(runtime.created.lock().unwrap().len(), 1);
}

#[test]
fn new_attempt_does_not_inherit_the_fence_of_the_old_one() {
    let (_temp, _home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let seat = SeatId(OpId::from_bytes([7; 16]));
    assert!(matches!(
        host.handle(R, prepare_cmd(1, seat, 1)),
        jcode_federation_types::spawn::SpawnReply::Receipt(_)
    ));
    let first = host.handle(R, commit_cmd(2, seat, 1));
    let jcode_federation_types::spawn::SpawnReply::Receipt(receipt) = first else {
        panic!();
    };
    let SpawnOutcome::Committed(one) = receipt.outcome else {
        panic!();
    };
    assert!(matches!(
        host.handle(R, prepare_cmd(3, seat, 2)),
        jcode_federation_types::spawn::SpawnReply::Receipt(_)
    ));
    let second = host.handle(R, commit_cmd(4, seat, 2));
    let jcode_federation_types::spawn::SpawnReply::Receipt(receipt) = second else {
        panic!();
    };
    let SpawnOutcome::Committed(two) = receipt.outcome else {
        panic!();
    };
    assert_ne!(one.session, two.session);
    // A message fenced to attempt 1 is refused after attempt 2 committed.
    let stale = host
        .check_message_attempt(AttemptId::new(seat, 1), &one.session)
        .unwrap_err();
    assert_eq!(stale.kind, SpawnRefusalKind::StaleAttempt);
    assert!(
        stale.detail.contains("superseded by attempt 2"),
        "{}",
        stale.detail
    );
    assert!(
        host.check_message_attempt(AttemptId::new(seat, 2), &two.session)
            .is_ok()
    );
}

#[tokio::test]
async fn stop_of_parent_reaches_child_and_local_grandchild_with_proof_naming_each() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime_w = Arc::new(FakeRuntime {
        grandchild: true,
        ..FakeRuntime::default()
    });
    let runtime_w2 = Arc::new(FakeRuntime::default());
    let host_w = hosted(&home_w, Arc::clone(&runtime_w));
    let home_w2 = home_r.join("../w2");
    std::fs::create_dir_all(home_w2.join("federation")).unwrap();
    let store2 = Store::new(&home_w2);
    store2.initialize().unwrap();
    enroll::enroll(&home_w2, R, &[]).unwrap();
    let host_w2 = Arc::new(Hosted::new(
        home_w2.clone(),
        Arc::clone(&runtime_w2) as Arc<dyn WorkerRuntime>,
    ));
    let mut hosts = HashMap::new();
    hosts.insert(W, host_w);
    hosts.insert(W2, host_w2);
    let (coord, _transport) = coordinator(&home_r, hosts);
    let budget = Envelope {
        requests: 5,
        ..Envelope::ZERO
    };
    let parent = coord
        .spawn(spec("session_root", "parent", W, budget))
        .await
        .unwrap();
    let mut child_spec = spec(
        "session_parent",
        "child",
        W2,
        Envelope {
            requests: 2,
            ..Envelope::ZERO
        },
    );
    child_spec.parent = Some(parent.seat);
    child_spec.host_label = "w2".into();
    let child = coord.spawn(child_spec).await.unwrap();
    let outcome = coord
        .stop_subtree("session_root", &parent.address, 1_000)
        .await
        .expect("parent is a remote seat");
    assert!(outcome.stopped, "{}", outcome.message);
    assert!(
        outcome.message.starts_with("Stopped (best effort)"),
        "{}",
        outcome.message
    );
    assert!(outcome.message.contains("parent@w"), "{}", outcome.message);
    assert!(outcome.message.contains("child@w2"), "{}", outcome.message);
    assert!(
        outcome.message.contains(parent.session.as_str()),
        "{}",
        outcome.message
    );
    assert!(
        outcome.message.contains("session_grandchild"),
        "{}",
        outcome.message
    );
    assert!(
        outcome.message.contains(child.session.as_str()),
        "{}",
        outcome.message
    );
    let seats = coord.coordinator_seats().unwrap();
    for seat in seats.values() {
        assert_eq!(seat.state, RemoteState::Stopped);
        assert!(!seat.proof.is_empty(), "each host returned proof");
    }
}

#[tokio::test]
async fn spawn_without_budget_is_refused() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, runtime);
    let mut hosts = HashMap::new();
    hosts.insert(W, host);
    let (coord, _) = coordinator(&home_r, hosts);
    let failure = coord
        .spawn(spec("session_root", "fox", W, Envelope::ZERO))
        .await
        .unwrap_err();
    assert_eq!(failure.kind, SpawnRefusalKind::BudgetRequired);
    assert!(failure.detail.contains("A remote spawn needs a budget"));
}

#[test]
fn unenrolled_peer_and_workspaces_outside_roots_are_refused() {
    let (_temp, _home_r, home_w) = peer_env();
    let store = Store::new(&home_w);
    store.initialize().unwrap();
    let runtime = Arc::new(FakeRuntime::default());
    let host = Hosted::new(home_w.clone(), runtime);
    let seat = SeatId(OpId::from_bytes([6; 16]));
    // Not enrolled: refused on prepare.
    let refused = host.handle(R, prepare_cmd(1, seat, 1));
    let jcode_federation_types::spawn::SpawnReply::Refused(refusal) = refused else {
        panic!("unenrolled prepare must be refused");
    };
    assert_eq!(refusal.kind, SpawnRefusalKind::NotVisible);
    assert!(
        refusal.detail.contains("jcode iroh enroll"),
        "{}",
        refusal.detail
    );

    // Enrolled with one root; a path outside it is refused.
    let root = home_w.join("root");
    let outside = home_w.join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    enroll::enroll(&home_w, R, std::slice::from_ref(&root)).unwrap();
    let mut cmd = prepare_cmd(2, seat, 1);
    if let SpawnOperation::Prepare(request) = &mut cmd.body {
        request.workspace = Some(outside.display().to_string());
    }
    let refused = host.handle(R, cmd);
    let jcode_federation_types::spawn::SpawnReply::Refused(refusal) = refused else {
        panic!("outside root must be refused");
    };
    assert_eq!(refusal.kind, SpawnRefusalKind::WorkspaceUnavailable);
    assert!(
        refusal.detail.contains("outside its enrolled roots"),
        "{}",
        refusal.detail
    );

    // A symlink inside the root pointing outside is refused after canonicalization.
    let link = root.join("escape");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let mut cmd = prepare_cmd(3, seat, 1);
    if let SpawnOperation::Prepare(request) = &mut cmd.body {
        request.workspace = Some(link.display().to_string());
    }
    let refused = host.handle(R, cmd);
    let jcode_federation_types::spawn::SpawnReply::Refused(refusal) = refused else {
        panic!("symlink escape must be refused");
    };
    assert_eq!(refusal.kind, SpawnRefusalKind::WorkspaceUnavailable);
    assert!(
        refusal.detail.contains("outside its enrolled roots"),
        "{}",
        refusal.detail
    );
}

#[test]
fn unenrolling_refuses_the_next_prepare_and_the_next_lease_challenge() {
    let (_temp, _home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let seat = SeatId(OpId::from_bytes([5; 16]));
    assert!(matches!(
        host.handle(R, prepare_cmd(1, seat, 1)),
        jcode_federation_types::spawn::SpawnReply::Receipt(_)
    ));
    assert!(matches!(
        host.handle(R, commit_cmd(2, seat, 1)),
        jcode_federation_types::spawn::SpawnReply::Receipt(_)
    ));
    let attempt = AttemptId::new(seat, 1);
    // While enrolled a lease challenge is issued.
    assert!(host.begin_challenge(attempt, Duration::ZERO).is_some());
    // Un-enrolling refuses the next prepare and the next lease challenge.
    assert!(enroll::unenroll(&home_w, R).unwrap());
    let refused = host.handle(R, prepare_cmd(3, SeatId(OpId::from_bytes([4; 16])), 1));
    assert!(matches!(
        refused,
        jcode_federation_types::spawn::SpawnReply::Refused(refusal)
            if refusal.kind == SpawnRefusalKind::NotVisible
    ));
    assert!(
        host.begin_challenge(attempt, Duration::from_secs(20))
            .is_none(),
        "no challenge means the lease runs out and the worker parks"
    );
    // The gate expires at challenge_start + L, so the running worker parks.
    let answer = jcode_federation_types::spawn::LeaseAnswer {
        attempt,
        nonce: 1,
        length_ms: jcode_federation_types::spawn::LEASE_LENGTH_MS,
    };
    assert!(host.accept_lease(&answer, Duration::ZERO));
    let session = host
        .host_for_session(runtime.created.lock().unwrap()[0].as_str())
        .unwrap()
        .session
        .unwrap();
    assert!(host.lease_live(session.as_str(), Duration::from_millis(5_000)));
    assert!(!host.lease_live(
        session.as_str(),
        Duration::from_millis(jcode_federation_types::spawn::LEASE_LENGTH_MS + 1)
    ));
}

#[tokio::test]
async fn await_returns_when_the_remote_worker_reports_done_and_when_unreachable() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, runtime);
    let mut hosts = HashMap::new();
    hosts.insert(W, host);
    let (coord, _) = coordinator(&home_r, hosts);
    let spawned = coord
        .spawn(spec(
            "session_root",
            "fox",
            W,
            Envelope {
                requests: 5,
                ..Envelope::ZERO
            },
        ))
        .await
        .unwrap();
    let mut bus = crate::bus::Bus::global().subscribe();
    let payload = SpawnCommand {
        op: OpId::from_bytes([0x55; 16]),
        body: SpawnOperation::Report(jcode_federation_types::spawn::WorkerReport {
            attempt: spawned.attempt,
            status: "ready".into(),
            report: Some("the final report".into()),
        }),
    }
    .digest()
    .unwrap();
    coord
        .handle_report(
            W,
            OpId::from_bytes([0x55; 16]),
            payload,
            &jcode_federation_types::spawn::WorkerReport {
                attempt: spawned.attempt,
                status: "ready".into(),
                report: Some("the final report".into()),
            },
        )
        .await;
    let mut woke = false;
    while let Ok(event) = bus.try_recv() {
        if let crate::bus::BusEvent::SwarmWorkerReported(report) = event
            && report.session_id == "session_root"
            && report.worker_session_id == spawned.session.to_string()
        {
            woke = true;
        }
    }
    assert!(woke, "a remote completion wake reaches the owner model");
    let target = vec!["ready".to_string()];
    let connected_row = row(
        &spawned.address,
        RosterLink::Connected,
        RosterLifecycle::Running,
    );
    let done = coord.remote_members("session_root", &[], &target, &[connected_row]);
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].session_id, spawned.address);
    assert_eq!(done[0].status, "ready");
    assert!(done[0].done);
    assert_eq!(
        done[0].completion_report.as_deref(),
        Some("the final report")
    );

    let unreachable_row = row(
        &spawned.address,
        RosterLink::Unreachable,
        RosterLifecycle::Running,
    );
    let cut = coord.remote_members("session_root", &[], &target, &[unreachable_row]);
    assert_eq!(cut.len(), 1);
    assert_eq!(cut[0].status, "unreachable");
    assert!(
        cut[0].done,
        "await returns with the typed unreachable state"
    );
    let by_seat = coord.remote_members(
        "session_root",
        &[spawned.attempt.seat.0.to_string()],
        &target,
        &[row(
            &spawned.address,
            RosterLink::Connected,
            RosterLifecycle::Running,
        )],
    );
    assert_eq!(by_seat.len(), 1);
    assert_eq!(by_seat[0].session_id, spawned.attempt.seat.0.to_string());
    assert!(by_seat[0].done);
}

#[tokio::test]
async fn nested_stop_from_parent_host_reaches_child_on_third_daemon() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime_w = Arc::new(FakeRuntime::default());
    let host_w = hosted(&home_w, Arc::clone(&runtime_w));
    let home_w2 = home_r.join("../w2");
    std::fs::create_dir_all(home_w2.join("federation")).unwrap();
    Store::new(&home_w2).initialize().unwrap();
    enroll::enroll(&home_w2, R, &[]).unwrap();
    let runtime_w2 = Arc::new(FakeRuntime::default());
    let host_w2 = Arc::new(Hosted::new(
        home_w2,
        Arc::clone(&runtime_w2) as Arc<dyn WorkerRuntime>,
    ));
    let mut hosts = HashMap::new();
    hosts.insert(W, host_w);
    hosts.insert(W2, host_w2);
    let (coord, _transport) = coordinator(&home_r, hosts);
    let budget = Envelope {
        requests: 5,
        ..Envelope::ZERO
    };
    let parent = coord
        .spawn(spec("session_root", "parent", W, budget))
        .await
        .unwrap();
    let mut child_spec = spec(
        "session_parent",
        "child",
        W2,
        Envelope {
            requests: 2,
            ..Envelope::ZERO
        },
    );
    child_spec.parent = Some(parent.seat);
    child_spec.host_label = "w2".into();
    let child = coord.spawn(child_spec).await.unwrap();
    let op = OpId::from_bytes([0x31; 16]);
    let request = StopRequest {
        attempt: child.attempt,
        subtree: true,
    };
    let payload = SpawnCommand {
        op,
        body: SpawnOperation::Stop(request.clone()),
    }
    .digest()
    .unwrap();
    let wrong = coord.handle_relayed_stop(W2, op, payload, &request).await;
    assert!(matches!(
        wrong,
        SpawnReply::Refused(ref refusal) if refusal.kind == SpawnRefusalKind::NotVisible
    ));
    let stopped = coord.handle_relayed_stop(W, op, payload, &request).await;
    let SpawnReply::Receipt(receipt) = stopped else {
        panic!("the parent host must be allowed to stop its child");
    };
    let SpawnOutcome::Stopped(report) = receipt.outcome else {
        panic!("expected a stop proof");
    };
    assert_eq!(report.attempt, child.attempt);
    assert!(
        report.sessions.contains(&child.session),
        "proof names the child session: {:?}",
        report.sessions
    );
    let seats = coord.coordinator_seats().unwrap();
    assert_eq!(seats[&child.seat].state, RemoteState::Stopped);
    assert_eq!(seats[&parent.seat].state, RemoteState::Committed);
    assert!(
        runtime_w2
            .stopped
            .lock()
            .unwrap()
            .contains(&child.session.to_string())
    );
}

#[tokio::test]
async fn nested_proxy_on_parent_host_serves_await_wake_and_stop() {
    let (_temp, _home_r, home_w) = peer_env();
    let seat = SeatId(OpId::from_bytes([0x44; 16]));
    let attempt = AttemptId::new(seat, 1);
    let child_session = key("session_child");
    let transport = Arc::new(NestedRelay {
        attempt,
        seat,
        session: child_session.clone(),
        seen: Mutex::new(Vec::new()),
    });
    Store::new(&home_w).initialize().unwrap();
    let coord = Coordinator::new(
        home_w.clone(),
        Roster::new(home_w.clone()),
        transport.clone(),
    );
    let child = ChildSpawned {
        seat,
        attempt,
        address: "child@w2".into(),
        session: child_session.clone(),
        workspace: "/tmp/child-work".into(),
    };
    coord
        .remember_nested_child(
            &key("session_parent"),
            R,
            "w2",
            "child",
            "task",
            None,
            None,
            Envelope {
                requests: 2,
                ..Envelope::ZERO
            },
            &child,
        )
        .unwrap();
    let info = coord.seat_info("child@w2").expect("proxy is addressable");
    assert_eq!(info.workspace, "/tmp/child-work");
    let target = vec!["ready".to_string()];
    let waiting = coord.remote_members("session_parent", &[], &target, &[]);
    assert_eq!(waiting.len(), 1);
    assert!(!waiting[0].done);
    assert_eq!(waiting[0].status, "running");
    let mut bus = crate::bus::Bus::global().subscribe();
    let op = OpId::from_bytes([0x45; 16]);
    let report = WorkerReport {
        attempt,
        status: "ready".into(),
        report: Some("child finished".into()),
    };
    let payload = SpawnCommand {
        op,
        body: SpawnOperation::Report(report.clone()),
    }
    .digest()
    .unwrap();
    let reply = coord.handle_report(R, op, payload, &report).await;
    assert!(matches!(reply, SpawnReply::Receipt(_)));
    let mut woke = false;
    while let Ok(event) = bus.try_recv() {
        if let crate::bus::BusEvent::SwarmWorkerReported(event) = event
            && event.session_id == "session_parent"
            && event.worker_session_id == child_session.to_string()
        {
            woke = true;
        }
    }
    assert!(woke, "the parent model is woken on its own daemon");
    let done = coord.remote_members("session_parent", &[], &target, &[]);
    assert_eq!(done.len(), 1);
    assert!(done[0].done);
    assert_eq!(done[0].status, "ready");
    assert_eq!(done[0].completion_report.as_deref(), Some("child finished"));
    let outcome = coord
        .stop_subtree("session_parent", &child.address, 1_000)
        .await
        .expect("proxy stop is routed");
    assert!(outcome.stopped, "{}", outcome.message);
    assert!(outcome.message.contains("child@w2"), "{}", outcome.message);
    assert!(
        outcome.message.contains("session_child"),
        "{}",
        outcome.message
    );
    let seen = transport.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, R, "stop goes to the owning coordinator");
    assert!(matches!(
        &seen[0].1,
        SpawnOperation::Stop(request) if request.attempt == attempt
    ));
    let stopped = coord.seat_info("child@w2").unwrap();
    assert_eq!(stopped.state, RemoteState::Stopped);
    assert!(!stopped.proof.is_empty());
}

#[tokio::test]
async fn nested_report_relays_to_the_parent_host_daemon() {
    let (_temp, home_r, home_w) = peer_env();
    let host_w = hosted(&home_w, Arc::new(FakeRuntime::default()));
    let home_w2 = home_r.join("../w2-relay");
    std::fs::create_dir_all(home_w2.join("federation")).unwrap();
    Store::new(&home_w2).initialize().unwrap();
    enroll::enroll(&home_w2, R, &[]).unwrap();
    let host_w2 = Arc::new(Hosted::new(
        home_w2,
        Arc::new(FakeRuntime::default()) as Arc<dyn WorkerRuntime>,
    ));
    let mut hosts = HashMap::new();
    hosts.insert(W, host_w);
    hosts.insert(W2, host_w2);
    Store::new(&home_r).initialize().unwrap();
    let inner = Arc::new(Loopback::new(hosts));
    let transport = Arc::new(ReportForwarding {
        inner,
        forward_peer: W,
        seen: Mutex::new(Vec::new()),
    });
    let coord = Coordinator::new(
        home_r.clone(),
        Roster::new(home_r.clone()),
        transport.clone(),
    );
    let budget = Envelope {
        requests: 5,
        ..Envelope::ZERO
    };
    let parent = coord
        .spawn(spec("session_root", "parent", W, budget))
        .await
        .unwrap();
    let mut child_spec = spec(
        "session_parent",
        "child",
        W2,
        Envelope {
            requests: 2,
            ..Envelope::ZERO
        },
    );
    child_spec.parent = Some(parent.seat);
    child_spec.host_label = "w2".into();
    let child = coord.spawn(child_spec).await.unwrap();
    let op = OpId::from_bytes([0x46; 16]);
    let report = WorkerReport {
        attempt: child.attempt,
        status: "ready".into(),
        report: Some("nested done".into()),
    };
    let payload = SpawnCommand {
        op,
        body: SpawnOperation::Report(report.clone()),
    }
    .digest()
    .unwrap();
    let reply = coord.handle_report(W2, op, payload, &report).await;
    assert!(matches!(reply, SpawnReply::Receipt(_)));
    let seat = coord.seat_info(&child.address).unwrap();
    assert_eq!(seat.reported_status.as_deref(), Some("ready"));
    let seen = transport.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, W);
    assert!(matches!(
        &seen[0].1,
        SpawnOperation::Report(relayed) if relayed.attempt == child.attempt
    ));
}

#[tokio::test]
async fn lease_renewal_is_refused_once_its_local_owner_is_stopped() {
    let _lock = crate::storage::lock_test_env();
    let (_temp, home_r, home_w) = peer_env();
    let _home = jcode_env::EnvVarGuard::set("JCODE_HOME", home_r.as_os_str());
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, runtime);
    let mut hosts = HashMap::new();
    hosts.insert(W, host);
    let (coord, _) = coordinator(&home_r, hosts);
    let owner = "session_lease_owner";
    let spawned = coord
        .spawn(spec(
            owner,
            "fox",
            W,
            Envelope {
                requests: 5,
                ..Envelope::ZERO
            },
        ))
        .await
        .unwrap();
    let first = coord.lease_answer(
        W,
        &LeaseChallenge {
            attempt: spawned.attempt,
            nonce: 1,
        },
        1_000,
    );
    assert!(matches!(first, Reply::Lease(_)));
    let _stopped = crate::turn_activity::global().stop(owner).unwrap();
    let second = coord.lease_answer(
        W,
        &LeaseChallenge {
            attempt: spawned.attempt,
            nonce: 2,
        },
        2_000,
    );
    assert!(
        matches!(second, Reply::Refused(_)),
        "a stopped owner cannot renew its remote child's lease"
    );
}

fn row(address: &str, link: RosterLink, lifecycle: RosterLifecycle) -> RosterRow {
    RosterRow {
        seat_id: "seat".into(),
        address: address.into(),
        host: "w".into(),
        execution: Some(Execution {
            lifecycle,
            source_cursor: 1,
        }),
        link,
        path: None,
        last_seen_unix_ms: None,
        gap: None,
        history_hole: None,
        stop: None,
        hosted_here: false,
        coordinator: None,
        best_effort_stop: false,
    }
}

#[tokio::test]
async fn stop_without_proof_becomes_unconfirmed_after_the_lease_bound_and_late_proof_stops_it() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, runtime);
    let mut hosts = HashMap::new();
    hosts.insert(W, host);
    let (coord, transport) = coordinator(&home_r, hosts);
    let spawned = coord
        .spawn(spec(
            "session_root",
            "fox",
            W,
            Envelope {
                requests: 5,
                ..Envelope::ZERO
            },
        ))
        .await
        .unwrap();
    let now = 1_000_000u64;
    let answer = coord.lease_answer(
        W,
        &LeaseChallenge {
            attempt: spawned.attempt,
            nonce: 1,
        },
        now,
    );
    assert!(matches!(answer, Reply::Lease(_)));
    transport.cut();
    let pending = coord
        .stop_subtree("session_root", &spawned.address, now)
        .await
        .unwrap();
    assert!(!pending.stopped);
    assert!(
        pending.message.starts_with("Stop pending"),
        "{}",
        pending.message
    );
    // Before the lease bound it is still pending.
    let still = coord.settle_stops(now + 5_000).await.unwrap();
    assert!(
        still.message.starts_with("Stop pending"),
        "{}",
        still.message
    );
    // After last lease answer + L it is StopUnconfirmed, never Stopped.
    let late = now + jcode_federation_types::spawn::LEASE_LENGTH_MS + 1;
    let unconfirmed = coord.settle_stops(late).await.unwrap();
    assert!(!unconfirmed.stopped);
    assert!(
        unconfirmed.message.starts_with("Stop unconfirmed on w"),
        "{}",
        unconfirmed.message
    );
    assert!(
        unconfirmed.message.contains("no new turn since"),
        "{}",
        unconfirmed.message
    );
    let seats = coord.coordinator_seats().unwrap();
    assert_eq!(
        seats.values().next().unwrap().state,
        RemoteState::StopUnconfirmed
    );
    // R refuses lease answers while StopPending/StopUnconfirmed.
    let refused = coord.lease_answer(
        W,
        &LeaseChallenge {
            attempt: spawned.attempt,
            nonce: 2,
        },
        late,
    );
    assert!(matches!(refused, Reply::Refused(_)));
    // A late proof moves it to Stopped (best effort).
    transport.restore();
    let stopped = coord.retry_stops(late + 1).await.unwrap();
    assert!(stopped.stopped, "{}", stopped.message);
    assert!(
        stopped.message.starts_with("Stopped (best effort)"),
        "{}",
        stopped.message
    );
    let seats = coord.coordinator_seats().unwrap();
    assert_eq!(seats.values().next().unwrap().state, RemoteState::Stopped);
}

fn insert_seat(home_r: &std::path::Path, seat: CoordinatorSeat) {
    let store = Store::new(home_r);
    store
        .commit(|tx| {
            store.save_seat(
                tx,
                seat.attempt.seat,
                seat.attempt.generation,
                &SeatBody::Coordinator(seat),
            )?;
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn restart_redrives_preparing_prepared_and_stop_pending_with_the_same_op() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let mut hosts = HashMap::new();
    hosts.insert(W, host.clone());
    let (coord, transport) = coordinator(&home_r, hosts);
    let budget = Envelope {
        requests: 5,
        ..Envelope::ZERO
    };
    // Preparing: re-drives prepare and commit with the stored op IDs.
    let preparing = coord
        .spawn(spec("session_root", "p1", W, budget))
        .await
        .unwrap();
    let mut seat = coord.coordinator_seats().unwrap()[&preparing.seat].clone();
    let committed = seat.clone();
    seat.state = RemoteState::Preparing;
    seat.executor = None;
    seat.workspace = String::new();
    insert_seat(&home_r, seat);
    coord.recover(1_000).await;
    let after = coord.coordinator_seats().unwrap()[&preparing.seat].clone();
    assert_eq!(after.state, RemoteState::Committed);
    assert_eq!(after.prepare_op, committed.prepare_op);
    assert_eq!(after.commit_op, committed.commit_op);
    // W returns its stored receipts for those same ops (one session).
    assert_eq!(runtime.created.lock().unwrap().len(), 1);

    // Prepared: re-drives commit with the stored op ID.
    let prepared = coord
        .spawn(spec("session_root", "p2", W, budget))
        .await
        .unwrap();
    let mut seat = coord.coordinator_seats().unwrap()[&prepared.seat].clone();
    let committed2 = seat.clone();
    seat.state = RemoteState::Prepared;
    seat.executor = None;
    insert_seat(&home_r, seat);
    coord.recover(2_000).await;
    let after = coord.coordinator_seats().unwrap()[&prepared.seat].clone();
    assert_eq!(after.state, RemoteState::Committed);
    assert_eq!(after.commit_op, committed2.commit_op);

    // StopPending: re-drives stop with the stored op ID and records proof.
    let stopping = coord
        .spawn(spec("session_root", "p3", W, budget))
        .await
        .unwrap();
    transport.cut();
    let pending = coord
        .stop_subtree("session_root", &stopping.address, 3_000)
        .await
        .unwrap();
    assert!(!pending.stopped);
    let seat = coord.coordinator_seats().unwrap()[&stopping.seat].clone();
    assert_eq!(seat.state, RemoteState::StopPending);
    let stop_op = seat.stop_op;
    transport.restore();
    coord.recover(4_000).await;
    let after = coord.coordinator_seats().unwrap()[&stopping.seat].clone();
    assert_eq!(after.state, RemoteState::Stopped);
    assert_eq!(after.stop_op, stop_op);
    assert!(!after.proof.is_empty());
}

#[tokio::test]
async fn restart_of_a_stuck_preparing_seat_fails_it_and_releases_its_credit() {
    let (_temp, home_r, _home_w) = peer_env();
    // No host answers: recover must fail the Preparing seat and seal its credit.
    let (coord, _transport) = coordinator(&home_r, HashMap::new());
    let seat = SeatId(OpId::from_bytes([0x77; 16]));
    let credit = super::super::budget::spawn_reserve(
        &home_r,
        SeatId(OpId::from_bytes([0x66; 16])),
        true,
        seat,
        W,
        Envelope {
            requests: 5,
            ..Envelope::ZERO
        },
    )
    .unwrap();
    let record = CoordinatorSeat {
        attempt: AttemptId::new(seat, 1),
        coordinator: key("session_root"),
        peer: W,
        host_label: "w".into(),
        address: "fox@w".into(),
        workspace: String::new(),
        model: String::new(),
        executor: None,
        parent: None,
        state: RemoteState::Preparing,
        prepare_op: OpId::from_bytes([0x11; 16]),
        commit_op: OpId::from_bytes([0x12; 16]),
        stop_op: None,
        reported_status: None,
        report: None,
        credit: Some(credit.id),
        credit_sent: false,
        proof: Vec::new(),
        isolation: None,
        lease_length_ms: jcode_federation_types::spawn::LEASE_LENGTH_MS,
        last_lease_ms: None,
        stop_requested_ms: None,
        prepare: PrepareRequest {
            attempt: AttemptId::new(seat, 1),
            coordinator: key("session_root"),
            model: None,
            effort: None,
            workspace: None,
            budget: Envelope {
                requests: 5,
                ..Envelope::ZERO
            },
            label: Some("fox".into()),
        },
        prompt: "task".into(),
        label: Some("fox".into()),
        wake_sent: false,
    };
    insert_seat(&home_r, record);
    coord.recover(1_000).await;
    let after = coord.coordinator_seats().unwrap()[&seat].clone();
    assert_eq!(after.state, RemoteState::Failed);
    let db = rusqlite::Connection::open(home_r.join("federation").join("budgets.sqlite3")).unwrap();
    let state: String = db
        .query_row("SELECT state FROM tree WHERE id=0", [], |row| row.get(0))
        .unwrap();
    assert!(
        state.contains("\"sealed\":true"),
        "credit not released: {state}"
    );
}

#[tokio::test]
async fn placement_without_the_iroh_transport_is_refused_with_one_sentence() {
    let error = super::spawn_remote(
        "session_root",
        "ai-core",
        None,
        "fox",
        "task",
        None,
        None,
        Envelope {
            requests: 1,
            ..Envelope::ZERO
        },
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Remote spawn needs an iroh-enabled build"),
        "{error}"
    );
}

#[tokio::test]
async fn remote_spawn_refuses_worktree_isolation() {
    let error = super::spawn_remote(
        "session_root",
        "ai-core",
        None,
        "fox",
        "task",
        None,
        None,
        Envelope {
            requests: 1,
            ..Envelope::ZERO
        },
        Some(jcode_session_types::WorkerIsolation::Worktree),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("only isolation \"shared\""),
        "{error}"
    );
}

#[allow(dead_code)]
fn _keep_imports_used(_: &StopOutcome, _: &Placement, _: &RosterRow, _: &str) {
    write_roster_line(std::path::Path::new("/nonexistent"), "seat", String::new());
}
