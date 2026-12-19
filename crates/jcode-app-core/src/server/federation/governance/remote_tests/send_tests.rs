use super::*;

fn restore_home(previous: Option<std::ffi::OsString>) {
    match previous {
        Some(previous) => crate::env::set_var("JCODE_HOME", previous),
        None => crate::env::remove_var("JCODE_HOME"),
    }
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
    let blobs =
        Arc::new(super::super::super::blobs::BlobStore::open(&home.path().join("blobs")).unwrap());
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
