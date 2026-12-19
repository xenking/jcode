use super::*;

fn restore_home(previous: Option<std::ffi::OsString>) {
    match previous {
        Some(previous) => crate::env::set_var("JCODE_HOME", previous),
        None => crate::env::remove_var("JCODE_HOME"),
    }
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
            lifecycle: if i.is_multiple_of(2) {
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
                let swarm = if lcg(&mut rng).is_multiple_of(2) {
                    swarm_a
                } else {
                    swarm_b
                };
                let session = session_names[(lcg(&mut rng) as usize) % session_names.len()];
                if lcg(&mut rng).is_multiple_of(2) {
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
