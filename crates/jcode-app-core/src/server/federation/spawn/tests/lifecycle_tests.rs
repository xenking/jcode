use super::*;

struct BlockingPrepare {
    inner: Arc<Loopback>,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl Transport for BlockingPrepare {
    fn request(
        &self,
        peer: DaemonId,
        request: Request,
    ) -> futures::future::BoxFuture<'_, anyhow::Result<Reply>> {
        let inner = Arc::clone(&self.inner);
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            if matches!(
                &request,
                Request::Spawn(SpawnCommand {
                    body: SpawnOperation::Prepare(_),
                    ..
                })
            ) {
                entered.notify_one();
                release.notified().await;
            }
            inner.request(peer, request).await
        })
    }
}

#[tokio::test]
async fn recover_serializes_with_a_concurrent_stop_so_it_cannot_overwrite_it() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let inner = Arc::new(Loopback::new(HashMap::from([(W, host)])));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let transport = Arc::new(BlockingPrepare {
        inner,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    Store::new(&home_r).initialize().unwrap();
    let roster = Roster::new(home_r.clone());
    let coord = Arc::new(Coordinator::new(home_r.clone(), roster, transport));
    let seat = SeatId(OpId::from_bytes([0x71; 16]));
    let attempt = AttemptId::new(seat, 1);
    insert_seat(
        &home_r,
        CoordinatorSeat {
            attempt,
            coordinator: key("session_root"),
            peer: W,
            host_label: "w".into(),
            address: "fox@w".into(),
            workspace: String::new(),
            model: String::new(),
            executor: None,
            state: RemoteState::Preparing,
            prepare_op: OpId::from_bytes([0x21; 16]),
            commit_op: OpId::from_bytes([0x22; 16]),
            stop_op: None,
            reported_status: None,
            report: None,
            credit: None,
            credit_sent: true,
            proof: Vec::new(),
            isolation: None,
            lease_length_ms: jcode_federation_types::spawn::LEASE_LENGTH_MS,
            last_lease_ms: None,
            stop_requested_ms: None,
            prepare: PrepareRequest {
                attempt,
                coordinator: key("session_root"),
                placement: Box::new(default_placement()),
                workspace: None,
                budget: Envelope {
                    requests: 5,
                    ..Envelope::ZERO
                },
                label: Some("fox".into()),
                runtime_secs: None,
            },
            prompt: "task".into(),
            label: Some("fox".into()),
            wake_sent: false,
            woke_report_id: None,
        },
    );
    let recovering = tokio::spawn({
        let coord = Arc::clone(&coord);
        async move { coord.recover(1_000).await }
    });
    entered.notified().await;
    let stopping = tokio::spawn({
        let coord = Arc::clone(&coord);
        async move { coord.stop_subtree("session_root", "fox@w", 2_000).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    release.notify_one();
    recovering.await.unwrap();
    let outcome = stopping.await.unwrap();
    let seats = coord.coordinator_seats().unwrap();
    assert_eq!(
        seats[&seat].state,
        RemoteState::Stopped,
        "recovery must not write a stale Prepared/Committed state over a concurrent stop"
    );
    assert!(outcome.is_some_and(|outcome| outcome.stopped));
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn spawning_for_a_stopped_owner_is_refused_before_any_state_is_written() {
    let (_temp, home_r, home_w) = peer_env();
    let _env = crate::storage::lock_test_env();
    let stop_home = tempfile::tempdir().unwrap();
    let previous = jcode_env::var_os("JCODE_HOME");
    crate::env::set_var("JCODE_HOME", stop_home.path());
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, runtime);
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, host)]));
    let guard = crate::turn_activity::global()
        .stop("session_stopped_owner")
        .unwrap();
    let failure = coord
        .spawn(spec(
            "session_stopped_owner",
            "fox",
            W,
            Envelope {
                requests: 5,
                ..Envelope::ZERO
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(failure.kind, SpawnRefusalKind::Stopped);
    assert!(failure.detail.contains("stopped"), "{}", failure.detail);
    assert!(coord.coordinator_seats().unwrap().is_empty());
    assert!(
        !home_r.join("federation").join("budgets.sqlite3").exists(),
        "no budget record is written for a refused spawn"
    );
    drop(guard);
    if let Some(previous) = previous {
        crate::env::set_var("JCODE_HOME", previous);
    } else {
        crate::env::remove_var("JCODE_HOME");
    }
}

#[tokio::test]
async fn reused_address_await_resolves_to_the_live_seat_and_keeps_seat_history() {
    let (_temp, home_r, _home_w) = peer_env();
    Store::new(&home_r).initialize().unwrap();
    let (coord, _transport) = coordinator(&home_r, HashMap::new());
    let old_seat = SeatId(OpId::from_bytes([0x30; 16]));
    let new_seat = SeatId(OpId::from_bytes([0x20; 16]));
    let mut old = record_with(
        old_seat,
        RemoteState::Stopped,
        Some(key("session_old_await")),
    );
    old.reported_status = Some("stopped".into());
    old.report = Some("old".into());
    let mut new = record_with(
        new_seat,
        RemoteState::Committed,
        Some(key("session_new_await")),
    );
    new.reported_status = Some("ready".into());
    new.report = Some("new".into());
    insert_seat(&home_r, old);
    insert_seat(&home_r, new);
    let rows = vec![row(
        "fox@w",
        RosterLink::Connected,
        RosterLifecycle::Running,
    )];
    let live = coord.remote_members("session_root", &["fox@w".into()], &["ready".into()], &rows);
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].status, "ready");
    assert_eq!(live[0].completion_report.as_deref(), Some("new"));
    assert!(live[0].done);
    let historical = coord.remote_members(
        "session_root",
        &[old_seat.0.to_string()],
        &["stopped".into()],
        &rows,
    );
    assert_eq!(historical.len(), 1);
    assert_eq!(historical[0].status, "stopped");
}

#[test]
fn hosted_prepare_persists_the_placement_and_builds_the_seat_grant() {
    let (_temp, _home_r, home_w) = peer_env();
    let host = hosted(&home_w, Arc::new(FakeRuntime::default()));
    let seat = SeatId(OpId::from_bytes([0x91; 16]));
    let placement = default_placement();
    let cmd = prepare_cmd_with(1, seat, 1, placement.clone(), Some(30));
    assert!(matches!(
        host.handle(R, cmd),
        jcode_federation_types::spawn::SpawnReply::Receipt(_)
    ));
    let stored = Store::new(&home_w)
        .all_seats()
        .unwrap()
        .into_iter()
        .find_map(|body| match body {
            SeatBody::Host(host) => Some(host),
            _ => None,
        })
        .expect("prepare stores the seat");
    assert_eq!(stored.model, placement.route.model());
    assert_eq!(stored.effort, placement.effort);
    assert_eq!(stored.route_provider, placement.route.provider());
    assert_eq!(stored.api_method, placement.api_method);
    assert_eq!(stored.tools.as_deref(), Some(placement.tools.as_slice()));
    assert_eq!(stored.runtime_secs, Some(30));
    let grant = super::super::hosted_runtime::hosted_seat_grant(
        &stored,
        &stored.route_provider,
        &stored.model,
        stored.effort.as_deref(),
    )
    .expect("the hosted seat has a grant");
    assert_eq!(grant.tools.as_deref(), Some(placement.tools.as_slice()));
    assert_eq!(grant.limits.runtime_secs, Some(30));
    assert_eq!(grant.model_policy.effort_cap, placement.effort);
    assert_eq!(
        grant.model_policy.route_allowlists,
        vec![vec![format!(
            "{}:{}",
            placement.route.provider(),
            placement.route.model()
        )]]
    );
    assert!(grant.spawn.is_none(), "a hosted seat cannot spawn");
    let mut bare = stored;
    bare.tools = None;
    bare.runtime_secs = None;
    bare.effort = None;
    assert!(
        super::super::hosted_runtime::hosted_seat_grant(&bare, "", "", None).is_none(),
        "an unrestricted worker keeps no extra grant"
    );
}

#[test]
fn hosted_prepare_refuses_a_premium_model_that_needs_owner_approval() {
    let (_temp, _home_r, home_w) = peer_env();
    let table = offer_table(&[("claude-fable-5", &[], None)], &["read"]);
    let placement = placement_for(&table, "openai-compatible:claude-fable-5");
    let runtime = Arc::new(FakeRuntime::with_offers(table));
    let host = hosted(&home_w, runtime);
    let seat = SeatId(OpId::from_bytes([0x92; 16]));
    let reply = host.handle(R, prepare_cmd_with(1, seat, 1, placement, None));
    let jcode_federation_types::spawn::SpawnReply::Refused(refusal) = reply else {
        panic!("premium model must be refused at prepare");
    };
    assert_eq!(refusal.kind, SpawnRefusalKind::ModelUnavailable);
    assert!(
        refusal.detail.contains("premium model"),
        "{}",
        refusal.detail
    );
    assert!(
        Store::new(&home_w).all_seats().unwrap().is_empty(),
        "refused prepare leaves no seat"
    );
}
