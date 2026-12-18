//! Client-visible governance behaviour for seats the rooting daemon hosts
//! elsewhere: inspect, the status stream, send and stop through federation.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use jcode_federation_types::{
    Cursor, DaemonId, OpId,
    governance::{
        Command, Effect, MissionKey, Receipt, Refusal, RemoteLink, RemoteSeat, RemoteStop,
        ReplayItem, SeatId, SeatSelector, SeatStatus, SubmitOutcome, TranscriptResume,
        payload_digest,
    },
    roster::{RosterReply, SeatBinding, SeatEvent, SeatLifecycle, StopProof},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    sync::mpsc,
};

use super::super::roster::{self, PathKind, Roster};
use super::super::{
    inbox::{Delivery, Inbox, Progress, Wakes},
    request::Outbox,
    send,
};
use super::tests::{CLIENT, OP, OTHER, ensured, reply, request, setup, stream};
use super::*;
use crate::server::session_manager::SessionManager;

const COORD: &str = "session_root";
const PEER: DaemonId = DaemonId::from_bytes([9; 32]);
const SELF_DAEMON: DaemonId = DaemonId::from_bytes([1; 32]);

fn member(
    session: &str,
    swarm_id: &str,
    status: jcode_swarm_core::SwarmLifecycleStatus,
    name: &str,
) -> (
    crate::server::SwarmMember,
    mpsc::UnboundedReceiver<crate::protocol::ServerEvent>,
) {
    use jcode_swarm_core::{SwarmMemberRecord, SwarmRole};
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let member = crate::server::SwarmMember::from_record(
        SwarmMemberRecord {
            session_id: session.to_owned(),
            working_dir: None,
            swarm_id: Some(swarm_id.to_owned()),
            swarm_enabled: true,
            status,
            detail: None,
            task_label: None,
            friendly_name: Some(name.to_owned()),
            report_back_to_session_id: None,
            latest_completion_report: None,
            role: SwarmRole::from("agent".to_owned()),
            is_headless: true,
        },
        event_tx,
    );
    (member, event_rx)
}

struct Fixture {
    gov: Arc<Governance>,
    swarm: SwarmId,
    remote_seat: SeatId,
    roster: Arc<Roster>,
    binding: SeatBinding,
}

async fn fixture(home: &Path, status: SeatLifecycle) -> Fixture {
    use jcode_swarm_core::SwarmLifecycleStatus;
    let gov = setup(home, Arc::new(SessionManager::new()));
    let (local, mut events) = member(
        "session_local",
        "native",
        SwarmLifecycleStatus::Ready,
        "local",
    );
    gov.swarm
        .members
        .write()
        .await
        .insert("session_local".into(), local);
    gov.swarm.swarms_by_id.write().await.insert(
        "native".into(),
        ["session_local".to_owned(), COORD.to_owned()].into(),
    );
    tokio::spawn(async move { while events.recv().await.is_some() {} });

    let remote_seat = SeatId(OpId::from_bytes([0x31; 16]));
    let binding = SeatBinding {
        seat: remote_seat,
        coordinator: COORD.parse().unwrap(),
        executor: "session_fox".parse().unwrap(),
    };
    let dir = home.join("federation");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("roster-seats"),
        format!(
            "observe {} {COORD} session_fox {PEER} fox@ai-core\n",
            remote_seat.0
        ),
    )
    .unwrap();
    let roster = Roster::new(dir);
    roster.refresh_bindings().unwrap();
    roster::activate_test(&roster);
    roster
        .ingest(
            PEER,
            &binding,
            RosterReply::Event(SeatEvent {
                cursor: Cursor(1),
                lifecycle: status,
            }),
            PathKind::Direct,
        )
        .unwrap();
    let swarm = ensured(&gov).await;
    Fixture {
        gov,
        swarm,
        remote_seat,
        roster,
        binding,
    }
}

fn restore_home(previous: Option<std::ffi::OsString>) {
    match previous {
        Some(previous) => crate::env::set_var("JCODE_HOME", previous),
        None => crate::env::remove_var("JCODE_HOME"),
    }
}

async fn inspect_remote(fixture: &Fixture) -> (Snapshot, Seat) {
    let Reply::Snapshot(snapshot) = request(
        &fixture.gov,
        CLIENT,
        Request::Inspect {
            swarm: fixture.swarm,
        },
    )
    .await
    else {
        panic!("expected a snapshot")
    };
    let seat = snapshot
        .seats
        .iter()
        .find(|seat| seat.id == fixture.remote_seat)
        .cloned()
        .expect("remote seat in inspect");
    (snapshot, seat)
}

async fn next_status(
    client: &mut DuplexStream,
) -> (Cursor, SeatId, SeatStatus, Option<RemoteSeat>) {
    loop {
        match reply(client).await {
            Reply::Replay {
                item: ReplayItem::Heartbeat,
            } => continue,
            Reply::Replay {
                item:
                    ReplayItem::SeatStatus {
                        cursor,
                        seat,
                        status,
                        remote,
                    },
            } => return (cursor, seat, status, remote),
            other => panic!("unexpected replay item: {other:?}"),
        }
    }
}

async fn maybe_reply(client: &mut DuplexStream, wait: Duration) -> Option<Reply> {
    tokio::time::timeout(wait, async {
        let mut header = [0u8; 4];
        if client.read_exact(&mut header).await.is_err() {
            return None;
        }
        let mut body = vec![0; jcode_federation_types::frame_len(header).unwrap()];
        if client.read_exact(&mut body).await.is_err() {
            return None;
        }
        Some(jcode_federation_types::decode_frame(&body).unwrap())
    })
    .await
    .ok()
    .flatten()
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn inspect_lists_a_remote_seat_once_with_address_host_and_old_shape() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    let (snapshot, seat) = inspect_remote(&fixture).await;
    assert_eq!(snapshot.seats.len(), 2, "one local and one remote seat");
    assert_eq!(
        snapshot
            .seats
            .iter()
            .filter(|seat| seat.id == fixture.remote_seat)
            .count(),
        1,
        "a remote seat appears once"
    );
    assert_eq!(seat.status, SeatStatus::Running);
    assert_eq!(seat.label.as_deref(), Some("fox"));
    let remote = seat.remote.as_ref().expect("remote facts are present");
    assert_eq!(remote.address, "fox@ai-core");
    assert_eq!(remote.host, "ai-core");
    assert_eq!(remote.link, RemoteLink::Connected);
    assert_eq!(remote.stop, None);
    assert!(
        snapshot
            .seats
            .iter()
            .filter(|seat| seat.id == super::projection::seat_id(fixture.swarm, "session_local"))
            .all(|seat| seat.remote.is_none()),
        "local seats stay exactly local"
    );

    // An old-shape client ignores the added fields and still sees a known
    // status for the remote seat.
    let json = serde_json::to_value(Reply::Snapshot(snapshot)).unwrap();
    #[derive(serde::Deserialize)]
    struct LegacySnapshot {
        seats: Vec<LegacySeat>,
    }
    #[derive(serde::Deserialize)]
    struct LegacySeat {
        id: SeatId,
        label: Option<String>,
        status: String,
    }
    let legacy: LegacySnapshot = serde_json::from_value(json).unwrap();
    assert_eq!(legacy.seats.len(), 2);
    let old_remote = legacy
        .seats
        .iter()
        .find(|seat| seat.id == fixture.remote_seat)
        .unwrap();
    assert_eq!(old_remote.status, "running");
    assert!(old_remote.label.is_some());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn remote_status_changes_reach_the_stream_and_resume_without_loss_or_repeat() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    let (snapshot, _) = inspect_remote(&fixture).await;
    let (mut live, task) = stream(
        &fixture.gov,
        CLIENT,
        &Request::Subscribe {
            swarm: fixture.swarm,
            after: snapshot.cursor,
            transcript: Vec::new(),
        },
    )
    .await;
    fixture
        .roster
        .ingest(
            PEER,
            &fixture.binding,
            RosterReply::Event(SeatEvent {
                cursor: Cursor(2),
                lifecycle: SeatLifecycle::Waiting,
            }),
            PathKind::Direct,
        )
        .unwrap();
    let (applied, seat, status, remote) = next_status(&mut live).await;
    assert_eq!(seat, fixture.remote_seat);
    assert_eq!(status, SeatStatus::Waiting);
    assert_eq!(remote.unwrap().host, "ai-core");
    live.shutdown().await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    // The status changes again while no client is connected.
    fixture
        .roster
        .ingest(
            PEER,
            &fixture.binding,
            RosterReply::Event(SeatEvent {
                cursor: Cursor(3),
                lifecycle: SeatLifecycle::Running,
            }),
            PathKind::Direct,
        )
        .unwrap();
    tokio::time::sleep(Duration::from_millis(220)).await;
    let (mut live, task) = stream(
        &fixture.gov,
        CLIENT,
        &Request::Subscribe {
            swarm: fixture.swarm,
            after: applied,
            transcript: Vec::new(),
        },
    )
    .await;
    let (resumed, seat, status, _) = next_status(&mut live).await;
    assert!(resumed > applied);
    assert_eq!(seat, fixture.remote_seat);
    assert_eq!(status, SeatStatus::Running);
    live.shutdown().await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    // A cursor after the change replays nothing for that seat.
    let (mut live, task) = stream(
        &fixture.gov,
        CLIENT,
        &Request::Subscribe {
            swarm: fixture.swarm,
            after: resumed,
            transcript: Vec::new(),
        },
    )
    .await;
    let first = reply(&mut live).await;
    assert_eq!(
        first,
        Reply::Replay {
            item: ReplayItem::Heartbeat
        }
    );
    assert!(
        maybe_reply(&mut live, Duration::from_millis(300))
            .await
            .is_none(),
        "no repeated status item"
    );
    live.shutdown().await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn remote_unreachable_and_back_reaches_the_stream() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    let (snapshot, _) = inspect_remote(&fixture).await;
    let (mut live, task) = stream(
        &fixture.gov,
        CLIENT,
        &Request::Subscribe {
            swarm: fixture.swarm,
            after: snapshot.cursor,
            transcript: Vec::new(),
        },
    )
    .await;
    // The roster link deadline is four seconds of silence.
    tokio::time::sleep(Duration::from_millis(4300)).await;
    let (_, seat, status, remote) = next_status(&mut live).await;
    assert_eq!(seat, fixture.remote_seat);
    assert_eq!(
        status,
        SeatStatus::Running,
        "unreachability keeps last seen status"
    );
    assert_eq!(remote.unwrap().link, RemoteLink::Unreachable);

    fixture
        .roster
        .ingest(
            PEER,
            &fixture.binding,
            RosterReply::Pulse { head: Cursor(1) },
            PathKind::Direct,
        )
        .unwrap();
    let (_, seat, status, remote) = next_status(&mut live).await;
    assert_eq!(seat, fixture.remote_seat);
    assert_eq!(status, SeatStatus::Running);
    assert_eq!(remote.unwrap().link, RemoteLink::Connected);
    live.shutdown().await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn remote_stop_reports_pending_then_stopped_and_other_scopes_are_refused() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    let selector = SeatSelector {
        swarm: fixture.swarm,
        seat: fixture.remote_seat,
    };
    let stop = Request::Submit {
        op: OpId::from_bytes([0x44; 16]),
        seat: selector,
        command: Command::Stop {},
    };
    let Reply::Submitted {
        outcome: SubmitOutcome::Receipt(Receipt { effect, .. }),
    } = request(&fixture.gov, CLIENT, stop.clone()).await
    else {
        panic!("expected a stop receipt")
    };
    let Effect::StopAccepted { stopped, detail } = effect else {
        panic!("expected stop accepted")
    };
    assert_eq!(stopped, Some(false));
    assert!(
        detail.as_deref().unwrap_or_default().contains("pending"),
        "{detail:?}"
    );

    let (_, seat) = inspect_remote(&fixture).await;
    assert_eq!(seat.remote.unwrap().stop, Some(RemoteStop::Pending));

    // Another service scope cannot send or stop this swarm's remote seat.
    let expected = refused_for(&stop, Refusal::NotVisible);
    assert_eq!(request(&fixture.gov, OTHER, stop).await, expected);
    let send = Request::Submit {
        op: OpId::from_bytes([0x45; 16]),
        seat: selector,
        command: Command::Send { text: "no".into() },
    };
    assert_eq!(
        request(&fixture.gov, OTHER, send.clone()).await,
        refused_for(&send, Refusal::NotVisible)
    );

    // Host proof reaches the coordinator roster; the next stop reports it.
    fixture
        .roster
        .ingest(
            PEER,
            &fixture.binding,
            RosterReply::Event(SeatEvent {
                cursor: Cursor(2),
                lifecycle: SeatLifecycle::Stopped {
                    proof: StopProof {
                        op: OpId::from_bytes([0x44; 16]),
                    },
                },
            }),
            PathKind::Direct,
        )
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (_, seat) = inspect_remote(&fixture).await;
    assert_eq!(seat.status, SeatStatus::Stopped);
    assert_eq!(seat.remote.unwrap().stop, None);
    let again = Request::Submit {
        op: OpId::from_bytes([0x46; 16]),
        seat: selector,
        command: Command::Stop {},
    };
    let Reply::Submitted {
        outcome: SubmitOutcome::Receipt(Receipt { effect, .. }),
    } = request(&fixture.gov, CLIENT, again).await
    else {
        panic!("expected a second stop receipt")
    };
    assert_eq!(
        effect,
        Effect::StopAccepted {
            stopped: Some(true),
            detail: None
        }
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_host_only_daemon_does_not_expose_a_seat_it_hosts_elsewhere() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    use jcode_swarm_core::SwarmLifecycleStatus;
    let gov = setup(home.path(), Arc::new(SessionManager::new()));
    let (local, mut events) = member(
        "session_local",
        "native",
        SwarmLifecycleStatus::Ready,
        "local",
    );
    gov.swarm
        .members
        .write()
        .await
        .insert("session_local".into(), local);
    gov.swarm
        .swarms_by_id
        .write()
        .await
        .insert("native".into(), ["session_local".to_owned()].into());
    tokio::spawn(async move { while events.recv().await.is_some() {} });
    let hosted = SeatId(OpId::from_bytes([0x55; 16]));
    let dir = home.path().join("federation");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("roster-seats"),
        format!(
            "execute {} session_coord session_local {PEER} coord@root\n",
            hosted.0
        ),
    )
    .unwrap();
    let roster = Roster::new(dir);
    roster.refresh_bindings().unwrap();
    roster::activate_test(&roster);
    let swarm = ensured(&gov).await;
    let Reply::Snapshot(snapshot) = request(&gov, CLIENT, Request::Inspect { swarm }).await else {
        panic!("expected a snapshot")
    };
    assert!(
        snapshot.seats.iter().all(|seat| seat.id != hosted),
        "the host-side Execute row is not a governance seat: {:?}",
        snapshot.seats
    );
    assert_eq!(snapshot.seats.len(), 1);
    assert!(snapshot.seats[0].remote.is_none());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn remote_seat_transcript_is_a_typed_unavailable_not_silence() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    enroll(
        home.path(),
        CLIENT,
        "controller".parse().unwrap(),
        ["mission".parse().unwrap()].into(),
        ["mission".parse().unwrap()].into(),
        Default::default(),
    )
    .unwrap();
    let (snapshot, _) = inspect_remote(&fixture).await;
    let (mut live, task) = stream(
        &fixture.gov,
        CLIENT,
        &Request::Subscribe {
            swarm: fixture.swarm,
            after: snapshot.cursor,
            transcript: vec![TranscriptResume {
                seat: fixture.remote_seat,
                after: jcode_federation_types::governance::Position(0),
            }],
        },
    )
    .await;
    let mut seen_unavailable = false;
    for _ in 0..4 {
        match reply(&mut live).await {
            Reply::Replay {
                item: ReplayItem::TranscriptUnavailable { seat },
            } => {
                assert_eq!(seat, fixture.remote_seat);
                seen_unavailable = true;
                break;
            }
            Reply::Replay {
                item: ReplayItem::Heartbeat,
            } => continue,
            other => panic!("unexpected reply: {other:?}"),
        }
    }
    assert!(seen_unavailable);
    live.shutdown().await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn no_federation_keeps_inspect_and_stream_local() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    use jcode_swarm_core::SwarmLifecycleStatus;
    let gov = setup(home.path(), Arc::new(SessionManager::new()));
    let (local, mut events) = member(
        "session_local",
        "native",
        SwarmLifecycleStatus::Running,
        "local",
    );
    gov.swarm
        .members
        .write()
        .await
        .insert("session_local".into(), local);
    gov.swarm
        .swarms_by_id
        .write()
        .await
        .insert("native".into(), ["session_local".to_owned()].into());
    tokio::spawn(async move { while events.recv().await.is_some() {} });
    let swarm = ensured(&gov).await;
    let Reply::Snapshot(snapshot) = request(&gov, CLIENT, Request::Inspect { swarm }).await else {
        panic!("expected a snapshot")
    };
    assert_eq!(snapshot.seats.len(), 1);
    assert_eq!(snapshot.seats[0].status, SeatStatus::Running);
    assert!(snapshot.seats[0].remote.is_none());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn unresolved_remote_retry_stays_unknown_when_link_or_seat_changes() {
    let _lock = crate::storage::lock_test_env();
    let previous = jcode_env::var_os("JCODE_HOME");
    let home = tempfile::tempdir().unwrap();
    crate::env::set_var("JCODE_HOME", home.path());
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    let (_, seat) = inspect_remote(&fixture).await;
    let selector = SeatSelector {
        swarm: fixture.swarm,
        seat: seat.id,
    };
    let command = Command::Send {
        text: "lost receipt".into(),
    };
    let op = OpId::from_bytes([0x61; 16]);
    let service: MissionKey = "controller".parse().unwrap();
    let payload = payload_digest(&(selector, &command)).unwrap();
    fixture
        .gov
        .store
        .save_claim(
            &service,
            op,
            &super::store::Claim {
                payload,
                receipt: None,
            },
        )
        .unwrap();
    let submit = Request::Submit {
        op,
        seat: selector,
        command,
    };
    // No link: an unresolved earlier attempt must not become a definitive
    // refusal just because the current route is gone.
    assert_eq!(
        request(&fixture.gov, CLIENT, submit.clone()).await,
        Reply::Submitted {
            outcome: SubmitOutcome::Unknown { op }
        }
    );
    write_link(
        home.path(),
        &format!("{COORD} fox@ai-core {PEER} session_fox"),
    );
    fixture
        .roster
        .ingest(
            PEER,
            &fixture.binding,
            RosterReply::Event(SeatEvent {
                cursor: Cursor(2),
                lifecycle: SeatLifecycle::Stopped {
                    proof: StopProof {
                        op: OpId::from_bytes([0x62; 16]),
                    },
                },
            }),
            PathKind::Direct,
        )
        .unwrap();
    // The seat stopped while the outcome was unresolved: still unknown, not
    // seat_stopped.
    assert_eq!(
        request(&fixture.gov, CLIENT, submit).await,
        Reply::Submitted {
            outcome: SubmitOutcome::Unknown { op }
        }
    );
    restore_home(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn observe_binding_with_tools_projects_into_a_governance_seat() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let gov = setup(home.path(), Arc::new(SessionManager::new()));
    gov.swarm
        .swarms_by_id
        .write()
        .await
        .insert("native".into(), [COORD.to_owned()].into());
    let seat = SeatId(OpId::from_bytes([0x71; 16]));
    let dir = home.path().join("federation");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("roster-seats"),
        format!(
            "observe {} {COORD} session_fox {PEER} fox@ai-core tools=[\"bash\",\"read\"]\n",
            seat.0
        ),
    )
    .unwrap();
    let roster = Roster::new(dir);
    roster.refresh_bindings().unwrap();
    roster::activate_test(&roster);
    let binding = SeatBinding {
        seat,
        coordinator: COORD.parse().unwrap(),
        executor: "session_fox".parse().unwrap(),
    };
    roster
        .ingest(
            PEER,
            &binding,
            RosterReply::Event(SeatEvent {
                cursor: Cursor(1),
                lifecycle: SeatLifecycle::Running,
            }),
            PathKind::Direct,
        )
        .unwrap();
    let swarm = ensured(&gov).await;
    let Reply::Snapshot(snapshot) = request(&gov, CLIENT, Request::Inspect { swarm }).await else {
        panic!("expected a snapshot")
    };
    let projected: Vec<_> = snapshot.seats.iter().filter(|s| s.id == seat).collect();
    assert_eq!(projected.len(), 1, "tools= row must project exactly once");
    let projected = projected[0];
    assert_eq!(projected.status, SeatStatus::Running);
    let remote = projected.remote.as_ref().expect("remote facts");
    assert_eq!(remote.address, "fox@ai-core");
    assert_eq!(remote.host, "ai-core");
    let row = roster::rows_snapshot(COORD)
        .into_iter()
        .find(|row| row.seat_id == seat.0.to_string())
        .expect("roster row");
    assert_eq!(
        row.tools,
        Some(vec!["bash".to_string(), "read".to_string()])
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn remote_departure_reaches_stream_when_coordinator_leaves_swarm() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    let (snapshot, seat) = inspect_remote(&fixture).await;
    assert_eq!(seat.id, fixture.remote_seat);
    let (mut live, task) = stream(
        &fixture.gov,
        CLIENT,
        &Request::Subscribe {
            swarm: fixture.swarm,
            after: snapshot.cursor,
            transcript: Vec::new(),
        },
    )
    .await;
    assert_eq!(
        reply(&mut live).await,
        Reply::Replay {
            item: ReplayItem::Heartbeat
        }
    );
    {
        let mut swarms = fixture.gov.swarm.swarms_by_id.write().await;
        swarms.get_mut("native").unwrap().remove(COORD);
    }
    let item = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            match reply(&mut live).await {
                Reply::Replay {
                    item: ReplayItem::Heartbeat,
                } => continue,
                Reply::Replay { item } => break item,
                other => panic!("unexpected reply: {other:?}"),
            }
        }
    })
    .await
    .expect("departure item");
    match item {
        ReplayItem::SeatLeft { cursor, seat } => {
            assert_eq!(seat, fixture.remote_seat);
            assert!(cursor > snapshot.cursor);
        }
        other => panic!("expected seat_left, got {other:?}"),
    }
    let Reply::Snapshot(after) = request(
        &fixture.gov,
        CLIENT,
        Request::Inspect {
            swarm: fixture.swarm,
        },
    )
    .await
    else {
        panic!("expected snapshot")
    };
    assert!(
        after
            .seats
            .iter()
            .all(|seat| seat.id != fixture.remote_seat)
    );
    live.shutdown().await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn remote_submit_rechecks_claim_under_gate_for_concurrent_payload() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    let (_, seat) = inspect_remote(&fixture).await;
    let service: MissionKey = "controller".parse().unwrap();
    let selector = SeatSelector {
        swarm: fixture.swarm,
        seat: seat.id,
    };
    let first = Command::Send {
        text: "first payload".into(),
    };
    let second = Command::Send {
        text: "second payload".into(),
    };
    let op = OpId::from_bytes([0x72; 16]);
    let first_payload = payload_digest(&(selector, &first)).unwrap();
    fixture
        .gov
        .store
        .save_claim(
            &service,
            op,
            &super::store::Claim {
                payload: first_payload,
                receipt: None,
            },
        )
        .unwrap();
    let second_payload = payload_digest(&(selector, &second)).unwrap();
    let outcome = fixture
        .gov
        .submit_remote(CLIENT, op, selector, second, second_payload, false)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        SubmitOutcome::Refused {
            reason: Refusal::OpConflict,
            op: Some(op)
        }
    );
    assert_eq!(
        fixture
            .gov
            .store
            .claim(&service, op)
            .unwrap()
            .unwrap()
            .payload,
        first_payload
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn roster_row_removal_emits_one_remote_seat_left() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    let (snapshot, seat) = inspect_remote(&fixture).await;
    assert_eq!(seat.id, fixture.remote_seat);
    let (mut live, task) = stream(
        &fixture.gov,
        CLIENT,
        &Request::Subscribe {
            swarm: fixture.swarm,
            after: snapshot.cursor,
            transcript: Vec::new(),
        },
    )
    .await;
    std::fs::write(home.path().join("federation/roster-seats"), "").unwrap();
    fixture.roster.refresh_bindings().unwrap();
    let Reply::Snapshot(after) = request(
        &fixture.gov,
        CLIENT,
        Request::Inspect {
            swarm: fixture.swarm,
        },
    )
    .await
    else {
        panic!("expected snapshot")
    };
    assert!(
        after
            .seats
            .iter()
            .all(|seat| seat.id != fixture.remote_seat)
    );
    let mut lefts = 0usize;
    loop {
        match maybe_reply(&mut live, Duration::from_millis(700)).await {
            Some(Reply::Replay {
                item: ReplayItem::Heartbeat,
            }) => continue,
            Some(Reply::Replay {
                item: ReplayItem::SeatLeft { seat: left, .. },
            }) => {
                if left == fixture.remote_seat {
                    lefts += 1;
                }
            }
            Some(other) => panic!("unexpected reply: {other:?}"),
            None => break,
        }
    }
    assert_eq!(lefts, 1, "one seat_left for one removed roster row");
    live.shutdown().await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn coordinator_rejoin_reannounces_remote_seat_once_without_dup_refresh_arrival() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    let (snapshot, seat) = inspect_remote(&fixture).await;
    assert_eq!(seat.id, fixture.remote_seat);
    let (mut live, task) = stream(
        &fixture.gov,
        CLIENT,
        &Request::Subscribe {
            swarm: fixture.swarm,
            after: snapshot.cursor,
            transcript: Vec::new(),
        },
    )
    .await;
    assert_eq!(
        reply(&mut live).await,
        Reply::Replay {
            item: ReplayItem::Heartbeat
        }
    );
    fixture
        .gov
        .swarm
        .swarms_by_id
        .write()
        .await
        .get_mut("native")
        .unwrap()
        .remove(COORD);
    let _ = request(
        &fixture.gov,
        CLIENT,
        Request::Inspect {
            swarm: fixture.swarm,
        },
    )
    .await;
    let departure = loop {
        match reply(&mut live).await {
            Reply::Replay {
                item: ReplayItem::Heartbeat,
            } => continue,
            Reply::Replay {
                item: ReplayItem::SeatLeft { cursor, seat, .. },
            } if seat == fixture.remote_seat => break cursor,
            other => panic!("unexpected replay: {other:?}"),
        }
    };
    fixture
        .gov
        .swarm
        .swarms_by_id
        .write()
        .await
        .get_mut("native")
        .unwrap()
        .insert(COORD.to_owned());
    let _ = request(
        &fixture.gov,
        CLIENT,
        Request::Inspect {
            swarm: fixture.swarm,
        },
    )
    .await;
    let mut arrivals = Vec::new();
    loop {
        match maybe_reply(&mut live, Duration::from_millis(700)).await {
            Some(Reply::Replay {
                item: ReplayItem::Heartbeat,
            }) => continue,
            Some(Reply::Replay {
                item:
                    ReplayItem::SeatStatus {
                        cursor,
                        seat,
                        status,
                        ..
                    },
            }) if seat == fixture.remote_seat && cursor > departure => {
                arrivals.push(status);
            }
            Some(other) => panic!("unexpected reply: {other:?}"),
            None => break,
        }
    }
    assert_eq!(
        arrivals,
        vec![SeatStatus::Running],
        "one re-announcement with current status after rejoin"
    );

    // A new row that becomes visible through an ordinary refresh must not be
    // announced twice by the visibility sync.
    let second = SeatId(OpId::from_bytes([0x73; 16]));
    std::fs::write(
        home.path().join("federation/roster-seats"),
        format!(
            "observe {} {COORD} session_fox {PEER} fox@ai-core\nobserve {} {COORD} session_fox2 {PEER} fox2@ai-core\n",
            fixture.remote_seat.0, second.0
        ),
    )
    .unwrap();
    fixture.roster.refresh_bindings().unwrap();
    let _ = request(
        &fixture.gov,
        CLIENT,
        Request::Inspect {
            swarm: fixture.swarm,
        },
    )
    .await;
    let mut second_statuses = Vec::new();
    loop {
        match maybe_reply(&mut live, Duration::from_millis(700)).await {
            Some(Reply::Replay {
                item: ReplayItem::Heartbeat,
            }) => continue,
            Some(Reply::Replay {
                item: ReplayItem::SeatStatus { seat, status, .. },
            }) if seat == second => second_statuses.push(status),
            Some(other) => panic!("unexpected reply: {other:?}"),
            None => break,
        }
    }
    assert_eq!(
        second_statuses,
        vec![SeatStatus::Pending],
        "ordinary refresh arrival is announced once"
    );
    live.shutdown().await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn tagged_membership_entry_is_only_visible_to_its_own_swarm() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    let (snapshot_a, seat) = inspect_remote(&fixture).await;
    assert_eq!(seat.id, fixture.remote_seat);
    enroll(
        home.path(),
        OTHER,
        "other".parse().unwrap(),
        ["other-mission".parse().unwrap()].into(),
        Default::default(),
        [("other-mission".parse().unwrap(), "native-b".to_owned())].into(),
    )
    .unwrap();
    let Reply::Ensured { swarm: swarm_b } = request(
        &fixture.gov,
        OTHER,
        Request::EnsureSwarm {
            op: OpId::from_bytes([0x74; 16]),
            mission: "other-mission".parse().unwrap(),
            spec: Default::default(),
        },
    )
    .await
    else {
        panic!("expected second swarm")
    };
    let Reply::Snapshot(snapshot_b) =
        request(&fixture.gov, OTHER, Request::Inspect { swarm: swarm_b }).await
    else {
        panic!("expected second snapshot")
    };
    assert!(
        snapshot_b
            .seats
            .iter()
            .all(|seat| seat.id != fixture.remote_seat)
    );

    // Coordinator session moves from swarm A to swarm B while its roster row
    // stays. Sync B first, then A.
    {
        let mut swarms = fixture.gov.swarm.swarms_by_id.write().await;
        swarms.get_mut("native").unwrap().remove(COORD);
        swarms
            .entry("native-b".into())
            .or_default()
            .insert(COORD.to_owned());
    }
    let _ = request(&fixture.gov, OTHER, Request::Inspect { swarm: swarm_b }).await;
    let _ = request(
        &fixture.gov,
        CLIENT,
        Request::Inspect {
            swarm: fixture.swarm,
        },
    )
    .await;
    let (mut stream_a, task_a) = stream(
        &fixture.gov,
        CLIENT,
        &Request::Subscribe {
            swarm: fixture.swarm,
            after: snapshot_a.cursor,
            transcript: Vec::new(),
        },
    )
    .await;
    let (mut stream_b, task_b) = stream(
        &fixture.gov,
        OTHER,
        &Request::Subscribe {
            swarm: swarm_b,
            after: snapshot_b.cursor,
            transcript: Vec::new(),
        },
    )
    .await;

    let mut a_present = true;
    let mut a_saw_left = false;
    loop {
        match maybe_reply(&mut stream_a, Duration::from_millis(800)).await {
            Some(Reply::Replay {
                item: ReplayItem::Heartbeat,
            }) => continue,
            Some(Reply::Replay {
                item: ReplayItem::SeatLeft { seat: left, .. },
            }) if left == fixture.remote_seat => {
                a_present = false;
                a_saw_left = true;
            }
            Some(Reply::Replay {
                item: ReplayItem::SeatStatus { seat: changed, .. },
            }) if changed == fixture.remote_seat => a_present = true,
            Some(other) => panic!("unexpected A reply: {other:?}"),
            None => break,
        }
    }
    assert!(a_saw_left);
    assert!(!a_present, "A must end with the seat gone");

    let mut b_present = false;
    let mut b_saw_status = false;
    loop {
        match maybe_reply(&mut stream_b, Duration::from_millis(800)).await {
            Some(Reply::Replay {
                item: ReplayItem::Heartbeat,
            }) => continue,
            Some(Reply::Replay {
                item: ReplayItem::SeatStatus { seat: changed, .. },
            }) if changed == fixture.remote_seat => {
                b_present = true;
                b_saw_status = true;
            }
            Some(Reply::Replay {
                item: ReplayItem::SeatLeft { seat: left, .. },
            }) if left == fixture.remote_seat => b_present = false,
            Some(other) => panic!("unexpected B reply: {other:?}"),
            None => break,
        }
    }
    assert!(b_saw_status, "B must see the seat arrive");
    assert!(b_present, "B must end with the seat present");
    stream_a.shutdown().await.unwrap();
    task_a.abort();
    assert!(task_a.await.unwrap_err().is_cancelled());
    stream_b.shutdown().await.unwrap();
    task_b.abort();
    assert!(task_b.await.unwrap_err().is_cancelled());
}

async fn native_status_event(gov: &Governance, swarm_id: &str, session: &str, status: &str) {
    crate::server::record_swarm_event(
        &gov.swarm.event_history,
        &gov.swarm.event_counter,
        &gov.swarm.event_tx,
        session.to_owned(),
        None,
        Some(swarm_id.to_owned()),
        crate::server::SwarmEventType::StatusChange {
            old_status: "ready".into(),
            new_status: status.into(),
        },
    )
    .await;
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn remote_changes_before_first_native_event_replay_without_gap() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    let (snapshot, _) = inspect_remote(&fixture).await;
    let after_first_remote = snapshot.cursor;
    fixture
        .roster
        .ingest(
            PEER,
            &fixture.binding,
            RosterReply::Event(SeatEvent {
                cursor: Cursor(2),
                lifecycle: SeatLifecycle::Waiting,
            }),
            PathKind::Direct,
        )
        .unwrap();
    let _ = inspect_remote(&fixture).await;
    fixture
        .roster
        .ingest(
            PEER,
            &fixture.binding,
            RosterReply::Event(SeatEvent {
                cursor: Cursor(3),
                lifecycle: SeatLifecycle::Completed,
            }),
            PathKind::Direct,
        )
        .unwrap();
    let _ = inspect_remote(&fixture).await;
    native_status_event(&fixture.gov, "native", "session_local", "running").await;

    let (mut live, task) = stream(
        &fixture.gov,
        CLIENT,
        &Request::Subscribe {
            swarm: fixture.swarm,
            after: after_first_remote,
            transcript: Vec::new(),
        },
    )
    .await;
    let mut statuses = Vec::new();
    loop {
        match maybe_reply(&mut live, Duration::from_millis(800)).await {
            Some(Reply::Replay {
                item: ReplayItem::Heartbeat,
            }) => continue,
            Some(Reply::Replay {
                item: ReplayItem::SeatStatus { seat, status, .. },
            }) => {
                if seat == fixture.remote_seat {
                    statuses.push(status);
                }
            }
            Some(Reply::Replay {
                item: ReplayItem::Gap { .. },
            }) => panic!("spurious gap before first native event"),
            Some(other) => panic!("unexpected reply: {other:?}"),
            None => break,
        }
    }
    assert!(statuses.contains(&SeatStatus::Waiting), "{statuses:?}");
    assert!(statuses.contains(&SeatStatus::Completed), "{statuses:?}");
    live.shutdown().await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[test]
fn full_native_history_still_produces_a_gap_after_eviction() {
    let epoch = super::projection::Epoch::new(1).unwrap();
    let mut history = std::collections::VecDeque::new();
    for id in 1001..=6000u64 {
        history.push_back(crate::server::SwarmEvent {
            id,
            session_id: "session_local".into(),
            session_name: None,
            swarm_id: Some("native".into()),
            event: crate::server::SwarmEventType::StatusChange {
                old_status: "ready".into(),
                new_status: "running".into(),
            },
            timestamp: std::time::Instant::now(),
            absolute_time: std::time::SystemTime::now(),
        });
    }
    let swarm = SwarmId(OpId::from_bytes([0x79; 16]));
    let (_, items) = epoch.replay(
        &history,
        &[],
        None,
        swarm,
        Some("native"),
        epoch.cursor(900),
        Cursor(0),
    );
    assert!(
        matches!(items.first(), Some(ReplayItem::Gap { .. })),
        "an evicted cursor needs a gap: {items:?}"
    );
}

fn enroll_scopes(home: &Path, scopes: &[&str]) {
    enroll(
        home,
        CLIENT,
        "controller".parse().unwrap(),
        scopes.iter().map(|scope| scope.parse().unwrap()).collect(),
        Default::default(),
        Default::default(),
    )
    .unwrap();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn submit_rechecks_scope_after_gate_for_local_seat() {
    let _lock = crate::storage::lock_test_env();
    let previous = jcode_env::var_os("JCODE_HOME");
    let home = tempfile::tempdir().unwrap();
    crate::env::set_var("JCODE_HOME", home.path());
    let (gov, session) = super::tests::governance_with_member(home.path()).await;
    let swarm = ensured(&gov).await;
    let Reply::Snapshot(snapshot) = request(&gov, CLIENT, Request::Inspect { swarm }).await else {
        panic!("expected snapshot")
    };
    assert_eq!(snapshot.seats.len(), 1);
    let selector = SeatSelector {
        swarm,
        seat: snapshot.seats[0].id,
    };
    assert_eq!(selector.seat, super::projection::seat_id(swarm, &session));
    let gate = gov.writes.lock().await;
    let task_gov = gov.clone();
    let submit = tokio::spawn(async move {
        request(
            &task_gov,
            CLIENT,
            Request::Submit {
                op: OP,
                seat: selector,
                command: Command::Send {
                    text: "blocked by scope removal".into(),
                },
            },
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    enroll_scopes(home.path(), &["other-mission"]);
    drop(gate);
    assert_eq!(
        submit.await.unwrap(),
        Reply::Submitted {
            outcome: SubmitOutcome::Refused {
                reason: Refusal::NotVisible,
                op: Some(OP)
            }
        }
    );
    let service: MissionKey = "controller".parse().unwrap();
    let claim = gov.store.claim(&service, OP).unwrap();
    assert!(
        claim.is_none() || claim.unwrap().receipt.is_none(),
        "no receipt stored for a scope-removed submit"
    );
    restore_home(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn submit_rechecks_scope_after_gate_for_remote_seat() {
    let _lock = crate::storage::lock_test_env();
    let previous = jcode_env::var_os("JCODE_HOME");
    let home = tempfile::tempdir().unwrap();
    let receiver = tempfile::tempdir().unwrap();
    crate::env::set_var("JCODE_HOME", home.path());
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    write_link(
        home.path(),
        &format!("{COORD} fox@ai-core {PEER} session_fox"),
    );
    let wakes = Arc::new(AtomicU64::new(0));
    let (requests, _drop_reply) = start_transport(receiver.path(), wakes);
    let (_, seat) = inspect_remote(&fixture).await;
    let selector = SeatSelector {
        swarm: fixture.swarm,
        seat: seat.id,
    };

    let gate = fixture.gov.writes.lock().await;
    let task_gov = fixture.gov.clone();
    let send = tokio::spawn(async move {
        request(
            &task_gov,
            CLIENT,
            Request::Submit {
                op: OP,
                seat: selector,
                command: Command::Send {
                    text: "blocked remote send".into(),
                },
            },
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    enroll_scopes(home.path(), &["other-mission"]);
    drop(gate);
    assert_eq!(
        send.await.unwrap(),
        Reply::Submitted {
            outcome: SubmitOutcome::Refused {
                reason: Refusal::NotVisible,
                op: Some(OP)
            }
        }
    );
    assert_eq!(requests.load(Ordering::SeqCst), 0, "no remote message sent");

    enroll_scopes(home.path(), &["mission"]);
    let stop_op = OpId::from_bytes([0x75; 16]);
    let gate = fixture.gov.writes.lock().await;
    let task_gov = fixture.gov.clone();
    let stop = tokio::spawn(async move {
        request(
            &task_gov,
            CLIENT,
            Request::Submit {
                op: stop_op,
                seat: selector,
                command: Command::Stop {},
            },
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    enroll_scopes(home.path(), &["other-mission"]);
    drop(gate);
    assert_eq!(
        stop.await.unwrap(),
        Reply::Submitted {
            outcome: SubmitOutcome::Refused {
                reason: Refusal::NotVisible,
                op: Some(stop_op)
            }
        }
    );
    enroll_scopes(home.path(), &["mission"]);
    let (_, seat_after) = inspect_remote(&fixture).await;
    assert_eq!(seat_after.remote.unwrap().stop, None);
    let service: MissionKey = "controller".parse().unwrap();
    assert!(fixture.gov.store.claim(&service, OP).unwrap().is_none());
    assert!(
        fixture
            .gov
            .store
            .claim(&service, stop_op)
            .unwrap()
            .is_none()
    );
    restore_home(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn quiet_swarm_resume_after_remote_eviction_gaps_once() {
    use crate::protocol::swarm_roster::{Execution, RosterLifecycle, RosterLink, RosterRow};

    let _lock = crate::storage::lock_test_env();
    let previous = jcode_env::var_os("JCODE_HOME");
    let home = tempfile::tempdir().unwrap();
    crate::env::set_var("JCODE_HOME", home.path());
    let gov = setup(home.path(), Arc::new(SessionManager::new()));
    let _swarm_a = ensured(&gov).await;
    enroll(
        home.path(),
        OTHER,
        "other".parse().unwrap(),
        ["other-mission".parse().unwrap()].into(),
        Default::default(),
        [("other-mission".parse().unwrap(), "native-b".to_owned())].into(),
    )
    .unwrap();
    let Reply::Ensured { swarm: _swarm_b } = request(
        &gov,
        OTHER,
        Request::EnsureSwarm {
            op: OpId::from_bytes([0x76; 16]),
            mission: "other-mission".parse().unwrap(),
            spec: Default::default(),
        },
    )
    .await
    else {
        panic!("expected second swarm")
    };
    gov.swarm
        .swarms_by_id
        .write()
        .await
        .insert("native-b".into(), ["session_b".to_owned()].into());
    let Reply::Snapshot(_) = request(&gov, OTHER, Request::Inspect { swarm: _swarm_b }).await
    else {
        panic!("expected second snapshot")
    };
    let Reply::Snapshot(old) = request(&gov, CLIENT, Request::Inspect { swarm: _swarm_a }).await
    else {
        panic!("expected old snapshot")
    };
    let seat = SeatId(OpId::from_bytes([0x77; 16]));
    let mut row = RosterRow {
        seat_id: seat.0.to_string(),
        address: "b@ai-core".into(),
        host: "ai-core".into(),
        execution: Some(Execution {
            lifecycle: RosterLifecycle::Running,
            source_cursor: 0,
        }),
        link: RosterLink::Connected,
        path: None,
        last_seen_unix_ms: None,
        gap: None,
        history_hole: None,
        stop: None,
        hosted_here: false,
        coordinator: None,
        tools: None,
        best_effort_stop: false,
    };
    let mut rows = vec![("session_b".to_owned(), row.clone())];
    for i in 0..4097u64 {
        row.execution = Some(Execution {
            lifecycle: if i % 2 == 0 {
                RosterLifecycle::Waiting
            } else {
                RosterLifecycle::Running
            },
            source_cursor: i + 1,
        });
        rows[0].1 = row.clone();
        gov.remote
            .refresh(&rows, gov.epoch, &gov.swarm.event_counter);
    }
    let first = gov
        .subscribe_replay(CLIENT, _swarm_a, old.cursor)
        .await
        .unwrap()
        .unwrap();
    let resume_after = match first.items.first() {
        Some(ReplayItem::Gap { resume_after }) => *resume_after,
        other => panic!("expected a gap on first resume, got {other:?}"),
    };
    assert_eq!(
        first
            .items
            .iter()
            .filter(|item| matches!(item, ReplayItem::Gap { .. }))
            .count(),
        1
    );
    let Reply::Snapshot(snapshot) =
        request(&gov, CLIENT, Request::Inspect { swarm: _swarm_a }).await
    else {
        panic!("expected snapshot after gap")
    };
    assert_eq!(snapshot.cursor, resume_after);
    assert_eq!(first.cursor, resume_after);
    let mut gaps = 1usize;
    let mut cursor = snapshot.cursor;
    for _ in 0..2 {
        let tick = gov
            .subscribe_replay(CLIENT, _swarm_a, cursor)
            .await
            .unwrap()
            .unwrap();
        gaps += tick
            .items
            .iter()
            .filter(|item| matches!(item, ReplayItem::Gap { .. }))
            .count();
        cursor = tick.cursor;
    }
    assert_eq!(gaps, 1, "one gap over three iterations");
    assert_eq!(cursor, resume_after);
    restore_home(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn coordinator_leave_and_row_removal_overlap_emit_one_seat_left() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    let (snapshot, seat) = inspect_remote(&fixture).await;
    assert_eq!(seat.id, fixture.remote_seat);
    let (mut live, task) = stream(
        &fixture.gov,
        CLIENT,
        &Request::Subscribe {
            swarm: fixture.swarm,
            after: snapshot.cursor,
            transcript: Vec::new(),
        },
    )
    .await;
    std::fs::write(home.path().join("federation/roster-seats"), "").unwrap();
    fixture.roster.refresh_bindings().unwrap();
    fixture
        .gov
        .swarm
        .swarms_by_id
        .write()
        .await
        .get_mut("native")
        .unwrap()
        .remove(COORD);
    // Touch inspect so both inputs are reconciled before the subscriber reads.
    let _ = request(
        &fixture.gov,
        CLIENT,
        Request::Inspect {
            swarm: fixture.swarm,
        },
    )
    .await;
    let mut lefts = 0usize;
    loop {
        match maybe_reply(&mut live, Duration::from_millis(800)).await {
            Some(Reply::Replay {
                item: ReplayItem::Heartbeat,
            }) => continue,
            Some(Reply::Replay {
                item: ReplayItem::SeatLeft { seat: left, .. },
            }) if left == fixture.remote_seat => lefts += 1,
            Some(Reply::Replay { .. }) => {}
            Some(other) => panic!("unexpected reply: {other:?}"),
            None => break,
        }
    }
    assert_eq!(lefts, 1, "overlapping leave and removal emit one departure");
    live.shutdown().await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[test]
fn randomized_visibility_reconciles_replay_for_two_swarms() {
    use crate::protocol::swarm_roster::{Execution, RosterLifecycle, RosterLink, RosterRow};
    use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

    fn lcg(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *state >> 33
    }
    fn seat_for(index: usize) -> SeatId {
        let mut bytes = [0u8; 16];
        bytes[0] = index as u8 + 1;
        SeatId(OpId::from_bytes(bytes))
    }
    fn lifecycle(index: usize) -> RosterLifecycle {
        match index % 6 {
            0 => RosterLifecycle::Idle,
            1 => RosterLifecycle::Running,
            2 => RosterLifecycle::Waiting,
            3 => RosterLifecycle::Blocked,
            4 => RosterLifecycle::Completed,
            _ => RosterLifecycle::Failed,
        }
    }
    fn status(lifecycle: RosterLifecycle) -> SeatStatus {
        match lifecycle {
            RosterLifecycle::Idle => SeatStatus::Ready,
            RosterLifecycle::Running => SeatStatus::Running,
            RosterLifecycle::Waiting => SeatStatus::Waiting,
            RosterLifecycle::Blocked => SeatStatus::Blocked,
            RosterLifecycle::Completed => SeatStatus::Completed,
            RosterLifecycle::Failed => SeatStatus::Failed,
            RosterLifecycle::Stopped { .. } => SeatStatus::Stopped,
        }
    }
    fn row_for(index: usize, lifecycle: RosterLifecycle) -> RosterRow {
        RosterRow {
            seat_id: seat_for(index).0.to_string(),
            address: "row@ai-core".into(),
            host: "ai-core".into(),
            execution: Some(Execution {
                lifecycle,
                source_cursor: 0,
            }),
            link: RosterLink::Connected,
            path: None,
            last_seen_unix_ms: None,
            gap: None,
            history_hole: None,
            stop: None,
            hosted_here: false,
            coordinator: None,
            tools: None,
            best_effort_stop: false,
        }
    }
    fn visible_map(
        seats: &[Option<(String, RosterLifecycle)>],
        sessions: &HashSet<String>,
    ) -> BTreeMap<SeatId, SeatStatus> {
        seats
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let (session, lifecycle) = entry.as_ref()?;
                sessions
                    .contains(session)
                    .then(|| (seat_for(index), status(lifecycle.clone())))
            })
            .collect()
    }
    fn rows(seats: &[Option<(String, RosterLifecycle)>]) -> Vec<(String, RosterRow)> {
        seats
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let (session, lifecycle) = entry.as_ref()?;
                Some((session.clone(), row_for(index, lifecycle.clone())))
            })
            .collect()
    }

    let epoch = super::projection::Epoch::new(1).unwrap();
    let counter = AtomicU64::new(1);
    let remote = super::remote::RemoteSeats::new();
    let swarm_a = SwarmId(OpId::from_bytes([0xa1; 16]));
    let swarm_b = SwarmId(OpId::from_bytes([0xb2; 16]));
    let session_names = ["s1", "s2", "s3", "s4"];
    let mut sessions: HashMap<SwarmId, HashSet<String>> = HashMap::from([
        (
            swarm_a,
            ["s1", "s2"].into_iter().map(str::to_owned).collect(),
        ),
        (swarm_b, ["s3"].into_iter().map(str::to_owned).collect()),
    ]);
    let mut seats: Vec<Option<(String, RosterLifecycle)>> = vec![None; 24];
    seats[0] = Some(("s1".into(), RosterLifecycle::Running));
    seats[1] = Some(("s2".into(), RosterLifecycle::Waiting));
    seats[2] = Some(("s3".into(), RosterLifecycle::Completed));
    remote.refresh(&rows(&seats), epoch, &counter);
    remote.sync_visibility(swarm_a, &sessions[&swarm_a], epoch, &counter);
    remote.sync_visibility(swarm_b, &sessions[&swarm_b], epoch, &counter);

    let mut cursors: HashMap<SwarmId, Cursor> =
        HashMap::from([(swarm_a, epoch.base()), (swarm_b, epoch.base())]);
    let mut seen: HashMap<SwarmId, BTreeMap<SeatId, SeatStatus>> = HashMap::from([
        (swarm_a, visible_map(&seats, &sessions[&swarm_a])),
        (swarm_b, visible_map(&seats, &sessions[&swarm_b])),
    ]);
    let mut last_left: HashMap<SwarmId, HashSet<SeatId>> =
        HashMap::from([(swarm_a, HashSet::new()), (swarm_b, HashSet::new())]);
    let mut rng = 0x9e3779b97f4a7c15u64;

    for _ in 0..160 {
        match lcg(&mut rng) % 5 {
            0 => {
                for _ in 0..4 {
                    let index = (lcg(&mut rng) as usize) % seats.len();
                    if seats[index].is_none() {
                        seats[index] = Some((
                            session_names[(lcg(&mut rng) as usize) % session_names.len()]
                                .to_owned(),
                            lifecycle(lcg(&mut rng) as usize),
                        ));
                        break;
                    }
                }
                remote.refresh(&rows(&seats), epoch, &counter);
            }
            1 => {
                let active: Vec<usize> = seats
                    .iter()
                    .enumerate()
                    .filter_map(|(index, entry)| entry.is_some().then_some(index))
                    .collect();
                if let Some(index) = active.get((lcg(&mut rng) as usize) % active.len().max(1)) {
                    if let Some((_, current)) = seats[*index].as_mut() {
                        *current = lifecycle(lcg(&mut rng) as usize);
                    }
                    remote.refresh(&rows(&seats), epoch, &counter);
                }
            }
            2 => {
                let active: Vec<usize> = seats
                    .iter()
                    .enumerate()
                    .filter_map(|(index, entry)| entry.is_some().then_some(index))
                    .collect();
                if let Some(index) = active.get((lcg(&mut rng) as usize) % active.len().max(1)) {
                    seats[*index] = None;
                    remote.refresh(&rows(&seats), epoch, &counter);
                }
            }
            3 | 4 => {
                let swarm = if lcg(&mut rng) % 2 == 0 {
                    swarm_a
                } else {
                    swarm_b
                };
                let session = session_names[(lcg(&mut rng) as usize) % session_names.len()];
                if lcg(&mut rng) % 2 == 0 {
                    sessions.get_mut(&swarm).unwrap().insert(session.to_owned());
                } else {
                    sessions.get_mut(&swarm).unwrap().remove(session);
                }
                remote.sync_visibility(swarm, &sessions[&swarm], epoch, &counter);
            }
            _ => unreachable!(),
        }
        for swarm in [swarm_a, swarm_b] {
            let window = remote.window(swarm);
            let history = VecDeque::new();
            let (next, items) = epoch.replay(
                &history,
                &window.entries,
                window.floor,
                swarm,
                Some("native"),
                cursors[&swarm],
                Cursor(0),
            );
            let state = seen.get_mut(&swarm).unwrap();
            let lefts = last_left.get_mut(&swarm).unwrap();
            for item in items {
                match item {
                    ReplayItem::SeatStatus { seat, status, .. } => {
                        state.insert(seat, status);
                        lefts.remove(&seat);
                    }
                    ReplayItem::SeatLeft { seat, .. } => {
                        assert!(
                            state.remove(&seat).is_some(),
                            "left announced for an unseen seat"
                        );
                        assert!(lefts.insert(seat), "seat announced as left twice in a row");
                    }
                    ReplayItem::Gap { .. } => panic!("unexpected gap"),
                    _ => {}
                }
            }
            assert_eq!(
                state,
                &visible_map(&seats, &sessions[&swarm]),
                "replayed stream must match visible({swarm:?})"
            );
            cursors.insert(swarm, next);
        }
    }
}

#[derive(Default)]
struct CountWakes {
    wakes: Arc<AtomicU64>,
}

impl Wakes for CountWakes {
    fn session_exists(&self, session: &jcode_federation_types::SessionKey) -> bool {
        session.as_str() == "session_fox"
    }

    fn wake(&self, _delivery: &Delivery) -> anyhow::Result<()> {
        self.wakes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn progress(&self, _delivery: &Delivery) -> anyhow::Result<Progress> {
        Ok(Progress::Queued)
    }
}

fn write_link(dir: &Path, line: &str) {
    std::fs::create_dir_all(dir.join("federation")).unwrap();
    std::fs::write(dir.join("federation").join("links"), format!("{line}\n")).unwrap();
}

fn start_transport(
    receiver_dir: &Path,
    wakes: Arc<AtomicU64>,
) -> (Arc<AtomicU64>, Arc<AtomicBool>) {
    let receiver_links = receiver_dir.join("links");
    std::fs::write(
        &receiver_links,
        format!("session_fox coord@root {SELF_DAEMON} session_root\n"),
    )
    .unwrap();
    let inbox = Arc::new(
        Inbox::open(
            receiver_dir.join("inbox"),
            receiver_links,
            CountWakes {
                wakes: Arc::clone(&wakes),
            },
        )
        .unwrap(),
    );
    let (outbox, mut outgoing) = Outbox::channel();
    #[cfg(feature = "federation-blobs")]
    let blobs =
        Arc::new(super::super::blobs::BlobStore::open(&receiver_dir.join("blobs")).unwrap());
    #[cfg(feature = "federation-blobs")]
    send::register(outbox, blobs);
    #[cfg(not(feature = "federation-blobs"))]
    send::register(outbox);
    let requests = Arc::new(AtomicU64::new(0));
    let drop_reply = Arc::new(AtomicBool::new(false));
    let (requests_task, drop_task, inbox_task) = (
        Arc::clone(&requests),
        Arc::clone(&drop_reply),
        Arc::clone(&inbox),
    );
    tokio::spawn(async move {
        while let Some(outgoing) = outgoing.recv().await {
            let reply = match &outgoing.request {
                jcode_federation_types::Request::Command(command) => {
                    requests_task.fetch_add(1, Ordering::SeqCst);
                    inbox_task.command(SELF_DAEMON, command.clone())
                }
                other => {
                    jcode_federation_types::Reply::Refused(jcode_federation_types::Refusal::new(
                        jcode_federation_types::RefusalKind::Unsupported,
                        format!("test transport: {other:?}"),
                    ))
                }
            };
            if drop_task.swap(false, Ordering::SeqCst) {
                drop(outgoing.reply);
            } else {
                let _ = outgoing.reply.send(Ok(reply));
            }
        }
    });
    (requests, drop_reply)
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn remote_send_delivers_once_across_repeats_and_a_dropped_link() {
    let _lock = crate::storage::lock_test_env();
    let previous = jcode_env::var_os("JCODE_HOME");
    let home = tempfile::tempdir().unwrap();
    let receiver = tempfile::tempdir().unwrap();
    crate::env::set_var("JCODE_HOME", home.path());
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    write_link(
        home.path(),
        &format!("{COORD} fox@ai-core {PEER} session_fox"),
    );
    let wakes = Arc::new(AtomicU64::new(0));
    let (requests, drop_reply) = start_transport(receiver.path(), Arc::clone(&wakes));
    drop_reply.store(true, Ordering::SeqCst);

    let (_, seat) = inspect_remote(&fixture).await;
    let selector = SeatSelector {
        swarm: fixture.swarm,
        seat: seat.id,
    };
    let command = Command::Send {
        text: "one delivery".into(),
    };
    let send = Request::Submit {
        op: OP,
        seat: selector,
        command: command.clone(),
    };
    let Reply::Submitted {
        outcome: SubmitOutcome::Receipt(first),
    } = request(&fixture.gov, CLIENT, send.clone()).await
    else {
        panic!("expected a send receipt")
    };
    assert!(matches!(first.effect, Effect::MessageAccepted { .. }));
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        1,
        "one delivery after a dropped reply"
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "the retry reused the operation ID"
    );

    // Submitting the same governance key again returns the same receipt and
    // sends nothing more.
    assert_eq!(
        request(&fixture.gov, CLIENT, send.clone()).await,
        Reply::Submitted {
            outcome: SubmitOutcome::Receipt(first.clone())
        }
    );
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert_eq!(wakes.load(Ordering::SeqCst), 1);

    // A sender that lost its receipt (the link dropped before it could store
    // one) retries the same governance key: the remote operation ID is the
    // same, so the receiver returns the same receipt and wakes once.
    let service: MissionKey = "controller".parse().unwrap();
    let payload = payload_digest(&(selector, &command)).unwrap();
    fixture
        .gov
        .store
        .save_claim(
            &service,
            OP,
            &super::store::Claim {
                payload,
                receipt: None,
            },
        )
        .unwrap();
    let Reply::Submitted {
        outcome: SubmitOutcome::Receipt(retried),
    } = request(&fixture.gov, CLIENT, send).await
    else {
        panic!("expected the same receipt")
    };
    assert_eq!(retried, first);
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        1,
        "the retry did not deliver twice"
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        3,
        "the retry reached the receiver"
    );
    restore_home(previous);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn remote_send_with_marker_reuses_receipt_after_lost_receipt() {
    let _lock = crate::storage::lock_test_env();
    let previous = jcode_env::var_os("JCODE_HOME");
    let home = tempfile::tempdir().unwrap();
    crate::env::set_var("JCODE_HOME", home.path());
    let fixture = fixture(home.path(), SeatLifecycle::Running).await;
    write_link(
        home.path(),
        &format!("{COORD} fox@ai-core {PEER} session_fox"),
    );
    let work = home.path().join("coord-work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("note"), b"marker payload").unwrap();
    let session = crate::session::Session::create_with_id(COORD.to_owned(), None, None);
    let mut value = serde_json::to_value(&session).unwrap();
    value["working_dir"] = serde_json::json!(work.to_string_lossy().to_string());
    let session_path = crate::session::session_path(COORD).unwrap();
    std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
    std::fs::write(&session_path, serde_json::to_vec(&value).unwrap()).unwrap();

    let wakes = Arc::new(AtomicU64::new(0));
    let (outbox, mut outgoing) = Outbox::channel();
    #[cfg(feature = "federation-blobs")]
    let blobs = Arc::new(super::super::blobs::BlobStore::open(&home.path().join("blobs")).unwrap());
    #[cfg(feature = "federation-blobs")]
    send::register(outbox, blobs);
    #[cfg(not(feature = "federation-blobs"))]
    send::register(outbox);
    let responder_wakes = Arc::clone(&wakes);
    tokio::spawn(async move {
        let mut seen: std::collections::HashMap<
            OpId,
            (
                jcode_federation_types::Digest,
                jcode_federation_types::Receipt,
            ),
        > = std::collections::HashMap::new();
        while let Some(outgoing) = outgoing.recv().await {
            let reply = match &outgoing.request {
                jcode_federation_types::Request::Command(command) => {
                    let digest = command.body.digest().expect("digest");
                    if let Some((prior, receipt)) = seen.get(&command.op) {
                        if *prior == digest {
                            jcode_federation_types::Reply::Receipt(receipt.clone())
                        } else {
                            jcode_federation_types::Reply::Refused(
                                jcode_federation_types::Refusal::new(
                                    jcode_federation_types::RefusalKind::OpConflict,
                                    "operation digest differs",
                                ),
                            )
                        }
                    } else {
                        let receipt = jcode_federation_types::Receipt {
                            op: command.op,
                            payload: digest,
                            message: jcode_federation_types::MessageId::derive(
                                SELF_DAEMON,
                                command.op,
                            ),
                        };
                        seen.insert(command.op, (digest, receipt.clone()));
                        responder_wakes.fetch_add(1, Ordering::SeqCst);
                        jcode_federation_types::Reply::Receipt(receipt)
                    }
                }
                other => {
                    jcode_federation_types::Reply::Refused(jcode_federation_types::Refusal::new(
                        jcode_federation_types::RefusalKind::Unsupported,
                        format!("unexpected request {other:?}"),
                    ))
                }
            };
            let _ = outgoing.reply.send(Ok(reply));
        }
    });

    let (_, seat) = inspect_remote(&fixture).await;
    let selector = SeatSelector {
        swarm: fixture.swarm,
        seat: seat.id,
    };
    let command = Command::Send {
        text: "see [#file:note]".into(),
    };
    let submit = Request::Submit {
        op: OP,
        seat: selector,
        command: command.clone(),
    };
    let Reply::Submitted {
        outcome: SubmitOutcome::Receipt(first),
    } = request(&fixture.gov, CLIENT, submit.clone()).await
    else {
        panic!("expected the first send receipt")
    };
    assert_eq!(wakes.load(Ordering::SeqCst), 1);

    // The host committed, then the governance receipt was lost. Retrying the
    // same key must reuse the original payload and return the same receipt.
    let service: MissionKey = "controller".parse().unwrap();
    let payload = payload_digest(&(selector, &command)).unwrap();
    fixture
        .gov
        .store
        .save_claim(
            &service,
            OP,
            &super::store::Claim {
                payload,
                receipt: None,
            },
        )
        .unwrap();
    let Reply::Submitted { outcome } = request(&fixture.gov, CLIENT, submit).await else {
        panic!("expected a retry reply")
    };
    match outcome {
        SubmitOutcome::Receipt(retried) => assert_eq!(retried, first),
        other => panic!("retry after lost receipt returned {other:?}"),
    }
    assert_eq!(wakes.load(Ordering::SeqCst), 1, "delivered once");
    restore_home(previous);
}
