//! Behavior tests for remote tool grants: R narrows, W enforces and stores
//! the concrete list, and a host restart keeps it.

use super::super::hosted::Hosted;
use super::super::remote::SpawnSpec;
use super::*;
use crate::message::{Message, Role, StreamEvent, ToolDefinition};
use crate::protocol::SwarmMemberRuntime;
use crate::provider::{EventStream, Provider};
use crate::server::comm_session::grant_admission;
use crate::server::harness_listener::federation::offers::{
    GrantConstraints, OwnerPolicy, PlacementRequest,
};
use crate::server::harness_listener::federation::spawn::RemoteAdmission;
use jcode_federation_types::spawn::{Placement, SpawnReply};
use jcode_session_types::{SpawnGrant, SpawnLimits, SpawnModelPolicy};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::RwLock;

fn budget(requests: u64) -> Envelope {
    Envelope {
        requests,
        ..Envelope::ZERO
    }
}

fn grant_with(requests: u32, tools: Option<Vec<&str>>, exclude: &[&str]) -> SpawnGrant {
    SpawnGrant {
        tools: tools.map(|names| names.into_iter().map(str::to_owned).collect()),
        exclude_tools: exclude.iter().map(|name| (*name).to_owned()).collect(),
        limits: SpawnLimits {
            requests: Some(requests),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn root_members() -> Arc<RwLock<HashMap<String, crate::server::SwarmMember>>> {
    Arc::new(RwLock::new(HashMap::new()))
}

fn member_with_grant(session_id: &str, grant: SpawnGrant) -> (String, crate::server::SwarmMember) {
    let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
    (
        session_id.to_owned(),
        crate::server::SwarmMember {
            session_id: session_id.to_owned(),
            event_tx,
            event_txs: HashMap::new(),
            working_dir: None,
            swarm_id: Some("swarm".into()),
            swarm_enabled: true,
            status: "ready".into(),
            detail: None,
            friendly_name: Some(session_id.to_owned()),
            report_back_to_session_id: None,
            latest_completion_report: None,
            role: "coordinator".into(),
            joined_at: Instant::now(),
            last_status_change: Instant::now(),
            is_headless: false,
            output_tail: None,
            todo_progress: None,
            todo_items: Vec::new(),
            runtime: SwarmMemberRuntime {
                spawn_grant: Some(grant),
                ..Default::default()
            },
            task_label: None,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn spec_with_admission(
    coordinator: &str,
    label: &str,
    peer: DaemonId,
    budget: Envelope,
    request: PlacementRequest,
    grant_constraints: GrantConstraints,
    host_label: &str,
    admission: Arc<dyn RemoteAdmission>,
) -> SpawnSpec {
    SpawnSpec {
        coordinator: key(coordinator),
        placement: Placement {
            peer,
            workspace: None,
        },
        host_label: host_label.into(),
        label: label.into(),
        prompt: "do the task".into(),
        request,
        grant_constraints,
        agents: crate::config::AgentsConfig::default(),
        owner: OwnerPolicy::default(),
        budget,
        isolation: None,
        admission,
    }
}

fn host_seat(home_w: &std::path::Path) -> super::super::store::HostSeat {
    Store::new(home_w)
        .all_seats()
        .unwrap()
        .into_iter()
        .find_map(|body| match body {
            SeatBody::Host(seat) => Some(seat),
            _ => None,
        })
        .expect("the host stored a seat")
}

#[tokio::test]
async fn remote_grant_narrows_the_seat_to_the_grant_and_shows_it_in_the_reply_and_roster() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, host)]));
    let admission = grant_admission(
        "session_root".into(),
        root_members(),
        Some(grant_with(4, Some(vec!["read"]), &[])),
        None,
    );
    let spawned = coord
        .spawn(spec_with_admission(
            "session_root",
            "fox",
            W,
            budget(4),
            PlacementRequest::default(),
            GrantConstraints::open(),
            "ai-core",
            admission,
        ))
        .await
        .expect("a grant narrower than the offers spawns");
    assert!(!spawned.address.is_empty());
    let seat = host_seat(&home_w);
    assert_eq!(seat.tools.as_deref(), Some(["read".to_string()].as_slice()));
    let grant = super::super::hosted_runtime::hosted_seat_grant(
        &seat,
        &seat.route_provider,
        &seat.model,
        seat.effort.as_deref(),
    )
    .unwrap();
    assert_eq!(
        grant.tools.as_deref(),
        Some(["read".to_string()].as_slice())
    );
    let coordinator = coord.coordinator_seats().unwrap();
    let stored = &coordinator[&spawned.attempt.seat];
    assert_eq!(stored.prepare.placement.tools, vec!["read".to_string()]);
}

#[tokio::test]
async fn exclude_tools_removes_a_tool_the_host_offers() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, host)]));
    let admission = grant_admission(
        "session_root".into(),
        root_members(),
        Some(grant_with(4, None, &["write"])),
        None,
    );
    coord
        .spawn(spec_with_admission(
            "session_root",
            "fox",
            W,
            budget(4),
            PlacementRequest::default(),
            GrantConstraints::open(),
            "ai-core",
            admission,
        ))
        .await
        .expect("an exclude-only grant spawns");
    let seat = host_seat(&home_w);
    assert_eq!(
        seat.tools.as_deref(),
        Some(["bash".to_string(), "read".to_string()].as_slice()),
        "write is removed from the offered set"
    );
    let grant = super::super::hosted_runtime::hosted_seat_grant(
        &seat,
        &seat.route_provider,
        &seat.model,
        seat.effort.as_deref(),
    )
    .unwrap();
    assert_eq!(
        grant.tools.as_deref(),
        Some(["bash".to_string(), "read".to_string()].as_slice())
    );
}

#[tokio::test]
async fn grant_for_a_tool_the_host_lacks_is_refused_naming_the_tool_and_host() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, host)]));
    let admission = grant_admission(
        "session_root".into(),
        root_members(),
        Some(grant_with(4, Some(vec!["gmail"]), &[])),
        None,
    );
    let failure = coord
        .spawn(spec_with_admission(
            "session_root",
            "fox",
            W,
            budget(4),
            PlacementRequest {
                required_tools: vec!["gmail".into()],
                ..PlacementRequest::default()
            },
            GrantConstraints::open(),
            "ai-core",
            admission,
        ))
        .await
        .expect_err("a required tool the host lacks refuses the spawn");
    assert!(
        failure.detail.contains("gmail"),
        "the refusal names the tool: {}",
        failure.detail
    );
    assert!(
        failure.detail.contains("ai-core"),
        "the refusal names the host: {}",
        failure.detail
    );
    assert!(
        failure.detail.contains("does not offer"),
        "the refusal explains what is missing: {}",
        failure.detail
    );
    assert!(
        Store::new(&home_w).all_seats().unwrap().is_empty(),
        "nothing is staged on W"
    );
    assert!(runtime.created.lock().unwrap().is_empty());
    assert!(coord.coordinator_seats().unwrap().is_empty());
    assert!(
        !home_r.join("federation").join("budgets.sqlite3").exists(),
        "no budget is reserved before the refusal"
    );
}

#[tokio::test]
async fn nested_grant_never_widens_past_the_coordinators_own_tools() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, host)]));
    let coordinator_grant = grant_with(4, Some(vec!["read"]), &[]);
    let (session_id, member) = member_with_grant("session_child", coordinator_grant);
    let members = Arc::new(RwLock::new(HashMap::from([(session_id.clone(), member)])));
    let admission = grant_admission(
        session_id.clone(),
        members,
        Some(grant_with(4, Some(vec!["write"]), &[])),
        None,
    );
    let failure = coord
        .spawn(spec_with_admission(
            &session_id,
            "fox",
            W,
            budget(4),
            PlacementRequest {
                required_tools: vec!["write".into()],
                ..PlacementRequest::default()
            },
            GrantConstraints {
                tools: Some(vec!["read".into()]),
                ..GrantConstraints::open()
            },
            "ai-core",
            admission,
        ))
        .await
        .expect_err("a coordinator that lacks write cannot grant it");
    assert!(
        failure.detail.contains("write"),
        "the refusal names the tool: {}",
        failure.detail
    );
    assert!(
        failure.detail.contains("ai-core"),
        "the refusal names the host: {}",
        failure.detail
    );
    assert!(Store::new(&home_w).all_seats().unwrap().is_empty());
    assert!(runtime.created.lock().unwrap().is_empty());
}

#[tokio::test]
async fn no_tool_grant_keeps_the_full_offered_set() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, host)]));
    let admission = grant_admission(
        "session_root".into(),
        root_members(),
        Some(grant_with(4, None, &[])),
        None,
    );
    coord
        .spawn(spec_with_admission(
            "session_root",
            "fox",
            W,
            budget(4),
            PlacementRequest::default(),
            GrantConstraints::open(),
            "ai-core",
            admission,
        ))
        .await
        .expect("a limits-only grant spawns as before");
    let seat = host_seat(&home_w);
    assert_eq!(
        seat.tools.as_deref(),
        Some(["bash".to_string(), "read".to_string(), "write".to_string()].as_slice())
    );
}

#[test]
fn host_refuses_a_placement_tool_it_does_not_offer_even_with_matching_revision() {
    let (_temp, _home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let seat = SeatId(OpId::from_bytes([0xa1; 16]));
    let mut placement = default_placement();
    placement.tools = vec!["read".into(), "gmail".into()];
    let reply = host.handle(R, prepare_cmd_with(1, seat, 1, placement, None));
    let SpawnReply::Refused(refusal) = reply else {
        panic!("a placement carrying an unoffered tool must be refused");
    };
    assert!(
        refusal.detail.contains("gmail"),
        "the refusal names the tool: {}",
        refusal.detail
    );
    assert!(
        refusal.detail.contains("does not offer"),
        "{}",
        refusal.detail
    );
    assert!(
        Store::new(&home_w).all_seats().unwrap().is_empty(),
        "no seat exists after the refusal"
    );
}

#[tokio::test]
async fn seat_tools_survive_a_host_restart() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, host)]));
    let admission = grant_admission(
        "session_root".into(),
        root_members(),
        Some(grant_with(4, Some(vec!["read"]), &[])),
        None,
    );
    coord
        .spawn(spec_with_admission(
            "session_root",
            "fox",
            W,
            budget(4),
            PlacementRequest::default(),
            GrantConstraints::open(),
            "ai-core",
            admission,
        ))
        .await
        .expect("the narrow seat spawns");
    let before = host_seat(&home_w);
    assert_eq!(
        before.tools.as_deref(),
        Some(["read".to_string()].as_slice())
    );
    drop(coord);
    let reopened = Arc::new(Hosted::new(
        home_w.clone(),
        Arc::new(FakeRuntime::default()),
    ));
    reopened.recover();
    let after = host_seat(&home_w);
    assert_eq!(after.tools, before.tools);
    let grant = super::super::hosted_runtime::hosted_seat_grant(
        &after,
        &after.route_provider,
        &after.model,
        after.effort.as_deref(),
    )
    .unwrap();
    assert_eq!(grant.tools, before.tools);
    let reopened_r = Store::new(&home_r);
    reopened_r.initialize().unwrap();
    let coordinator = reopened_r
        .all_seats()
        .unwrap()
        .into_iter()
        .find_map(|body| match body {
            SeatBody::Coordinator(seat) => Some(seat),
            _ => None,
        })
        .expect("R stored the coordinator seat");
    assert_eq!(
        coordinator.prepare.placement.tools,
        vec!["read".to_string()]
    );
}

#[tokio::test]
async fn a_new_tool_matching_the_selector_does_not_join_the_seat_after_restart() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (_temp, home_r, home_w) = peer_env();
    let table = offer_table(
        &[("fake-model", &["low", "high"], None)],
        &["mcp__files__read"],
    );
    let shared = Arc::new(Mutex::new(table));
    let runtime = Arc::new(FakeRuntime::with_shared_offers(Arc::clone(&shared)));
    let host = hosted(&home_w, Arc::clone(&runtime));
    let transport =
        Arc::new(Loopback::new(HashMap::from([(W, host)])).with_table(W, Arc::clone(&shared)));
    Store::new(&home_r).initialize().unwrap();
    let roster = Roster::new(home_r.clone());
    let coord = Coordinator::new(home_r.clone(), roster, transport);
    let admission = grant_admission(
        "session_root".into(),
        root_members(),
        Some(grant_with(4, Some(vec!["mcp__files"]), &[])),
        None,
    );
    let spawned = coord
        .spawn(spec_with_admission(
            "session_root",
            "fox",
            W,
            budget(4),
            PlacementRequest {
                required_tools: vec!["mcp__files".into()],
                ..PlacementRequest::default()
            },
            GrantConstraints::open(),
            "ai-core",
            admission,
        ))
        .await
        .expect("a selector grant resolves to the concrete offered tool");
    assert!(!spawned.address.is_empty());
    let before = host_seat(&home_w);
    assert_eq!(
        before.tools.as_deref(),
        Some(["mcp__files__read".to_string()].as_slice())
    );
    *shared.lock().unwrap() = offer_table(
        &[("fake-model", &["low", "high"], None)],
        &["mcp__files__read", "mcp__files__write"],
    );
    let reopened = Arc::new(Hosted::new(
        home_w.clone(),
        Arc::new(FakeRuntime::with_shared_offers(Arc::clone(&shared))),
    ));
    reopened.recover();
    let after = host_seat(&home_w);
    assert_eq!(
        after.tools.as_deref(),
        Some(["mcp__files__read".to_string()].as_slice()),
        "a new matching tool does not join the committed seat"
    );
    let grant = super::super::hosted_runtime::hosted_seat_grant(
        &after,
        &after.route_provider,
        &after.model,
        after.effort.as_deref(),
    )
    .unwrap();
    assert_eq!(
        grant.tools.as_deref(),
        Some(["mcp__files__read".to_string()].as_slice())
    );
}

#[derive(Clone)]
struct HostedToolProbe;

#[async_trait::async_trait]
impl Provider for HostedToolProbe {
    async fn complete(
        &self,
        messages: &[Message],
        _tools: &[ToolDefinition],
        _system: &str,
        _resume_session_id: Option<&str>,
    ) -> anyhow::Result<EventStream> {
        let after_tool = messages
            .iter()
            .any(|message| message.role == Role::Assistant);
        let events = if after_tool {
            vec![
                StreamEvent::TextDelta("done".into()),
                StreamEvent::MessageEnd {
                    stop_reason: Some("end_turn".into()),
                },
            ]
        } else {
            vec![
                StreamEvent::ToolUseStart {
                    id: "hosted-forbidden-write".into(),
                    name: "write".into(),
                },
                StreamEvent::ToolInputDelta("{}".into()),
                StreamEvent::ToolUseEnd,
                StreamEvent::MessageEnd {
                    stop_reason: Some("tool_use".into()),
                },
            ]
        };
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }

    fn name(&self) -> &str {
        "openai-compatible"
    }

    fn model(&self) -> String {
        "fake-model".into()
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

#[tokio::test]
async fn hosted_worker_call_outside_its_grant_is_refused_with_the_local_wording() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (_temp, home_r, home_w) = peer_env();
    let runtime = Arc::new(FakeRuntime::default());
    let host = hosted(&home_w, Arc::clone(&runtime));
    let (coord, _transport) = coordinator(&home_r, HashMap::from([(W, host)]));
    let admission = grant_admission(
        "session_root".into(),
        root_members(),
        Some(grant_with(4, Some(vec!["read"]), &[])),
        None,
    );
    coord
        .spawn(spec_with_admission(
            "session_root",
            "fox",
            W,
            budget(4),
            PlacementRequest::default(),
            GrantConstraints::open(),
            "ai-core",
            admission,
        ))
        .await
        .expect("the seat spawns");
    let seat = host_seat(&home_w);
    let mut hosted_grant = super::super::hosted_runtime::hosted_seat_grant(
        &seat,
        &seat.route_provider,
        &seat.model,
        seat.effort.as_deref(),
    )
    .expect("the hosted seat has a grant");
    // The test provider is named for the offered route; keep the tool ceiling.
    hosted_grant.model_policy = SpawnModelPolicy::default();
    let provider: Arc<dyn Provider> = Arc::new(HostedToolProbe);
    let registry = crate::tool::Registry::new(provider.clone()).await;
    let mut worker = crate::agent::Agent::new(provider, registry);
    let id = worker.session_id().to_owned();
    let persisted = jcode_base::worker_budget::register_spawn(&id, Some(&hosted_grant)).unwrap();
    worker
        .prepare_swarm_worker(
            None,
            None,
            crate::session::SwarmWorkerSetup {
                isolation: Default::default(),
                approval: None,
                speed: jcode_message_types::WorkerSpeedStatus {
                    requested: Default::default(),
                    effective: Default::default(),
                    reason: None,
                },
                speed_selection: None,
                profile: None,
                grant: persisted,
            },
        )
        .unwrap();
    worker.restore_session(&id).unwrap();
    let error = worker
        .run_once_capture("try a forbidden tool")
        .await
        .expect_err("the hosted worker cannot call a tool outside its grant");
    assert_eq!(
        error.to_string(),
        "Tool 'write' is not allowed by the spawn grant",
        "the hosted worker gets the same local spawn-grant refusal"
    );
}

#[test]
fn a_placement_for_200_tools_keeps_the_observe_binding_line_bounded() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("federation")).unwrap();
    let names: Vec<String> = (0..200)
        .map(|index| format!("tool_{index:03}_with_a_descriptive_name"))
        .collect();
    let binding = jcode_federation_types::roster::SeatBinding {
        seat: SeatId(OpId::from_bytes([0x99; 16])),
        coordinator: key("session_root"),
        executor: key("session_worker"),
    };
    super::super::remote::write_observe_binding(dir.path(), &binding, W, "fox@ai-core", &names);
    super::super::remote::write_observe_binding(dir.path(), &binding, W, "fox@ai-core", &names);
    let text = std::fs::read_to_string(dir.path().join("federation").join("roster-seats")).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "one line per seat");
    println!("observe_binding_line_bytes_200_tools={}", lines[0].len());
    assert!(
        lines[0].len() < 8 * 1024,
        "one bounded line carries 200 tools: {}",
        lines[0].len()
    );
    assert_eq!(lines[0].split_whitespace().count(), 7);
}

#[test]
fn observe_binding_replacement_across_seat_ids_matches_the_address_field() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("federation")).unwrap();
    let first = jcode_federation_types::roster::SeatBinding {
        seat: SeatId(OpId::from_bytes([0x71; 16])),
        coordinator: key("session_root"),
        executor: key("session_worker_one"),
    };
    let second = jcode_federation_types::roster::SeatBinding {
        seat: SeatId(OpId::from_bytes([0x72; 16])),
        coordinator: key("session_root"),
        executor: key("session_worker_two"),
    };
    super::super::remote::write_observe_binding(
        dir.path(),
        &first,
        W,
        "fox@ai-core",
        &["read".to_string()],
    );
    super::super::remote::write_observe_binding(
        dir.path(),
        &second,
        W,
        "fox@ai-core",
        &["read".to_string(), "bash".to_string()],
    );
    let text = std::fs::read_to_string(dir.path().join("federation").join("roster-seats")).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "a respawn replaces the old seat binding");
    assert!(
        lines[0].contains(&second.seat.0.to_string()),
        "{}",
        lines[0]
    );
    assert!(
        lines[0].contains(r#"tools=["read","bash"]"#),
        "{}",
        lines[0]
    );
}
