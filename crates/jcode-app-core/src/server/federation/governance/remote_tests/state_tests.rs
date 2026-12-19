use super::*;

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
