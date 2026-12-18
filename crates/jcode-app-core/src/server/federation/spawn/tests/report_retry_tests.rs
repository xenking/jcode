use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use futures::future::BoxFuture;
use jcode_federation_types::{
    DaemonId, OpId, Reply, Request, SeatId,
    spawn::{AttemptId, SpawnCommand, SpawnOperation, SpawnReply, WorkerReport},
};

use super::super::remote::{Coordinator, Transport};
use super::super::report::ReportSender;
use super::super::store::{Store, fresh_op};
use super::*;
use crate::server::harness_listener::federation::offers::{GrantConstraints, PlacementRequest};
use crate::server::harness_listener::federation::roster::Roster;

struct DroppingTransport {
    coord: Arc<Coordinator>,
    drops: Mutex<usize>,
    sent: Mutex<Vec<Option<u64>>>,
}

impl Transport for DroppingTransport {
    fn request(&self, _peer: DaemonId, request: Request) -> BoxFuture<'_, anyhow::Result<Reply>> {
        Box::pin(async move {
            let Request::Spawn(command) = request else {
                anyhow::bail!("unexpected request");
            };
            let payload = command.digest()?;
            let SpawnOperation::Report(report) = &command.body else {
                anyhow::bail!("expected a worker report");
            };
            self.sent.lock().unwrap().push(report.report_id);
            let reply = self
                .coord
                .handle_report(W, command.op, payload, report)
                .await;
            let drop = {
                let mut drops = self.drops.lock().unwrap();
                if *drops > 0 {
                    *drops -= 1;
                    true
                } else {
                    false
                }
            };
            if drop {
                anyhow::bail!("coordinator reply dropped");
            }
            Ok(Reply::Spawn(reply))
        })
    }
}

fn coordinator_for(home_r: &std::path::Path) -> Arc<Coordinator> {
    Store::new(home_r).initialize().unwrap();
    let transport = Arc::new(Loopback::new(HashMap::new()));
    Arc::new(Coordinator::new(
        home_r.to_path_buf(),
        Roster::new(home_r.to_path_buf()),
        transport,
    ))
}

fn report_command(attempt: AttemptId, current: &(String, Option<String>), id: u64) -> SpawnCommand {
    SpawnCommand {
        op: fresh_op(),
        body: SpawnOperation::Report(WorkerReport {
            attempt,
            status: current.0.clone(),
            report: current.1.clone(),
            report_id: Some(id),
        }),
    }
}

async fn send_once(
    transport: &DroppingTransport,
    sender: &mut ReportSender,
    store: &Store,
    attempt: AttemptId,
    current: &(String, Option<String>),
    id: u64,
) -> bool {
    let accepted = matches!(
        transport
            .request(R, Request::Spawn(report_command(attempt, current, id)))
            .await,
        Ok(Reply::Spawn(SpawnReply::Receipt(_)))
    );
    sender.finish(store, attempt.seat, attempt, id, current, accepted)
}

fn count_wakes(
    bus: &mut tokio::sync::broadcast::Receiver<crate::bus::BusEvent>,
    session: &str,
) -> usize {
    let mut count = 0;
    while let Ok(event) = bus.try_recv() {
        if let crate::bus::BusEvent::SwarmWorkerReported(report) = event
            && report.session_id == session
        {
            count += 1;
        }
    }
    count
}

#[tokio::test]
async fn lost_report_reply_retries_under_one_identity_and_wakes_once() {
    let (_temp, home_r, home_w) = peer_env();
    let w_store = Store::new(&home_w);
    w_store.initialize().unwrap();
    let seat = SeatId(OpId::from_bytes([0x77; 16]));
    let attempt = AttemptId::new(seat, 1);
    let coord = coordinator_for(&home_r);
    let mut record = record_with(
        seat,
        RemoteState::Committed,
        Some(key("session_worker_retry")),
    );
    record.coordinator = key("session_report_retry_lost");
    insert_seat(&home_r, record);
    let transport = DroppingTransport {
        coord: Arc::clone(&coord),
        drops: Mutex::new(1),
        sent: Mutex::new(Vec::new()),
    };
    let mut sender = ReportSender::default();
    let current = ("ready".to_string(), Some("done".to_string()));
    let mut bus = crate::bus::Bus::global().subscribe();

    assert!(sender.ready(seat, &current));
    let first = sender
        .begin(&w_store, attempt, &current)
        .expect("fresh identity");
    assert!(
        !send_once(&transport, &mut sender, &w_store, attempt, &current, first).await,
        "the first reply is dropped"
    );
    assert!(sender.ready(seat, &current), "a lost reply is retried");
    let second = sender
        .begin(&w_store, attempt, &current)
        .expect("same identity");
    assert_eq!(first, second, "the retry reuses the completion identity");
    assert!(send_once(&transport, &mut sender, &w_store, attempt, &current, second).await);
    assert!(
        !sender.ready(seat, &current),
        "an acknowledged completion settles"
    );

    assert_eq!(count_wakes(&mut bus, "session_report_retry_lost"), 1);
    assert_eq!(
        transport.sent.lock().unwrap().as_slice(),
        &[Some(first), Some(first)]
    );
    let seats = coord.coordinator_seats().unwrap();
    assert_eq!(seats[&seat].reported_status.as_deref(), Some("ready"));
    assert_eq!(seats[&seat].report.as_deref(), Some("done"));
}

#[tokio::test]
async fn report_identity_survives_a_hosting_daemon_restart() {
    let (_temp, home_r, home_w) = peer_env();
    let w_store = Store::new(&home_w);
    w_store.initialize().unwrap();
    let seat = SeatId(OpId::from_bytes([0x78; 16]));
    let attempt = AttemptId::new(seat, 1);
    let coord = coordinator_for(&home_r);
    let mut record = record_with(
        seat,
        RemoteState::Committed,
        Some(key("session_worker_restart")),
    );
    record.coordinator = key("session_report_retry_restart");
    insert_seat(&home_r, record);
    let transport = DroppingTransport {
        coord: Arc::clone(&coord),
        drops: Mutex::new(0),
        sent: Mutex::new(Vec::new()),
    };
    let mut bus = crate::bus::Bus::global().subscribe();

    // First completion advances the in-memory sequence on the base code.
    let first_completion = ("ready".to_string(), Some("one".to_string()));
    let mut sender = ReportSender::default();
    let first = sender.begin(&w_store, attempt, &first_completion).unwrap();
    assert!(
        send_once(
            &transport,
            &mut sender,
            &w_store,
            attempt,
            &first_completion,
            first
        )
        .await
    );

    // The second completion's reply is lost, then the hosting daemon restarts.
    let current = ("ready".to_string(), Some("two".to_string()));
    assert!(sender.ready(seat, &current));
    *transport.drops.lock().unwrap() = 1;
    let second = sender.begin(&w_store, attempt, &current).unwrap();
    assert!(!send_once(&transport, &mut sender, &w_store, attempt, &current, second).await);

    let mut restarted = ReportSender::default();
    assert!(restarted.ready(seat, &current));
    let retried = restarted
        .begin(&w_store, attempt, &current)
        .expect("unacknowledged identity survives restart");
    assert_eq!(retried, second, "a restart keeps the completion identity");
    assert!(
        send_once(
            &transport,
            &mut restarted,
            &w_store,
            attempt,
            &current,
            retried
        )
        .await
    );

    assert_eq!(count_wakes(&mut bus, "session_report_retry_restart"), 2);
    let seats = coord.coordinator_seats().unwrap();
    assert_eq!(seats[&seat].report.as_deref(), Some("two"));

    // After the acknowledgment a further restart sends nothing for it.
    let mut after_ack = ReportSender::default();
    assert!(
        after_ack.begin(&w_store, attempt, &current).is_none(),
        "an acknowledged completion is not resent after restart"
    );
    assert_eq!(transport.sent.lock().unwrap().len(), 3);
    assert_eq!(count_wakes(&mut bus, "session_report_retry_restart"), 0);
}

#[tokio::test]
async fn runtime_stopped_seat_retries_same_identity_after_lost_reply_and_retires_once() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, Arc::clone(&host))]));
    let coordinator_session = "session_runtime_report_retry";
    let spawned = coord
        .spawn(spec_with(
            coordinator_session,
            "fox",
            W,
            jcode_federation_types::budget::Envelope {
                requests: 20,
                ..jcode_federation_types::budget::Envelope::ZERO
            },
            PlacementRequest::default(),
            GrantConstraints::open(),
            Some(2),
        ))
        .await
        .expect("the seat spawns with a runtime cap");
    runtime.exhaust(spawned.attempt.seat);
    host.enforce_runtime();
    let reportable = host.reportable_seats();
    assert_eq!(reportable.len(), 1);
    assert_eq!(reportable[0].session.as_ref(), Some(&spawned.session));

    let w_store = Store::new(&home_w);
    let current = ("stopped".to_string(), None);
    let coord = Arc::new(coord);
    let transport = DroppingTransport {
        coord: Arc::clone(&coord),
        drops: Mutex::new(1),
        sent: Mutex::new(Vec::new()),
    };
    let mut sender = ReportSender::default();
    let mut bus = crate::bus::Bus::global().subscribe();
    assert!(sender.ready(spawned.attempt.seat, &current));
    let first = sender
        .begin(&w_store, spawned.attempt, &current)
        .expect("fresh completion identity");
    assert!(
        !send_once(
            &transport,
            &mut sender,
            &w_store,
            spawned.attempt,
            &current,
            first
        )
        .await,
        "the first reply is dropped"
    );
    assert_eq!(
        count_wakes(&mut bus, coordinator_session),
        1,
        "the first received report wakes once"
    );
    let db = rusqlite::Connection::open(home_w.join("federation").join("spawn.sqlite3")).unwrap();
    let acked: i64 = db
        .query_row(
            "SELECT acked FROM reports WHERE seat=?1 AND generation=?2",
            rusqlite::params![
                spawned.attempt.seat.0.to_string(),
                spawned.attempt.generation as i64
            ],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(acked, 0, "a lost reply leaves the row unacknowledged");
    drop(db);

    assert!(sender.ready(spawned.attempt.seat, &current));
    let second = sender
        .begin(&w_store, spawned.attempt, &current)
        .expect("the retry keeps the completion identity");
    assert_eq!(second, first, "one identity for the completion state");
    assert!(
        send_once(
            &transport,
            &mut sender,
            &w_store,
            spawned.attempt,
            &current,
            second
        )
        .await
    );
    assert!(!sender.ready(spawned.attempt.seat, &current));
    assert_eq!(
        count_wakes(&mut bus, coordinator_session),
        0,
        "the retry does not wake the coordinator again"
    );
    assert_eq!(
        transport.sent.lock().unwrap().as_slice(),
        &[Some(first), Some(first)]
    );
    let seats = coord.coordinator_seats().unwrap();
    let seat = &seats[&spawned.attempt.seat];
    assert_eq!(seat.reported_status.as_deref(), Some("stopped"));
    assert_eq!(seat.state, RemoteState::Stopped);
    let seen = coord.remote_members(coordinator_session, &[], &["stopped".into()], &[]);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].status, "stopped");
    assert!(seen[0].done, "R shows stopped once");
    let db = rusqlite::Connection::open(home_w.join("federation").join("spawn.sqlite3")).unwrap();
    let acked: i64 = db
        .query_row(
            "SELECT acked FROM reports WHERE seat=?1 AND generation=?2",
            rusqlite::params![
                spawned.attempt.seat.0.to_string(),
                spawned.attempt.generation as i64
            ],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(acked, 1, "the retry acknowledged the row");
    drop(db);
    assert!(
        host.reportable_seats().is_empty(),
        "an acknowledged retired seat is no longer polled for reports"
    );
    let mut after_restart = ReportSender::default();
    assert!(
        after_restart
            .begin(&w_store, spawned.attempt, &current)
            .is_none(),
        "the acknowledged row is not resent after restart"
    );
}

#[tokio::test]
async fn runtime_stopped_seat_reports_after_acknowledged_running_report() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, Arc::clone(&host))]));
    let coordinator_session = "session_runtime_after_running";
    let spawned = coord
        .spawn(spec_with(
            coordinator_session,
            "fox",
            W,
            jcode_federation_types::budget::Envelope {
                requests: 20,
                ..jcode_federation_types::budget::Envelope::ZERO
            },
            PlacementRequest::default(),
            GrantConstraints::open(),
            Some(2),
        ))
        .await
        .expect("the seat spawns with a runtime cap");
    let coord = Arc::new(coord);
    let w_store = Store::new(&home_w);
    let transport = DroppingTransport {
        coord: Arc::clone(&coord),
        drops: Mutex::new(0),
        sent: Mutex::new(Vec::new()),
    };
    let mut bus = crate::bus::Bus::global().subscribe();
    let mut sender = ReportSender::default();
    let running = ("running".to_string(), None);
    assert!(sender.ready(spawned.attempt.seat, &running));
    let running_id = sender
        .begin(&w_store, spawned.attempt, &running)
        .expect("fresh running report identity");
    assert!(
        send_once(
            &transport,
            &mut sender,
            &w_store,
            spawned.attempt,
            &running,
            running_id
        )
        .await
    );
    assert_eq!(
        count_wakes(&mut bus, coordinator_session),
        0,
        "a running report does not wake the coordinator"
    );
    let db = rusqlite::Connection::open(home_w.join("federation").join("spawn.sqlite3")).unwrap();
    let (status, acked): (String, i64) = db
        .query_row(
            "SELECT status, acked FROM reports WHERE seat=?1 AND generation=?2",
            rusqlite::params![
                spawned.attempt.seat.0.to_string(),
                spawned.attempt.generation as i64
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((status.as_str(), acked), ("running", 1));
    drop(db);

    runtime.exhaust(spawned.attempt.seat);
    host.enforce_runtime();
    let reportable = host.reportable_seats();
    assert_eq!(
        reportable.len(),
        1,
        "a runtime-stopped seat stays reportable after an acknowledged running report"
    );
    assert_eq!(reportable[0].session.as_ref(), Some(&spawned.session));

    let stopped = ("stopped".to_string(), None);
    assert!(sender.ready(spawned.attempt.seat, &stopped));
    let stopped_id = sender
        .begin(&w_store, spawned.attempt, &stopped)
        .expect("the stopped report gets a new identity");
    assert_ne!(stopped_id, running_id);
    assert!(
        send_once(
            &transport,
            &mut sender,
            &w_store,
            spawned.attempt,
            &stopped,
            stopped_id
        )
        .await
    );
    assert_eq!(
        count_wakes(&mut bus, coordinator_session),
        1,
        "the terminal report wakes the coordinator once"
    );
    let seats = coord.coordinator_seats().unwrap();
    let seat = &seats[&spawned.attempt.seat];
    assert_eq!(seat.reported_status.as_deref(), Some("stopped"));
    assert_eq!(seat.state, RemoteState::Stopped);
    assert_eq!(
        transport.sent.lock().unwrap().as_slice(),
        &[Some(running_id), Some(stopped_id)]
    );
    assert!(
        host.reportable_seats().is_empty(),
        "the acknowledged stopped report retires the seat"
    );
    let mut after_restart = ReportSender::default();
    assert!(
        after_restart
            .begin(&w_store, spawned.attempt, &stopped)
            .is_none(),
        "a restarted host sends nothing more for the acknowledged stopped report"
    );
    assert_eq!(
        count_wakes(&mut bus, coordinator_session),
        0,
        "a restart does not wake the coordinator again"
    );
}

#[tokio::test]
async fn explicitly_stopped_seat_needs_no_worker_report_after_acknowledged_running_report() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, Arc::clone(&host))]));
    let coordinator_session = "session_explicit_stop_after_running";
    let spawned = coord
        .spawn(spec_with(
            coordinator_session,
            "fox",
            W,
            jcode_federation_types::budget::Envelope {
                requests: 20,
                ..jcode_federation_types::budget::Envelope::ZERO
            },
            PlacementRequest::default(),
            GrantConstraints::open(),
            Some(30),
        ))
        .await
        .expect("the seat spawns with a runtime cap");
    let coord = Arc::new(coord);
    let w_store = Store::new(&home_w);
    let transport = DroppingTransport {
        coord: Arc::clone(&coord),
        drops: Mutex::new(0),
        sent: Mutex::new(Vec::new()),
    };
    let mut bus = crate::bus::Bus::global().subscribe();
    let mut sender = ReportSender::default();
    let running = ("running".to_string(), None);
    let running_id = sender
        .begin(&w_store, spawned.attempt, &running)
        .expect("fresh running report identity");
    assert!(
        send_once(
            &transport,
            &mut sender,
            &w_store,
            spawned.attempt,
            &running,
            running_id
        )
        .await
    );
    assert_eq!(count_wakes(&mut bus, coordinator_session), 0);

    let outcome = coord
        .stop_subtree(coordinator_session, &spawned.address, 1_000)
        .await
        .expect("the explicit stop reaches the remote seat");
    assert!(outcome.stopped, "{}", outcome.message);
    let seats = coord.coordinator_seats().unwrap();
    let seat = &seats[&spawned.attempt.seat];
    assert_eq!(seat.state, RemoteState::Stopped);
    assert_eq!(seat.proof.len(), 1, "R keeps the explicit stop proof");
    assert_eq!(
        host.reportable_seats().is_empty(),
        true,
        "an explicitly stopped seat needs no worker report"
    );
    assert_eq!(
        transport.sent.lock().unwrap().as_slice(),
        &[Some(running_id)],
        "no worker report goes out for the explicit stop"
    );
    assert_eq!(
        count_wakes(&mut bus, coordinator_session),
        0,
        "the explicit stop proof does not publish a worker-report wake"
    );
}

#[tokio::test]
async fn completed_acknowledged_seat_is_not_woken_again_when_its_runtime_limit_fires() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, Arc::clone(&host))]));
    let coordinator_session = "session_completed_before_runtime";
    let spawned = coord
        .spawn(spec_with(
            coordinator_session,
            "fox",
            W,
            jcode_federation_types::budget::Envelope {
                requests: 20,
                ..jcode_federation_types::budget::Envelope::ZERO
            },
            PlacementRequest::default(),
            GrantConstraints::open(),
            Some(2),
        ))
        .await
        .expect("the seat spawns with a runtime cap");
    let coord = Arc::new(coord);
    let w_store = Store::new(&home_w);
    let transport = DroppingTransport {
        coord: Arc::clone(&coord),
        drops: Mutex::new(0),
        sent: Mutex::new(Vec::new()),
    };
    let mut bus = crate::bus::Bus::global().subscribe();
    let mut sender = ReportSender::default();
    let running = ("running".to_string(), None);
    let running_id = sender
        .begin(&w_store, spawned.attempt, &running)
        .expect("fresh running report identity");
    assert!(
        send_once(
            &transport,
            &mut sender,
            &w_store,
            spawned.attempt,
            &running,
            running_id
        )
        .await
    );
    let completed = ("completed".to_string(), Some("done".to_string()));
    assert!(sender.ready(spawned.attempt.seat, &completed));
    let completed_id = sender
        .begin(&w_store, spawned.attempt, &completed)
        .expect("fresh completed report identity");
    assert_ne!(completed_id, running_id);
    assert!(
        send_once(
            &transport,
            &mut sender,
            &w_store,
            spawned.attempt,
            &completed,
            completed_id
        )
        .await
    );
    assert_eq!(
        count_wakes(&mut bus, coordinator_session),
        1,
        "the acknowledged completion wakes the coordinator once"
    );

    runtime.exhaust(spawned.attempt.seat);
    host.enforce_runtime();
    assert!(
        host.reportable_seats().is_empty(),
        "a completed acknowledged seat needs no runtime stop report"
    );
    assert_eq!(
        transport.sent.lock().unwrap().as_slice(),
        &[Some(running_id), Some(completed_id)],
        "no stopped report goes out after the acknowledged completion"
    );
    assert_eq!(
        count_wakes(&mut bus, coordinator_session),
        0,
        "runtime expiry does not wake the completed session again"
    );
    let seats = coord.coordinator_seats().unwrap();
    let seat = &seats[&spawned.attempt.seat];
    assert_eq!(seat.reported_status.as_deref(), Some("completed"));
}
