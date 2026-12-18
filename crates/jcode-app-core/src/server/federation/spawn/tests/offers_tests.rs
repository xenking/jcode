//! Behavior tests for resolved remote placements and the seat runtime grant.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::future::BoxFuture;
use jcode_federation_types::{
    OpId,
    budget::Envelope,
    offers::ResolvedPlacement,
    spawn::{
        LeaseAnswer, SpawnOperation, SpawnOutcome, SpawnRefusalKind, SpawnReply, WorkerReport,
    },
};

use super::super::store::HostState;
use super::*;
use crate::server::harness_listener::federation::offers::{
    GrantConstraints, OwnerPolicy, PlacementInput, PlacementRequest, resolve_placement,
};
use crate::server::harness_listener::federation::spawn::remote::SpawnSpec;
use crate::server::harness_listener::federation::spawn::{
    AdmittedRemote, RemoteAdmission, SpawnFailure,
};

fn budget(requests: u64) -> Envelope {
    Envelope {
        requests,
        ..Envelope::ZERO
    }
}

#[tokio::test]
async fn spawn_refuses_a_model_w_does_not_offer_before_any_record_and_lists_offers() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, host)]));
    let spec = spec_with(
        "session_root",
        "fox",
        W,
        budget(4),
        PlacementRequest {
            model: Some("openai-compatible:missing-model".into()),
            ..PlacementRequest::default()
        },
        GrantConstraints::open(),
        None,
    );
    let failure = coord
        .spawn(spec)
        .await
        .expect_err("a model W does not offer must be refused");
    assert_eq!(failure.kind, SpawnRefusalKind::ModelUnavailable);
    assert!(
        failure.detail.contains("W does not offer"),
        "{}",
        failure.detail
    );
    assert!(
        failure.detail.contains("openai-compatible:fake-model"),
        "{}",
        failure.detail
    );
    assert_eq!(
        failure.choices,
        vec!["openai-compatible:fake-model".to_string()]
    );
    assert!(
        coord.coordinator_seats().unwrap().is_empty(),
        "no seat record on R"
    );
    assert!(
        !home_r.join("federation").join("budgets.sqlite3").exists(),
        "no budget record on R"
    );
    assert!(
        Store::new(&home_w).all_seats().unwrap().is_empty(),
        "no seat record on W"
    );
    assert!(
        runtime.created.lock().unwrap().is_empty(),
        "no session on W"
    );
}

#[tokio::test]
async fn w_refuses_when_its_offers_change_between_resolve_and_confirm() {
    let (_temp, home_r, home_w) = peer_env();
    let old = offer_table(&[("fake-model", &["low"], None)], &["read", "write"]);
    let next = offer_table(&[("other-model", &["low"], None)], &["read", "write"]);
    let shared = Arc::new(Mutex::new(old));
    let runtime = Arc::new(FakeRuntime::with_shared_offers(Arc::clone(&shared)));
    let host = hosted(&home_w, Arc::clone(&runtime));
    let transport =
        Arc::new(Loopback::new(HashMap::from([(W, host)])).with_table(W, Arc::clone(&shared)));
    transport.swap_on_prepare(W, Arc::clone(&shared), next);
    Store::new(&home_r).initialize().unwrap();
    let roster = Roster::new(home_r.clone());
    let coord = Coordinator::new(home_r.clone(), roster, transport);
    let failure = coord
        .spawn(spec("session_root", "fox", W, budget(4)))
        .await
        .expect_err("W's offer change must refuse the placement");
    assert_eq!(failure.kind, SpawnRefusalKind::PlacementChanged);
    assert!(
        failure.detail.contains("offer_revision_stale"),
        "{}",
        failure.detail
    );
    assert!(
        failure
            .choices
            .contains(&"openai-compatible:other-model".to_string()),
        "{:?}",
        failure.choices
    );
    assert!(
        Store::new(&home_w).all_seats().unwrap().is_empty(),
        "W leaves no seat when it refuses prepare"
    );
    assert!(runtime.created.lock().unwrap().is_empty());
    let seats = coord.coordinator_seats().unwrap();
    assert!(
        seats
            .values()
            .all(|seat| matches!(seat.state, RemoteState::Failed)),
        "R keeps no live seat: {seats:?}"
    );
}

#[tokio::test]
async fn resolved_effort_and_tools_are_what_the_hosted_seat_runs_with() {
    let (_temp, home_r, home_w) = peer_env();
    let table = offer_table(
        &[("fake-model", &["low", "high"], Some("low"))],
        &["read", "write", "bash"],
    );
    let shared = Arc::new(Mutex::new(table.clone()));
    let runtime = Arc::new(FakeRuntime::with_shared_offers(Arc::clone(&shared)));
    let host = hosted(&home_w, Arc::clone(&runtime));
    let transport =
        Arc::new(Loopback::new(HashMap::from([(W, host)])).with_table(W, Arc::clone(&shared)));
    Store::new(&home_r).initialize().unwrap();
    let roster = Roster::new(home_r.clone());
    let coord = Coordinator::new(home_r.clone(), roster, transport);
    let constraints = GrantConstraints {
        tools: Some(vec!["read".into()]),
        ..GrantConstraints::open()
    };
    let request = PlacementRequest {
        model: Some("openai-compatible:fake-model".into()),
        effort: Some("high".into()),
        ..PlacementRequest::default()
    };
    let expected = resolve_placement(PlacementInput {
        agents: &crate::config::AgentsConfig::default(),
        owner: &OwnerPolicy::default(),
        grant: &constraints,
        offers: &table,
        request: &request,
    })
    .unwrap();
    assert_eq!(expected.effort.as_deref(), Some("low"));
    assert_eq!(expected.tools, vec!["read".to_string()]);
    coord
        .spawn(spec_with(
            "session_root",
            "fox",
            W,
            budget(4),
            request,
            constraints,
            Some(25),
        ))
        .await
        .expect("the resolved placement spawns");
    let seats = runtime.seats.lock().unwrap().clone();
    let seat = seats.first().expect("the hosted seat was created");
    assert_eq!(seat.model, expected.route.model());
    assert_eq!(seat.route_provider, expected.route.provider());
    assert_eq!(seat.api_method, expected.api_method);
    assert_eq!(seat.effort, expected.effort);
    assert_eq!(seat.tools.as_deref(), Some(expected.tools.as_slice()));
    let grant = super::super::hosted_runtime::hosted_seat_grant(
        seat,
        &seat.route_provider,
        &seat.model,
        seat.effort.as_deref(),
    )
    .expect("the hosted seat runs with a grant");
    assert_eq!(grant.tools.as_deref(), Some(expected.tools.as_slice()));
    assert_eq!(grant.limits.runtime_secs, Some(25));
    assert_eq!(grant.model_policy.effort_cap, expected.effort);
}

#[tokio::test]
async fn seat_whose_runtime_secs_ends_stops_taking_turns_on_w_and_r_sees_it() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, Arc::clone(&host))]));
    let spawned = coord
        .spawn(spec_with(
            "session_root",
            "fox",
            W,
            budget(20),
            PlacementRequest::default(),
            GrantConstraints::open(),
            Some(2),
        ))
        .await
        .expect("the seat spawns with a runtime cap");
    let seat = Store::new(&home_w)
        .all_seats()
        .unwrap()
        .into_iter()
        .find_map(|body| match body {
            SeatBody::Host(seat) => Some(seat),
            _ => None,
        })
        .expect("W stored the seat");
    assert_eq!(seat.runtime_secs, Some(2));
    let session = spawned.session.clone();
    assert!(
        host.begin_challenge(spawned.attempt, Duration::ZERO)
            .is_some()
    );
    assert!(host.accept_lease(
        &LeaseAnswer {
            attempt: spawned.attempt,
            nonce: 1,
            length_ms: jcode_federation_types::spawn::LEASE_LENGTH_MS,
        },
        Duration::ZERO,
    ));
    assert!(
        host.lease_live(session.as_str(), Duration::from_millis(100)),
        "the lease and runtime are live before expiry"
    );
    runtime.exhaust(spawned.attempt.seat);
    assert!(
        !host.lease_live(session.as_str(), Duration::from_millis(100)),
        "an exhausted runtime stops taking turns on W"
    );
    host.enforce_runtime();
    assert_eq!(
        runtime.stopped.lock().unwrap().as_slice(),
        &[session.to_string()],
        "W stops the seat's session tree"
    );
    assert!(
        host.committed_seats().is_empty(),
        "the stopped seat takes no more turns"
    );
    let reportable = host.reportable_seats();
    assert_eq!(reportable.len(), 1);
    assert_eq!(reportable[0].state, HostState::Stopped);
    assert_eq!(reportable[0].session.as_ref(), Some(&session));
    let report = WorkerReport {
        attempt: spawned.attempt,
        status: "stopped".into(),
        report: None,
        report_id: Some(1),
    };
    let payload = SpawnCommand {
        op: OpId::from_bytes([0x66; 16]),
        body: SpawnOperation::Report(report.clone()),
    }
    .digest()
    .unwrap();
    coord
        .handle_report(W, OpId::from_bytes([0x66; 16]), payload, &report)
        .await;
    let row = roster_row(
        &spawned.address,
        RosterLink::Connected,
        RosterLifecycle::Running,
    );
    let seen = coord.remote_members("session_root", &[], &["stopped".to_string()], &[row]);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].status, "stopped");
    assert!(seen[0].done, "R sees the stopped seat");
    let stored = coord.coordinator_seats().unwrap()[&spawned.attempt.seat].clone();
    assert_eq!(stored.state, RemoteState::Stopped);
    let replacement = coord
        .spawn(spec_with(
            "session_root",
            "fox",
            W,
            budget(20),
            PlacementRequest::default(),
            GrantConstraints::open(),
            Some(2),
        ))
        .await
        .expect("the stopped seat released its address and slot");
    assert_eq!(replacement.address, spawned.address);
}

#[test]
fn retry_of_prepare_after_a_lost_reply_does_not_double_the_time_budget() {
    let (_temp, _home_r, home_w) = peer_env();
    let host = hosted(&home_w, Arc::new(FakeRuntime::default()));
    let seat = SeatId(OpId::from_bytes([0x93; 16]));
    let cmd = prepare_cmd_with(1, seat, 1, default_placement(), Some(30));
    let first = host.handle(R, cmd.clone());
    assert!(matches!(first, SpawnReply::Receipt(_)));
    drop(first);
    let retry = host.handle(R, cmd.clone());
    let SpawnReply::Receipt(receipt) = retry else {
        panic!("a same-op retry must return the stored receipt");
    };
    assert!(matches!(receipt.outcome, SpawnOutcome::Prepared(_)));
    let different_op = SpawnCommand {
        op: OpId::from_bytes([0x94; 16]),
        body: cmd.body.clone(),
    };
    assert!(matches!(
        host.handle(R, different_op),
        SpawnReply::Receipt(_)
    ));
    let seats = Store::new(&home_w).all_seats().unwrap();
    assert_eq!(seats.len(), 1, "a prepare retry stages one seat");
    let SeatBody::Host(seat) = seats.into_iter().next().unwrap() else {
        panic!("expected a hosted seat");
    };
    assert_eq!(
        seat.runtime_secs,
        Some(30),
        "the retried prepare keeps the same time budget"
    );
}

#[tokio::test]
async fn explicit_runtime_secs_reaches_the_prepare_grant() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, host)]));
    let admission = Arc::new(RecordingAdmission::default());
    let spec = SpawnSpec {
        coordinator: key("session_root"),
        placement: Placement {
            peer: W,
            workspace: None,
        },
        host_label: "w".into(),
        label: "fox".into(),
        prompt: "task".into(),
        request: PlacementRequest::default(),
        grant_constraints: GrantConstraints::open(),
        agents: crate::config::AgentsConfig::default(),
        owner: OwnerPolicy::default(),
        budget: budget(4),
        isolation: None,
        admission: Arc::clone(&admission) as Arc<dyn RemoteAdmission>,
    };
    coord.spawn(spec).await.expect("the seat spawns");
    assert_eq!(admission.seen.lock().unwrap().len(), 1);
    let seat = Store::new(&home_w)
        .all_seats()
        .unwrap()
        .into_iter()
        .find_map(|body| match body {
            SeatBody::Host(seat) => Some(seat),
            _ => None,
        })
        .unwrap();
    assert_eq!(seat.runtime_secs, Some(7));
    assert!(runtime.created.lock().unwrap().len() == 1);
}

#[tokio::test]
async fn coordinator_reserves_and_sends_the_admitted_effective_budget() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, host)]));
    let mut spec = spec("session_root", "fox", W, budget(20));
    spec.admission = Arc::new(FixedBudgetAdmission);
    coord.spawn(spec).await.expect("the seat spawns");
    let seats = coord.coordinator_seats().unwrap();
    let seat = seats.values().next().expect("one seat");
    assert_eq!(seat.prepare.budget.requests, 3);
    assert_eq!(seat.prepare.budget.tool_calls, 4);
    assert_eq!(seat.prepare.placement.tools, vec!["read".to_string()]);
    assert_eq!(
        runtime.seats.lock().unwrap()[0].tools.as_deref(),
        Some(["read".to_string()].as_slice())
    );
}

#[tokio::test]
async fn runtime_stop_retries_after_cleanup_failure() {
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, Arc::clone(&host))]));
    let spawned = coord
        .spawn(spec_with(
            "session_root",
            "fox",
            W,
            budget(20),
            PlacementRequest::default(),
            GrantConstraints::open(),
            Some(2),
        ))
        .await
        .expect("the seat spawns with a runtime cap");
    let session = spawned.session.clone();
    runtime.exhaust(spawned.attempt.seat);
    runtime.fail_next_stops(1);
    host.enforce_runtime();
    let seats = Store::new(&home_w).all_seats().unwrap();
    let SeatBody::Host(seat) = seats.into_iter().next().expect("hosted seat") else {
        panic!("expected a hosted seat");
    };
    assert_eq!(seat.state, HostState::Stopping);
    let stop_op = seat.stop_op.expect("the stop op is kept for retry");
    assert!(runtime.stopped.lock().unwrap().is_empty());
    host.enforce_runtime();
    let seats = Store::new(&home_w).all_seats().unwrap();
    let SeatBody::Host(seat) = seats.into_iter().next().expect("hosted seat") else {
        panic!("expected a hosted seat");
    };
    assert_eq!(seat.state, HostState::Stopped);
    assert_eq!(seat.stop_op, Some(stop_op));
    assert_eq!(
        runtime.stopped.lock().unwrap().as_slice(),
        &[session.to_string()]
    );
}

#[test]
fn legacy_prepare_record_without_placement_loads_after_migration() {
    let (_temp, home_r, _home_w) = peer_env();
    let store = Store::new(&home_r);
    store.initialize().unwrap();
    let seat = record_with(
        SeatId(OpId::from_bytes([0x44; 16])),
        RemoteState::Committed,
        Some(key("session_legacy")),
    );
    let mut body = serde_json::to_value(SeatBody::Coordinator(seat.clone())).unwrap();
    let prepare = body
        .get_mut("Coordinator")
        .and_then(|body| body.get_mut("prepare"))
        .and_then(serde_json::Value::as_object_mut)
        .expect("stored prepare");
    prepare.remove("placement");
    prepare.insert("model".into(), serde_json::json!("fake-model"));
    prepare.insert("effort".into(), serde_json::Value::Null);
    prepare.insert("model_policy".into(), serde_json::Value::Null);
    let db = rusqlite::Connection::open(home_r.join("federation").join("spawn.sqlite3")).unwrap();
    db.execute(
        "INSERT INTO seats(seat, generation, role, body) VALUES(?1, ?2, 'coordinator', ?3)",
        rusqlite::params![
            seat.attempt.seat.0.to_string(),
            seat.attempt.generation as i64,
            serde_json::to_string(&body).unwrap()
        ],
    )
    .unwrap();
    db.execute(
        "INSERT INTO current(seat, generation) VALUES(?1, ?2)",
        rusqlite::params![
            seat.attempt.seat.0.to_string(),
            seat.attempt.generation as i64
        ],
    )
    .unwrap();
    drop(db);
    let reopened = Store::new(&home_r);
    reopened.initialize().unwrap();
    let loaded = reopened.all_seats().unwrap();
    assert_eq!(loaded.len(), 1);
    let SeatBody::Coordinator(loaded) = loaded.into_iter().next().unwrap() else {
        panic!("expected a coordinator seat");
    };
    assert_eq!(loaded.prepare.budget, seat.prepare.budget);
    assert_eq!(loaded.prepare.placement.route.to_string(), "legacy:unknown");
    assert_eq!(loaded.prepare.placement.api_method, "legacy");
    let updated = reopened
        .update_lease(seat.attempt, W, 123)
        .unwrap()
        .expect("a legacy committed seat can renew its lease");
    assert_eq!(updated.last_lease_ms, Some(123));
}

#[derive(Default)]
struct RecordingAdmission {
    seen: Mutex<Vec<ResolvedPlacement>>,
}

struct FixedBudgetAdmission;

impl RemoteAdmission for FixedBudgetAdmission {
    fn admit<'a>(
        &'a self,
        _placement: &'a ResolvedPlacement,
    ) -> BoxFuture<'a, Result<AdmittedRemote, SpawnFailure>> {
        Box::pin(async move {
            Ok(AdmittedRemote {
                runtime_secs: None,
                budget: Some(Envelope {
                    requests: 3,
                    tool_calls: 4,
                    ..Envelope::ZERO
                }),
                tools: Some(vec!["read".into()]),
            })
        })
    }
}

impl RemoteAdmission for RecordingAdmission {
    fn admit<'a>(
        &'a self,
        placement: &'a ResolvedPlacement,
    ) -> BoxFuture<'a, Result<AdmittedRemote, SpawnFailure>> {
        Box::pin(async move {
            self.seen.lock().unwrap().push(placement.clone());
            Ok(AdmittedRemote {
                runtime_secs: Some(7),
                budget: None,
                tools: None,
            })
        })
    }
}

fn roster_row(address: &str, link: RosterLink, lifecycle: RosterLifecycle) -> RosterRow {
    RosterRow {
        seat_id: "seat".into(),
        address: address.into(),
        host: "w".into(),
        execution: Some(Execution {
            lifecycle,
            source_cursor: 1,
        }),
        link,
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
