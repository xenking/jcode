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
