use super::*;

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
    let running_op = OpId::from_bytes([0x47; 16]);
    let running = WorkerReport {
        attempt,
        status: "running".into(),
        report: None,
    };
    let running_payload = SpawnCommand {
        op: running_op,
        body: SpawnOperation::Report(running.clone()),
    }
    .digest()
    .unwrap();
    let reply = coord
        .handle_report(R, running_op, running_payload, &running)
        .await;
    assert!(matches!(reply, SpawnReply::Receipt(_)));
    let follow_op = OpId::from_bytes([0x48; 16]);
    let follow = WorkerReport {
        attempt,
        status: "ready".into(),
        report: Some("follow-up finished".into()),
    };
    let follow_payload = SpawnCommand {
        op: follow_op,
        body: SpawnOperation::Report(follow.clone()),
    }
    .digest()
    .unwrap();
    let reply = coord
        .handle_report(R, follow_op, follow_payload, &follow)
        .await;
    assert!(matches!(reply, SpawnReply::Receipt(_)));
    let mut second_wake = false;
    while let Ok(event) = bus.try_recv() {
        if let crate::bus::BusEvent::SwarmWorkerReported(event) = event
            && event.session_id == "session_parent"
            && event.worker_session_id == child_session.to_string()
        {
            second_wake = true;
        }
    }
    assert!(
        second_wake,
        "a new turn resets the one-wake marker for the next completion"
    );
    let done = coord.remote_members("session_parent", &[], &target, &[]);
    assert_eq!(done.len(), 1);
    assert!(done[0].done);
    assert_eq!(done[0].status, "ready");
    assert_eq!(
        done[0].completion_report.as_deref(),
        Some("follow-up finished")
    );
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
    let (_temp, home_r, home_w) = peer_env();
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
    let _lock = crate::storage::lock_test_env();
    let _home = jcode_env::EnvVarGuard::set("JCODE_HOME", home_r.as_os_str());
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
