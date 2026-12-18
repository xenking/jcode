use std::{collections::HashMap, sync::atomic::AtomicU64, time::Duration};

use jcode_federation_types::{
    OpId, decode_frame, encode_frame, frame_len,
    governance::{ObjectRef, Receipt, ReplayItem, SeatId, SeatSelector, SeatStatus, SwarmSpec},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    sync::{RwLock, broadcast},
    task::JoinHandle,
};

use super::*;
use crate::server::{SwarmEventType, record_swarm_event, session_manager::SessionManager};

pub(super) const CLIENT: Credential = Credential::Local(OpId::from_bytes([4; 16]));
pub(super) const OTHER: Credential = Credential::Local(OpId::from_bytes([5; 16]));
pub(super) const OP: OpId = OpId::from_bytes([7; 16]);

pub(super) fn setup(home: &Path, sessions: SessionAgents) -> Arc<Governance> {
    enroll(
        home,
        CLIENT,
        "controller".parse().unwrap(),
        ["mission".parse().unwrap()].into(),
        Default::default(),
        [("mission".parse().unwrap(), "native".to_owned())].into(),
    )
    .unwrap();
    enroll(
        home,
        OTHER,
        "other".parse().unwrap(),
        ["other-mission".parse().unwrap()].into(),
        Default::default(),
        Default::default(),
    )
    .unwrap();
    let swarm = LiveTurnSwarmContext::new(
        &Arc::new(RwLock::default()),
        &Arc::new(RwLock::default()),
        &Arc::new(RwLock::default()),
        &Arc::new(AtomicU64::new(1)),
        &broadcast::channel(16).0,
    );
    Governance::open(home, sessions, swarm).unwrap()
}

pub(super) async fn stream(
    gov: &Arc<Governance>,
    credential: Credential,
    request: &Request,
) -> (DuplexStream, JoinHandle<Result<()>>) {
    let (mut client, server) = tokio::io::duplex(4096);
    let (recv, send) = tokio::io::split(server);
    let gov = gov.clone();
    let server = tokio::spawn(async move { gov.serve(credential, recv, send).await });
    client
        .write_all(&encode_frame(request).unwrap())
        .await
        .unwrap();
    (client, server)
}

pub(super) async fn reply(client: &mut (impl tokio::io::AsyncRead + Unpin)) -> Reply {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut header = [0; 4];
        client.read_exact(&mut header).await.unwrap();
        let mut body = vec![0; frame_len(header).unwrap()];
        client.read_exact(&mut body).await.unwrap();
        decode_frame(&body).unwrap()
    })
    .await
    .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn governance_socket_refuses_future_requests_without_closing_or_claiming_them() {
    use serde_json::json;
    use tokio::net::UnixStream;

    let home = tempfile::tempdir().unwrap();
    let gov = setup(home.path(), Arc::new(SessionManager::new()));
    let swarm = ensured(&gov).await;
    let socket = home.path().join("j.sock");
    let path = local_socket_path(&socket);
    let listener = tokio::spawn(gov.clone().listen_local(socket));
    let connect = || async {
        let mut client = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match UnixStream::connect(&path).await {
                    Ok(client) => break client,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        tokio::task::yield_now().await
                    }
                    Err(error) => panic!("local governance connect: {error}"),
                }
            }
        })
        .await
        .unwrap();
        client
            .write_all(&encode_frame(&OpId::from_bytes([4; 16])).unwrap())
            .await
            .unwrap();
        client
    };
    let mut client = connect().await;
    for (frame, expected) in [
        (
            json!({"type":"future_request"}),
            refused(Refusal::Unsupported),
        ),
        (
            json!({"type":"inspect", "swarm":swarm, "future_field":true}),
            refused(Refusal::Unsupported),
        ),
        (
            json!({"type":"submit", "op":OP, "seat":{"swarm":swarm,"seat":OP}, "command":{"kind":"future_command"}}),
            Reply::Submitted {
                outcome: refused_submit(Some(OP), Refusal::Unsupported),
            },
        ),
        (
            json!({"type":"submit", "op":OP, "seat":{"swarm":swarm,"seat":OP}, "command":{"kind":"stop", "future_field":true}}),
            Reply::Submitted {
                outcome: refused_submit(Some(OP), Refusal::Unsupported),
            },
        ),
    ] {
        client
            .write_all(&encode_frame(&frame).unwrap())
            .await
            .unwrap();
        assert_eq!(reply(&mut client).await, expected);
    }
    client
        .write_all(&encode_frame(&Request::Inspect { swarm }).unwrap())
        .await
        .unwrap();
    assert!(matches!(reply(&mut client).await, Reply::Snapshot(_)));
    assert!(
        gov.store
            .claim(&"controller".parse().unwrap(), OP)
            .unwrap()
            .is_none()
    );

    for invalid in [
        b"\0\0\0\x01{".to_vec(),
        (1_048_577u32).to_be_bytes().to_vec(),
    ] {
        let mut client = connect().await;
        client.write_all(&invalid).await.unwrap();
        assert_eq!(reply(&mut client).await, refused(Refusal::InvalidRequest));
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
    }
    listener.abort();
    assert!(listener.await.unwrap_err().is_cancelled());
}

pub(super) async fn request(
    gov: &Arc<Governance>,
    credential: Credential,
    request: Request,
) -> Reply {
    let (mut client, server) = stream(gov, credential, &request).await;
    let got = reply(&mut client).await;
    drop(client);
    server.await.unwrap().unwrap();
    got
}

pub(super) fn ensure() -> Request {
    Request::EnsureSwarm {
        op: OP,
        mission: "mission".parse().unwrap(),
        spec: SwarmSpec::default(),
    }
}

pub(super) async fn ensured(gov: &Arc<Governance>) -> SwarmId {
    let Reply::Ensured { swarm } = request(gov, CLIENT, ensure()).await else {
        panic!("expected a swarm ID")
    };
    swarm
}

#[tokio::test]
async fn another_mission_can_neither_discover_nor_control_a_swarm() {
    let home = tempfile::tempdir().unwrap();
    let gov = setup(home.path(), Arc::new(SessionManager::new()));
    let swarm = ensured(&gov).await;
    let submit = Request::Submit {
        op: OP,
        seat: SeatSelector {
            swarm,
            seat: SeatId(OP),
        },
        command: Command::Start {},
    };
    let get_object = Request::GetObject {
        swarm,
        object: ObjectRef("ab".repeat(32).parse().unwrap()),
    };
    for forbidden in [
        ensure(),
        submit.clone(),
        Request::Inspect { swarm },
        Request::Subscribe {
            swarm,
            after: Cursor(0),
            transcript: Vec::new(),
        },
        get_object.clone(),
    ] {
        let expected = refused_for(&forbidden, Refusal::NotVisible);
        assert_eq!(request(&gov, OTHER, forbidden).await, expected);
    }
    assert_eq!(
        request(&gov, CLIENT, submit.clone()).await,
        refused_for(&submit, Refusal::StartUnavailable)
    );
    assert_eq!(
        request(&gov, CLIENT, get_object).await,
        refused(Refusal::ObjectTransferUnavailable)
    );
}

#[tokio::test]
async fn ensure_does_not_create_a_second_swarm_after_retry_or_restart() {
    let home = tempfile::tempdir().unwrap();
    let open = || setup(home.path(), Arc::new(SessionManager::new()));
    let gov = open();
    let swarm = ensured(&gov).await;
    assert_eq!(ensured(&gov).await, swarm);
    let Request::EnsureSwarm { mission, spec, .. } = ensure() else {
        unreachable!()
    };
    assert_eq!(
        request(
            &gov,
            CLIENT,
            Request::EnsureSwarm {
                op: OpId::from_bytes([8; 16]),
                mission,
                spec
            }
        )
        .await,
        Reply::Ensured { swarm }
    );
    drop(gov);
    let gov = open();
    assert_eq!(ensured(&gov).await, swarm);
    let Reply::Snapshot(snapshot) = request(&gov, CLIENT, Request::Inspect { swarm }).await else {
        panic!("expected a snapshot")
    };
    assert!(snapshot.seats.is_empty());
    assert_eq!(
        std::fs::read_dir(home.path().join("governance/swarms"))
            .unwrap()
            .count(),
        1
    );
}

async fn event(gov: &Governance, target: &str, status: &str) {
    record_swarm_event(
        &gov.swarm.event_history,
        &gov.swarm.event_counter,
        &gov.swarm.event_tx,
        "session_private".into(),
        None,
        Some(target.into()),
        SwarmEventType::StatusChange {
            old_status: "ready".into(),
            new_status: status.into(),
        },
    )
    .await;
}

async fn status(client: &mut DuplexStream) -> (Cursor, SeatStatus) {
    loop {
        match reply(client).await {
            Reply::Replay {
                item: ReplayItem::Heartbeat,
            } => continue,
            Reply::Replay {
                item: ReplayItem::SeatStatus { cursor, status, .. },
            } => return (cursor, status),
            unexpected => panic!("unexpected replay item: {unexpected:?}"),
        }
    }
}

#[tokio::test]
async fn governance_first_binding_invalidates_open_and_resumed_cursors() {
    let home = tempfile::tempdir().unwrap();
    let gov = setup(home.path(), Arc::new(SessionManager::new()));
    let mission: jcode_federation_types::governance::MissionKey = "other-mission".parse().unwrap();
    let Reply::Ensured { swarm } = request(
        &gov,
        OTHER,
        Request::EnsureSwarm {
            op: OP,
            mission: mission.clone(),
            spec: SwarmSpec::default(),
        },
    )
    .await
    else {
        panic!("expected an unbound swarm")
    };
    let Reply::Snapshot(before) = request(&gov, OTHER, Request::Inspect { swarm }).await else {
        panic!("expected a snapshot")
    };
    assert!(before.seats.is_empty());
    let subscription = Request::Subscribe {
        swarm,
        after: before.cursor,
        transcript: Vec::new(),
    };
    let (mut live, task) = stream(&gov, OTHER, &subscription).await;
    assert_eq!(
        reply(&mut live).await,
        Reply::Replay {
            item: ReplayItem::Heartbeat
        }
    );
    event(&gov, "newly-visible", "running").await;
    assert_eq!(
        request(&gov, OTHER, Request::Inspect { swarm }).await,
        Reply::Snapshot(before.clone())
    );

    enroll(
        home.path(),
        OTHER,
        "other".parse().unwrap(),
        [mission.clone()].into(),
        Default::default(),
        [(mission, "newly-visible".to_owned())].into(),
    )
    .unwrap();
    let (mut resumed, resumed_task) = stream(&gov, OTHER, &subscription).await;
    let gap = |reply| match reply {
        Reply::Replay {
            item: ReplayItem::Gap { resume_after },
        } => resume_after,
        other => panic!("pre-binding cursor must not disclose events: {other:?}"),
    };
    let floor = gap(reply(&mut resumed).await);
    let live_floor = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let next = reply(&mut live).await;
            if next
                != (Reply::Replay {
                    item: ReplayItem::Heartbeat,
                })
            {
                break gap(next);
            }
        }
    })
    .await
    .expect("live stream did not invalidate its old cursor");
    assert_eq!(floor, live_floor);
    assert!(floor > before.cursor);
    let Reply::Snapshot(fresh) = request(&gov, OTHER, Request::Inspect { swarm }).await else {
        panic!("expected the bound snapshot");
    };
    assert_eq!(fresh.cursor, floor);
    let (mut current, current_task) = stream(
        &gov,
        OTHER,
        &Request::Subscribe {
            swarm,
            after: fresh.cursor,
            transcript: Vec::new(),
        },
    )
    .await;
    assert_eq!(
        reply(&mut current).await,
        Reply::Replay {
            item: ReplayItem::Heartbeat
        }
    );

    event(&gov, "newly-visible", "ready").await;
    for connection in [&mut live, &mut resumed, &mut current] {
        let (cursor, item) = status(connection).await;
        assert!(cursor > floor);
        assert_eq!(item, SeatStatus::Ready);
    }
    for task in [task, resumed_task, current_task] {
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }
}

#[tokio::test]
async fn replay_resumes_without_a_duplicate_and_marks_a_pre_restart_cursor() {
    let home = tempfile::tempdir().unwrap();
    let open = || setup(home.path(), Arc::new(SessionManager::new()));
    let gov = open();
    let swarm = ensured(&gov).await;
    event(&gov, "native", "running").await;
    let (mut connection, task) = stream(
        &gov,
        CLIENT,
        &Request::Subscribe {
            swarm,
            after: Cursor(0),
            transcript: Vec::new(),
        },
    )
    .await;
    let (applied, current) = status(&mut connection).await;
    assert_eq!(current, SeatStatus::Running);
    drop(connection);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    event(&gov, "other-native", "private status").await;
    event(&gov, "native", "ready").await;
    let (mut connection, task) = stream(
        &gov,
        CLIENT,
        &Request::Subscribe {
            swarm,
            after: applied,
            transcript: Vec::new(),
        },
    )
    .await;
    let (next, current) = status(&mut connection).await;
    assert_eq!(current, SeatStatus::Ready);
    assert!(next > applied);
    event(&gov, "native", "running_stale").await;
    assert_eq!(status(&mut connection).await.1, SeatStatus::RunningStale);
    drop(connection);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    drop(gov);
    let gov = open();
    let (mut connection, task) = stream(
        &gov,
        CLIENT,
        &Request::Subscribe {
            swarm,
            after: next,
            transcript: Vec::new(),
        },
    )
    .await;
    assert!(matches!(
        reply(&mut connection).await,
        Reply::Replay {
            item: ReplayItem::Gap { .. }
        }
    ));
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn owner_requests_are_not_part_of_the_governance_protocol() {
    let home = tempfile::tempdir().unwrap();
    let gov = setup(
        home.path(),
        Arc::new(SessionManager::from_agents(HashMap::new())),
    );
    for payload in [
        r#"{"type":"list_sessions"}"#,
        r#"{"type":"set_client_name","client_name":"jcode-desktop-panel"}"#,
    ] {
        let (mut client, server) = tokio::io::duplex(4096);
        let (recv, send) = tokio::io::split(server);
        let server = tokio::spawn({
            let gov = gov.clone();
            async move { gov.serve(CLIENT, recv, send).await }
        });
        client
            .write_u32(payload.len().try_into().unwrap())
            .await
            .unwrap();
        client.write_all(payload.as_bytes()).await.unwrap();
        assert_eq!(reply(&mut client).await, refused(Refusal::Unsupported));
        client.shutdown().await.unwrap();
        server.await.unwrap().unwrap();
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn retry_returns_the_same_receipt_and_delivers_one_provider_turn() {
    use crate::{
        agent::Agent,
        message::{Message, StreamEvent, ToolDefinition},
        protocol::ServerEvent,
        provider::{EventStream, Provider},
        tool::Registry,
    };
    use jcode_swarm_core::{SwarmLifecycleStatus, SwarmMemberRecord, SwarmRole};
    use std::sync::atomic::Ordering;

    #[derive(Default)]
    struct Counter(AtomicU64);

    #[async_trait::async_trait]
    impl Provider for Counter {
        fn name(&self) -> &str {
            "governance-test"
        }

        fn fork(&self) -> Arc<dyn Provider> {
            Arc::new(Self::default())
        }

        async fn complete(
            &self,
            _: &[Message],
            _: &[ToolDefinition],
            _: &str,
            _: Option<&str>,
        ) -> Result<EventStream> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Box::pin(futures::stream::iter([
                Ok(StreamEvent::TextDelta("governance reply".into())),
                Ok(StreamEvent::MessageEnd {
                    stop_reason: Some("end_turn".into()),
                }),
            ])))
        }
    }

    struct RestoreHome(Option<std::ffi::OsString>);
    impl Drop for RestoreHome {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => crate::env::set_var("JCODE_HOME", value),
                None => crate::env::remove_var("JCODE_HOME"),
            }
        }
    }

    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    let provider = Arc::new(Counter::default());
    let mut agent = Agent::new(provider.clone(), Registry::empty());
    agent.set_memory_enabled(false);
    let session = agent.session_id().to_owned();
    let agent = Arc::new(Mutex::new(agent));
    let gov = setup(
        home.path(),
        Arc::new(SessionManager::from_agents(
            [(session.clone(), agent.clone())].into(),
        )),
    );
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let member = crate::server::SwarmMember::from_record(
        SwarmMemberRecord {
            session_id: session.clone(),
            working_dir: None,
            swarm_id: Some("native".into()),
            swarm_enabled: true,
            status: SwarmLifecycleStatus::Ready,
            detail: None,
            task_label: None,
            friendly_name: Some("worker".into()),
            report_back_to_session_id: None,
            latest_completion_report: None,
            role: SwarmRole::from("agent".to_owned()),
            is_headless: true,
        },
        event_tx,
    );
    gov.swarm
        .members
        .write()
        .await
        .insert(session.clone(), member);
    gov.swarm
        .swarms_by_id
        .write()
        .await
        .insert("native".into(), [session.clone()].into());
    let swarm = ensured(&gov).await;
    let Reply::Snapshot(snapshot) = request(&gov, CLIENT, Request::Inspect { swarm }).await else {
        panic!("expected snapshot")
    };
    assert_eq!(snapshot.seats.len(), 1);
    let seat = SeatSelector {
        swarm,
        seat: snapshot.seats[0].id,
    };

    let submission = Request::Submit {
        op: OP,
        seat,
        command: Command::Send {
            text: "one delivery".into(),
        },
    };
    let first = request(&gov, CLIENT, submission.clone()).await;
    assert!(matches!(
        first,
        Reply::Submitted {
            outcome: SubmitOutcome::Receipt(_)
        }
    ));
    assert_eq!(request(&gov, CLIENT, submission.clone()).await, first);
    tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(event) = event_rx.recv().await {
            let event = match event {
                ServerEvent::TurnEvent { event, .. } => *event,
                event => event,
            };
            match event {
                ServerEvent::Done { .. } => return,
                ServerEvent::Error { message, .. } => panic!("wake failed: {message}"),
                _ => {}
            }
        }
        panic!("seat event channel closed");
    })
    .await
    .expect("provider turn did not complete");

    let stop_op = OpId::from_bytes([6; 16]);
    // Simulate process loss after the durable claim, before the Stop fence.
    gov.store
        .save_claim(
            &"controller".parse().unwrap(),
            stop_op,
            &store::Claim {
                payload: jcode_federation_types::governance::payload_digest(&(
                    seat,
                    Command::Stop {},
                ))
                .unwrap(),
                receipt: None,
            },
        )
        .unwrap();
    let stop = Request::Submit {
        op: stop_op,
        seat,
        command: Command::Stop {},
    };
    let stopped = request(&gov, CLIENT, stop.clone()).await;
    assert!(matches!(
        stopped,
        Reply::Submitted {
            outcome: SubmitOutcome::Receipt(Receipt {
                effect: jcode_federation_types::governance::Effect::StopAccepted { .. },
                ..
            })
        }
    ));
    assert_eq!(request(&gov, CLIENT, stop).await, stopped);
    assert_eq!(request(&gov, CLIENT, submission).await, first);
    drop(agent.lock().await);
    assert_eq!(provider.0.load(Ordering::SeqCst), 1);

    let pending = Request::Submit {
        op: OpId::from_bytes([10; 16]),
        seat,
        command: Command::Send {
            text: "must not wake".into(),
        },
    };
    assert_eq!(
        request(&gov, CLIENT, pending.clone()).await,
        refused_for(&pending, Refusal::SeatStopped)
    );

    let activity = crate::turn_activity::global();
    activity.resume(&session).unwrap();
    let op = OpId::from_bytes([11; 16]);
    let service = "controller".parse().unwrap();
    // The fence committed but its receipt did not. The owner resumes first.
    gov.store
        .save_claim(
            &service,
            op,
            &store::Claim {
                payload: jcode_federation_types::governance::payload_digest(&(
                    seat,
                    Command::Stop {},
                ))
                .unwrap(),
                receipt: None,
            },
        )
        .unwrap();
    drop(
        activity
            .governance_stop(&session, submit::stop_key(&service, op))
            .unwrap()
            .unwrap(),
    );
    activity.resume(&session).unwrap();
    let retry = Request::Submit {
        op,
        seat,
        command: Command::Stop {},
    };
    let expected = Reply::Submitted {
        outcome: SubmitOutcome::Receipt(Receipt {
            op,
            seat,
            effect: jcode_federation_types::governance::Effect::StopAccepted {
                stopped: None,
                detail: None,
            },
        }),
    };
    assert_eq!(request(&gov, CLIENT, retry.clone()).await, expected);
    assert_eq!(request(&gov, CLIENT, retry).await, expected);
    assert!(!crate::turn_activity::session_is_stopped(&session));
}

use crate::{
    message::{Message, StreamEvent, ToolDefinition},
    provider::{EventStream, Provider},
};

struct EndTurn;

#[async_trait::async_trait]
impl Provider for EndTurn {
    fn name(&self) -> &str {
        "governance-meeting-test"
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(Self)
    }

    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<EventStream> {
        Ok(Box::pin(futures::stream::iter([Ok(
            StreamEvent::MessageEnd {
                stop_reason: Some("end_turn".into()),
            },
        )])))
    }
}

fn running_member(
    session: &str,
    swarm_id: &str,
) -> (
    crate::server::SwarmMember,
    tokio::sync::mpsc::UnboundedReceiver<crate::protocol::ServerEvent>,
) {
    use jcode_swarm_core::{SwarmLifecycleStatus, SwarmMemberRecord, SwarmRole};

    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
    let member = crate::server::SwarmMember::from_record(
        SwarmMemberRecord {
            session_id: session.to_owned(),
            working_dir: None,
            swarm_id: Some(swarm_id.to_owned()),
            swarm_enabled: true,
            status: SwarmLifecycleStatus::Running,
            detail: None,
            task_label: None,
            friendly_name: Some("worker".into()),
            report_back_to_session_id: None,
            latest_completion_report: None,
            role: SwarmRole::from("agent".to_owned()),
            is_headless: true,
        },
        event_tx,
    );
    (member, event_rx)
}

pub(super) async fn governance_with_member(home: &Path) -> (Arc<Governance>, String) {
    use crate::{agent::Agent, tool::Registry};

    let mut agent = Agent::new(Arc::new(EndTurn), Registry::empty());
    agent.set_memory_enabled(false);
    let session = agent.session_id().to_owned();
    let gov = setup(
        home,
        Arc::new(SessionManager::from_agents(
            [(session.clone(), Arc::new(Mutex::new(agent)))].into(),
        )),
    );
    let (member, mut events) = running_member(&session, "native");
    gov.swarm
        .members
        .write()
        .await
        .insert(session.clone(), member);
    gov.swarm
        .swarms_by_id
        .write()
        .await
        .insert("native".into(), [session.clone()].into());
    tokio::spawn(async move { while events.recv().await.is_some() {} });
    (gov, session)
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_parked_bound_seat_keeps_running_status_and_accepts_one_send() {
    use jcode_federation_types::governance::SubmitOutcome;

    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let previous = jcode_env::var_os("JCODE_HOME");
    crate::env::set_var("JCODE_HOME", home.path());
    let (gov, session) = governance_with_member(home.path()).await;
    super::super::register_bound_session(home.path(), &session);
    let parked_session = session.clone();
    let parked = tokio::spawn(async move {
        super::super::BudgetEffect::provider(&parked_session, std::future::pending::<()>()).await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!parked.is_finished());

    let swarm = ensured(&gov).await;
    let Reply::Snapshot(snapshot) = request(&gov, CLIENT, Request::Inspect { swarm }).await else {
        panic!("expected a snapshot")
    };
    assert_eq!(snapshot.seats.len(), 1);
    assert_eq!(snapshot.seats[0].status, SeatStatus::Running);
    assert_eq!(
        snapshot.seats[0].id,
        super::projection::seat_id(swarm, &session)
    );
    let selector = SeatSelector {
        swarm,
        seat: snapshot.seats[0].id,
    };
    let send = Request::Submit {
        op: OP,
        seat: selector,
        command: Command::Send {
            text: "parked but accepted".into(),
        },
    };
    assert!(matches!(
        request(&gov, CLIENT, send).await,
        Reply::Submitted {
            outcome: SubmitOutcome::Receipt(_)
        }
    ));
    let changed = Request::Submit {
        op: OP,
        seat: selector,
        command: Command::Send {
            text: "changed payload".into(),
        },
    };
    assert_eq!(
        request(&gov, CLIENT, changed).await,
        Reply::Submitted {
            outcome: SubmitOutcome::Refused {
                reason: Refusal::OpConflict,
                op: Some(OP),
            }
        }
    );
    parked.abort();
    assert!(matches!(parked.await, Err(error) if error.is_cancelled()));
    if let Some(previous) = previous {
        crate::env::set_var("JCODE_HOME", previous);
    } else {
        crate::env::remove_var("JCODE_HOME");
    }
}

#[tokio::test]
async fn ensure_refuses_a_reused_operation_id_for_another_mission() {
    let home = tempfile::tempdir().unwrap();
    let gov = setup(home.path(), Arc::new(SessionManager::new()));
    let other: jcode_federation_types::governance::MissionKey = "other-mission".parse().unwrap();
    enroll(
        home.path(),
        CLIENT,
        "controller".parse().unwrap(),
        ["mission".parse().unwrap(), other.clone()].into(),
        Default::default(),
        Default::default(),
    )
    .unwrap();
    let swarm = ensured(&gov).await;
    assert_eq!(
        request(
            &gov,
            CLIENT,
            Request::EnsureSwarm {
                op: OP,
                mission: other,
                spec: SwarmSpec::default(),
            },
        )
        .await,
        Reply::Refused {
            reason: Refusal::OpConflict,
        }
    );
    assert_eq!(
        request(&gov, CLIENT, ensure()).await,
        Reply::Ensured { swarm }
    );
}

#[tokio::test]
async fn governance_surface_refuses_federation_peer_operations() {
    use jcode_federation_types::Request as PeerRequest;

    let home = tempfile::tempdir().unwrap();
    let gov = setup(home.path(), Arc::new(SessionManager::new()));
    let (mut client, server) = tokio::io::duplex(4096);
    let (recv, send) = tokio::io::split(server);
    let server = tokio::spawn({
        let gov = gov.clone();
        async move { gov.serve(CLIENT, recv, send).await }
    });
    client
        .write_all(&encode_frame(&PeerRequest::GetReceipt { op: OP }).unwrap())
        .await
        .unwrap();
    assert_eq!(reply(&mut client).await, refused(Refusal::Unsupported));
    client.shutdown().await.unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn governance_stop_reports_executor_proof_to_a_roster_binding() {
    use crate::protocol::swarm_roster::RosterLifecycle;
    use crate::server::harness_listener::federation::roster;
    use jcode_federation_types::{
        DaemonId,
        roster::{SeatBinding, SeatLifecycle, StopProof},
    };

    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let previous = jcode_env::var_os("JCODE_HOME");
    crate::env::set_var("JCODE_HOME", home.path());
    let (gov, session) = governance_with_member(home.path()).await;
    let swarm = ensured(&gov).await;
    let seat = super::projection::seat_id(swarm, &session);
    let root = DaemonId::from_bytes([1; 32]);
    let binding = SeatBinding {
        seat,
        coordinator: "session_root".parse().unwrap(),
        executor: session.parse().unwrap(),
    };
    let dir = home.path().join("federation");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("roster-seats"),
        format!(
            "execute {} session_root {} {root} root@coordinator\n",
            seat.0, session
        ),
    )
    .unwrap();
    let roster = roster::Roster::new(dir);
    roster.refresh_bindings().unwrap();
    roster::note_hosted_phase_test(&roster, seat, SeatLifecycle::Running).unwrap();
    roster::activate_test(&roster);
    let before = roster::rows_for(&session).remove(0);
    assert_eq!(before.stop, None);
    assert_eq!(
        before.execution.unwrap().lifecycle,
        RosterLifecycle::Running
    );
    let active = crate::turn_activity::global().admit_turn(&session).unwrap();

    let stopped = request(
        &gov,
        CLIENT,
        Request::Submit {
            op: OP,
            seat: SeatSelector { swarm, seat },
            command: Command::Stop {},
        },
    )
    .await;
    assert!(matches!(
        stopped,
        Reply::Submitted {
            outcome: SubmitOutcome::Receipt(Receipt {
                effect: jcode_federation_types::governance::Effect::StopAccepted { .. },
                ..
            })
        }
    ));
    let Reply::Snapshot(snapshot) = request(&gov, CLIENT, Request::Inspect { swarm }).await else {
        panic!("expected a snapshot")
    };
    assert_eq!(snapshot.seats[0].status, SeatStatus::Stopped);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let waiting = roster::rows_for(&session).remove(0);
    assert_eq!(
        waiting.execution.unwrap().lifecycle,
        RosterLifecycle::Running
    );
    drop(active);
    let mut after = None;
    for _ in 0..100 {
        let row = roster::rows_for(&session).remove(0);
        if matches!(
            row.execution.as_ref().map(|execution| &execution.lifecycle),
            Some(RosterLifecycle::Stopped { .. })
        ) {
            after = Some(row);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let after = after.expect("roster proof was not published after termination");
    let event = roster.hosted_event(root, &binding).unwrap().unwrap();
    let SeatLifecycle::Stopped {
        proof: StopProof { op },
    } = event.lifecycle
    else {
        panic!("expected executor proof: {:?}", event.lifecycle)
    };
    assert_eq!(after.stop, None);
    assert_eq!(
        after.execution.unwrap().lifecycle,
        RosterLifecycle::Stopped {
            proof_op: op.to_string()
        }
    );
    if let Some(previous) = previous {
        crate::env::set_var("JCODE_HOME", previous);
    } else {
        crate::env::remove_var("JCODE_HOME");
    }
}

#[path = "restart_tests.rs"]
mod restart_tests;
