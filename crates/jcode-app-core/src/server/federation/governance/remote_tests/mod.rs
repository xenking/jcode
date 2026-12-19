//! Client-visible governance behaviour for seats the rooting daemon hosts
//! elsewhere: inspect, the status stream, send and stop through federation.

mod send_tests;
mod state_tests;
mod visibility_tests;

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
use super::{projection, remote, store, tests};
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
