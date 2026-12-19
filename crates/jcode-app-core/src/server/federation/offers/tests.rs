use super::*;
use crate::config::AgentsConfig;
use crate::provider::ModelRoute;
use jcode_federation_types::offers::{PlacementCause, ResolveReply};
use jcode_session_types::SpawnModelPolicy;

fn id(byte: u8) -> RouteId {
    RouteId::from_bytes([byte; 16])
}

const FAKE_METHOD: &str = "openai-compatible:openai-compatible";

fn offers_table(routes: &[(&str, &str, &[&str])], tools: &[&str]) -> OfferTable {
    let offers = routes
        .iter()
        .enumerate()
        .map(|(index, (api_method, model, efforts))| {
            let efforts: Vec<String> = efforts.iter().map(|level| (*level).to_owned()).collect();
            RouteOffer::new(id((index + 1) as u8), api_method, model, efforts, None).unwrap()
        })
        .collect();
    let entries = tools
        .iter()
        .map(|name| {
            ToolManifestEntry::new(name, &serde_json::json!({"type": "object"}), false).unwrap()
        })
        .collect();
    OfferTable::build(offers, entries).unwrap()
}

fn fake_table(routes: &[(&str, &[&str])], tools: &[&str]) -> OfferTable {
    let mapped: Vec<(String, String, Vec<&str>)> = routes
        .iter()
        .map(|(model, efforts)| {
            (
                FAKE_METHOD.to_owned(),
                (*model).to_owned(),
                efforts.to_vec(),
            )
        })
        .collect();
    let refs: Vec<(&str, &str, &[&str])> = mapped
        .iter()
        .map(|(method, model, efforts)| (method.as_str(), model.as_str(), efforts.as_slice()))
        .collect();
    offers_table(&refs, tools)
}

fn owner_with(models: &[&str]) -> OwnerPolicy {
    OwnerPolicy {
        model_allowlist: models.iter().map(|model| model.parse().unwrap()).collect(),
        ..OwnerPolicy::default()
    }
}

fn request(model: &str) -> PlacementRequest {
    PlacementRequest {
        model: Some(model.to_owned()),
        effort: Some("low".to_owned()),
        ..PlacementRequest::default()
    }
}

fn resolve(
    agents: &AgentsConfig,
    owner: &OwnerPolicy,
    grant: &GrantConstraints,
    table: &OfferTable,
    request: &PlacementRequest,
) -> Result<ResolvedPlacement, PlacementRefusal> {
    resolve_placement(PlacementInput {
        agents,
        owner,
        grant,
        offers: table,
        request,
    })
}

#[test]
fn a_route_outside_the_owner_allowlist_is_refused_with_what_was_available() {
    let table = fake_table(&[("gpt-5.5", &["low"]), ("other", &[])], &["read"]);
    let owner = owner_with(&["openai-compatible:other"]);
    let refusal = resolve(
        &AgentsConfig::default(),
        &owner,
        &GrantConstraints::open(),
        &table,
        &request("openai-compatible:gpt-5.5"),
    )
    .unwrap_err();
    assert_eq!(refusal.cause, PlacementCause::ModelNotAllowedByOwner);
    assert_eq!(
        refusal.available.offered[0].to_string(),
        "openai-compatible:gpt-5.5"
    );
    assert_eq!(
        refusal.available.owner_allowlist[0].to_string(),
        "openai-compatible:other"
    );
    assert!(
        refusal.detail.contains("openai-compatible:gpt-5.5"),
        "{}",
        refusal.detail
    );
    assert!(
        refusal.detail.contains("openai-compatible:other"),
        "{}",
        refusal.detail
    );
}

#[test]
fn a_route_outside_the_ancestor_grant_is_refused_with_what_was_available() {
    let table = fake_table(&[("gpt-5.5", &["low"]), ("other", &[])], &["read"]);
    let owner = owner_with(&["openai-compatible:gpt-5.5"]);
    let grant = GrantConstraints {
        route_allowlists: vec![vec!["openai-compatible:other".parse().unwrap()]],
        ..GrantConstraints::open()
    };
    let refusal = resolve(
        &AgentsConfig::default(),
        &owner,
        &grant,
        &table,
        &request("openai-compatible:gpt-5.5"),
    )
    .unwrap_err();
    assert_eq!(refusal.cause, PlacementCause::ModelNotAllowedByGrant);
    assert_eq!(
        refusal.available.grant_allowlists[0][0].to_string(),
        "openai-compatible:other"
    );
    assert!(
        refusal.detail.contains("openai-compatible:gpt-5.5"),
        "{}",
        refusal.detail
    );
    assert!(
        refusal.detail.contains("openai-compatible:other"),
        "{}",
        refusal.detail
    );
}

#[test]
fn a_route_the_executor_does_not_offer_is_refused_with_what_it_serves() {
    let table = fake_table(&[("served-a", &[]), ("served-b", &[])], &["read"]);
    let refusal = resolve(
        &AgentsConfig::default(),
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &table,
        &request("openai-compatible:gpt-5.5"),
    )
    .unwrap_err();
    assert_eq!(refusal.cause, PlacementCause::ModelNotOffered);
    let listed: Vec<String> = refusal
        .available
        .offered
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        listed,
        vec!["openai-compatible:served-a", "openai-compatible:served-b"]
    );
    assert!(
        refusal.detail.contains("openai-compatible:served-a"),
        "{}",
        refusal.detail
    );
    assert!(
        refusal.detail.contains("openai-compatible:served-b"),
        "{}",
        refusal.detail
    );
}

#[test]
fn an_unmeterable_transport_is_refused_with_its_reason() {
    let table = offers_table(&[("openai-oauth", "gpt-5.5", &["low"])], &["read"]);
    let refusal = resolve(
        &AgentsConfig::default(),
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &table,
        &request("openai:gpt-5.5"),
    )
    .unwrap_err();
    assert_eq!(refusal.cause, PlacementCause::TransportNotMetered);
    assert_eq!(refusal.available.offered[0].to_string(), "openai:gpt-5.5");
    assert!(
        refusal.detail.contains("openai-oauth"),
        "{}",
        refusal.detail
    );
}

#[test]
fn effort_above_the_owner_cap_is_lowered_as_the_local_rule_does() {
    let mut agents = AgentsConfig::default();
    agents
        .swarm_effort_caps
        .insert("openai-compatible:gpt-5.5".into(), "medium".into());
    let levels = ["low", "medium", "high"];
    let table = fake_table(&[("gpt-5.5", &levels)], &["read"]);
    let mut ask = request("openai-compatible:gpt-5.5");
    ask.effort = Some("high".into());
    let placement = resolve(
        &agents,
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &table,
        &ask,
    )
    .unwrap();
    let local = crate::agent::provider::capped_worker_effort(
        &agents,
        Some("openai-compatible"),
        "openai-compatible",
        "gpt-5.5",
        "high",
        &levels,
    )
    .unwrap();
    assert_eq!(local, "medium");
    assert_eq!(placement.effort.as_deref(), Some(local.as_str()));
}

#[test]
fn effort_above_the_executor_ladder_is_lowered_as_the_local_rule_does() {
    let agents = AgentsConfig::default();
    let levels = ["low", "medium"];
    let table = fake_table(&[("gpt-5.5", &levels)], &["read"]);
    let mut ask = request("openai-compatible:gpt-5.5");
    ask.effort = Some("high".into());
    let placement = resolve(
        &agents,
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &table,
        &ask,
    )
    .unwrap();
    // The local rule lowers only when a cap exists; W's offered ladder is
    // that cap for the remote placement.
    assert_eq!(
        crate::agent::provider::capped_worker_effort(
            &agents,
            Some("openai-compatible"),
            "openai-compatible",
            "gpt-5.5",
            "high",
            &levels,
        )
        .unwrap(),
        "high"
    );
    let mut capped = agents.clone();
    capped
        .swarm_effort_caps
        .insert("openai-compatible:gpt-5.5".into(), "medium".into());
    let local = crate::agent::provider::capped_worker_effort(
        &capped,
        Some("openai-compatible"),
        "openai-compatible",
        "gpt-5.5",
        "high",
        &levels,
    )
    .unwrap();
    assert_eq!(local, "medium");
    assert_eq!(placement.effort.as_deref(), Some(local.as_str()));
}

#[test]
fn effort_above_the_grant_cap_is_refused_as_the_local_rule_does() {
    let levels = ["low", "medium", "high"];
    let table = fake_table(&[("gpt-5.5", &levels)], &["read"]);
    let grant = GrantConstraints {
        effort_cap: Some("low".into()),
        ..GrantConstraints::open()
    };
    let mut ask = request("openai-compatible:gpt-5.5");
    ask.effort = Some("high".into());
    let refusal = resolve(
        &AgentsConfig::default(),
        &OwnerPolicy::default(),
        &grant,
        &table,
        &ask,
    )
    .unwrap_err();
    assert_eq!(refusal.cause, PlacementCause::GrantEffortCap);
    assert!(refusal.detail.contains("low"), "{}", refusal.detail);
    let policy = SpawnModelPolicy {
        route_allowlists: Vec::new(),
        effort_cap: Some("low".into()),
    };
    assert!(
        crate::agent::provider::spawn_model_policy::check_effort(&policy, Some("high")).is_err(),
        "the local grant check refuses the same effort"
    );
}

#[test]
fn a_mandatory_tool_missing_from_the_executor_refuses_and_is_named() {
    let table = fake_table(&[("gpt-5.5", &["low"])], &["read", "bash"]);
    let mut ask = request("openai-compatible:gpt-5.5");
    ask.required_tools = vec!["gmail".into()];
    let refusal = resolve(
        &AgentsConfig::default(),
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &table,
        &ask,
    )
    .unwrap_err();
    assert_eq!(refusal.cause, PlacementCause::RequiredToolNotOffered);
    assert_eq!(refusal.missing_tools, vec!["gmail"]);
    assert!(refusal.detail.contains("gmail"), "{}", refusal.detail);
    assert!(refusal.available.offered_tools.contains(&"read".to_owned()));
}

#[test]
fn a_mandatory_tool_outside_r_policy_refuses_as_not_permitted() {
    let table = fake_table(&[("gpt-5.5", &["low"])], &["read", "bash"]);
    let owner = OwnerPolicy {
        tools_allowed: Some(vec!["read".into()]),
        ..OwnerPolicy::default()
    };
    let mut ask = request("openai-compatible:gpt-5.5");
    ask.required_tools = vec!["bash".into()];
    let refusal = resolve(
        &AgentsConfig::default(),
        &owner,
        &GrantConstraints::open(),
        &table,
        &ask,
    )
    .unwrap_err();
    assert_eq!(refusal.cause, PlacementCause::RequiredToolNotPermitted);
    assert_eq!(refusal.missing_tools, vec!["bash"]);
}

#[test]
fn an_optional_tool_is_dropped_and_listed() {
    let table = fake_table(&[("gpt-5.5", &["low"])], &["read", "bash"]);
    let owner = OwnerPolicy {
        tools_allowed: Some(vec!["read".into()]),
        ..OwnerPolicy::default()
    };
    let mut ask = request("openai-compatible:gpt-5.5");
    ask.optional_tools = vec!["gmail".into(), "bash".into(), "read".into()];
    let placement = resolve(
        &AgentsConfig::default(),
        &owner,
        &GrantConstraints::open(),
        &table,
        &ask,
    )
    .unwrap();
    assert_eq!(placement.tools, vec!["read"]);
    assert_eq!(placement.dropped_optional_tools, vec!["bash", "gmail"]);
}

#[test]
fn a_placement_against_an_old_offer_revision_is_refused_by_w() {
    let before = fake_table(&[("gpt-5.5", &["low"]), ("only-on-w", &[])], &["read"]);
    let placement = resolve(
        &AgentsConfig::default(),
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &before,
        &request("openai-compatible:gpt-5.5"),
    )
    .unwrap();
    // Login removed: W now serves a table without the second route, so the
    // revision the placement names is gone.
    let after = fake_table(&[("gpt-5.5", &["low"])], &["read"]);
    assert_ne!(before.revision(), after.revision());
    let refusal = confirm_placement(&after, &placement).unwrap_err();
    assert_eq!(refusal.cause, PlacementCause::OfferRevisionStale);
    assert!(
        refusal.detail.contains("Resolve again"),
        "{}",
        refusal.detail
    );
    assert!(confirmation(&after, &placement).is_refused());
    let refreshed = resolve(
        &AgentsConfig::default(),
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &after,
        &request("openai-compatible:gpt-5.5"),
    )
    .unwrap();
    assert_eq!(refreshed.offer_revision, after.revision());
    confirm_placement(&after, &refreshed).unwrap();
}

fn confirmation(table: &OfferTable, placement: &ResolvedPlacement) -> ResolveReply {
    match confirm_placement(table, placement) {
        Ok(()) => ResolveReply::Confirmed {
            placement: placement.clone(),
        },
        Err(refusal) => ResolveReply::Refused { refusal },
    }
}

trait IsRefused {
    fn is_refused(&self) -> bool;
}

impl IsRefused for ResolveReply {
    fn is_refused(&self) -> bool {
        matches!(self, ResolveReply::Refused { .. })
    }
}

#[test]
fn an_offer_table_from_a_logged_in_fixture_holds_no_credential_account_or_path() {
    use jcode_federation_types::offers::RouteOffer;
    use jcode_provider_core::{RouteCheapnessEstimate, RouteCostConfidence, RouteCostSource};
    let route = ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: Some(vec!["low".into(), "high".into()]),
        model: "gpt-5.5".into(),
        provider: "OpenAI".into(),
        api_method: "openai-compatible:fixture@acct-7f3".into(),
        available: true,
        detail: "/Users/fixture/secret sk-fixture-token acct-7f3@example.test".into(),
        cheapness: Some(RouteCheapnessEstimate::metered(
            RouteCostSource::Heuristic,
            RouteCostConfidence::Low,
            1000,
            2000,
            None,
            Some("note acct-7f3 /Users/fixture".into()),
        )),
        usage: None,
        account: Some("acct-7f3".into()),
        icon: Some("/Users/fixture/icon.png".into()),
    };
    let host = HostPolicy {
        allowed_models: Vec::new(),
        tools_allowed: None,
        tools_disabled: Default::default(),
    };
    let offers: Vec<RouteOffer> =
        build_offers(&[route], &host, &AgentsConfig::default(), [9; 32]).unwrap();
    let table = OfferTable::build(
        offers,
        vec![
            ToolManifestEntry::new("read", &serde_json::json!({"type": "object"}), false).unwrap(),
        ],
    )
    .unwrap();
    let json = serde_json::to_string(&table).unwrap();
    for forbidden in [
        "acct-7f3",
        "sk-fixture-token",
        "/Users/fixture",
        "example.test",
        "OpenAI",
        "secret",
    ] {
        assert!(!json.contains(forbidden), "{forbidden} leaked in {json}");
    }
    assert!(json.contains("fixture:gpt-5.5"), "{json}");
    assert!(json.contains("openai-compatible:fixture"), "{json}");
    assert!(json.contains("input_per_mtok_micros"), "{json}");
    let placement = resolve(
        &AgentsConfig::default(),
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &table,
        &PlacementRequest {
            model: Some("fixture:gpt-5.5".into()),
            effort: Some("low".into()),
            ..PlacementRequest::default()
        },
    )
    .unwrap();
    assert_eq!(placement.route.to_string(), "fixture:gpt-5.5");
    assert_eq!(placement.offer_revision, table.revision());
    assert_eq!(placement.manifest_digest, table.tools().digest());
}

#[test]
fn a_confirmation_names_the_current_revision_when_the_route_is_withdrawn() {
    let before = fake_table(&[("gpt-5.5", &["low"]), ("gone", &[])], &["read"]);
    let placement = resolve(
        &AgentsConfig::default(),
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &before,
        &request("openai-compatible:gpt-5.5"),
    )
    .unwrap();
    let withdrawn = fake_table(&[("gone", &[])], &["read"]);
    let reply = confirmation(&withdrawn, &placement);
    assert!(reply.is_refused());
    let ResolveReply::Refused { refusal } = reply else {
        unreachable!()
    };
    assert_eq!(refusal.cause, PlacementCause::OfferRevisionStale);
    assert!(
        !refusal
            .available
            .offered
            .iter()
            .any(|r| r.to_string() == "openai-compatible:gpt-5.5")
    );
}

#[test]
#[ignore = "release measurement: local spawn model selection baseline"]
fn local_spawn_model_selection_baseline() {
    use std::time::Instant;

    let coordinator = crate::server::spawn_model_selection::CoordinatorSpawnIdentity {
        model: Some("fake-model".into()),
        provider_key: Some("opencode-go".into()),
        route_api_method: Some("openai-compatible:opencode-go".into()),
        allow_account_failover: false,
        is_canary: false,
    };
    for _ in 0..1000 {
        std::hint::black_box(
            crate::server::spawn_model_selection::resolve_swarm_spawn_selection(
                Some("fake-model".to_string()),
                None,
                &coordinator,
            ),
        );
    }
    let started = Instant::now();
    let selection = crate::server::spawn_model_selection::resolve_swarm_spawn_selection(
        Some("fake-model".to_string()),
        None,
        &coordinator,
    );
    let elapsed = started.elapsed().as_nanos();
    std::hint::black_box(selection);
    println!("LOCAL_SELECTION_NS={elapsed}");
}

#[test]
fn executor_cap_without_a_declared_ladder_lowers_and_is_enforced() {
    let offer = RouteOffer::new(id(1), FAKE_METHOD, "gpt-5.5", Vec::new(), None)
        .unwrap()
        .with_effort_cap(Some("low".into()))
        .unwrap();
    let table = OfferTable::build(
        vec![offer],
        vec![
            ToolManifestEntry::new("read", &serde_json::json!({"type": "object"}), false).unwrap(),
        ],
    )
    .unwrap();
    let mut ask = request("openai-compatible:gpt-5.5");
    ask.effort = Some("high".into());
    let placement = resolve(
        &AgentsConfig::default(),
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &table,
        &ask,
    )
    .unwrap();
    assert_eq!(placement.effort.as_deref(), Some("low"));
    confirm_placement(&table, &placement).unwrap();
    let mut above = placement;
    above.effort = Some("high".into());
    let refusal = confirm_placement(&table, &above).unwrap_err();
    assert_eq!(refusal.cause, PlacementCause::EffortUnsupported);
    assert!(refusal.detail.contains("caps effort"), "{}", refusal.detail);
}

#[test]
fn an_invalid_allowlist_entry_fails_closed() {
    assert!(parse_allowlist(&["".to_string()]).is_err());
    assert!(parse_allowlist(&["not a route".to_string()]).is_err());
    let parsed = parse_allowlist(&["openai:gpt-5.5".to_string(), "claude".to_string()]).unwrap();
    assert_eq!(parsed.len(), 2);
}

#[test]
fn unspecified_effort_is_resolved_against_constraints() {
    let table = fake_table(&[("gpt-5.5", &[])], &["read"]);
    let ask = PlacementRequest {
        model: Some("openai-compatible:gpt-5.5".into()),
        ..PlacementRequest::default()
    };
    let mut agents = AgentsConfig::default();
    agents
        .swarm_effort_caps
        .insert("openai-compatible:gpt-5.5".into(), "minimal".into());
    let placement = resolve(
        &agents,
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &table,
        &ask,
    )
    .unwrap();
    assert_eq!(placement.effort.as_deref(), Some("minimal"));
    let grant = GrantConstraints {
        effort_cap: Some("minimal".into()),
        ..GrantConstraints::open()
    };
    let refusal = resolve(
        &AgentsConfig::default(),
        &OwnerPolicy::default(),
        &grant,
        &table,
        &ask,
    )
    .unwrap_err();
    assert_eq!(refusal.cause, PlacementCause::GrantEffortCap);
}

#[test]
fn an_empty_policy_effort_intersection_omits_the_route() {
    let route = ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: None,
        model: "gpt-5.5".into(),
        provider: "OpenCode Go".into(),
        api_method: "openai-compatible:opencode-go".into(),
        available: true,
        detail: String::new(),
        cheapness: None,
        usage: None,
        account: None,
        icon: None,
    };
    let host = HostPolicy {
        allowed_models: Vec::new(),
        tools_allowed: None,
        tools_disabled: Default::default(),
    };
    let mut agents = AgentsConfig::default();
    agents
        .swarm_pool
        .insert("opencode-go:gpt-5.5".into(), vec!["high".into()]);
    let offers = build_offers(std::slice::from_ref(&route), &host, &agents, [1; 32]).unwrap();
    assert_eq!(offers.len(), 1);
    assert_eq!(offers[0].efforts, vec!["high"]);
    agents
        .swarm_effort_caps
        .insert("opencode-go:gpt-5.5".into(), "low".into());
    let offers = build_offers(&[route], &host, &agents, [1; 32]).unwrap();
    assert!(
        offers.is_empty(),
        "empty policy intersection must omit the route"
    );
}

#[test]
fn confirmation_requires_effort_for_a_restricted_ladder() {
    let table = fake_table(&[("gpt-5.5", &["low", "medium"])], &["read"]);
    let placement = resolve(
        &AgentsConfig::default(),
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &table,
        &request("openai-compatible:gpt-5.5"),
    )
    .unwrap();
    let mut none = placement;
    none.effort = None;
    let refusal = confirm_placement(&table, &none).unwrap_err();
    assert_eq!(refusal.cause, PlacementCause::EffortUnsupported);
    assert!(
        refusal.detail.contains("requires an explicit level"),
        "{}",
        refusal.detail
    );
}

#[test]
fn pool_only_high_moves_the_default_low_up() {
    let table = fake_table(&[("gpt-5.5", &["high"])], &["read"]);
    let ask = PlacementRequest {
        model: Some("openai-compatible:gpt-5.5".into()),
        ..PlacementRequest::default()
    };
    let placement = resolve(
        &AgentsConfig::default(),
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &table,
        &ask,
    )
    .unwrap();
    assert_eq!(placement.effort.as_deref(), Some("high"));
    confirm_placement(&table, &placement).unwrap();
}

#[test]
fn runtime_provider_effort_caps_apply_to_compatible_profiles() {
    let route = ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: Some(vec!["low".into(), "medium".into(), "high".into()]),
        model: "gpt-5.5".into(),
        provider: "OpenCode Go".into(),
        api_method: "openai-compatible:opencode-go".into(),
        available: true,
        detail: String::new(),
        cheapness: None,
        usage: None,
        account: None,
        icon: None,
    };
    let host = HostPolicy {
        allowed_models: Vec::new(),
        tools_allowed: None,
        tools_disabled: Default::default(),
    };
    let mut agents = AgentsConfig::default();
    agents
        .swarm_effort_caps
        .insert("openrouter:gpt-5.5".into(), "low".into());
    let offers = build_offers(&[route], &host, &agents, [2; 32]).unwrap();
    assert_eq!(offers.len(), 1);
    assert_eq!(offers[0].efforts, vec!["low"]);
    assert_eq!(offers[0].effort_cap.as_deref(), Some("low"));
    let table = OfferTable::build(
        vec![
            RouteOffer::new(
                id(1),
                FAKE_METHOD,
                "gpt-5.5",
                vec!["low".into(), "high".into()],
                None,
            )
            .unwrap(),
        ],
        vec![
            ToolManifestEntry::new("read", &serde_json::json!({"type": "object"}), false).unwrap(),
        ],
    )
    .unwrap();
    let mut ask = request("openai-compatible:gpt-5.5");
    ask.effort = Some("high".into());
    let placement = resolve(
        &agents,
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &table,
        &ask,
    )
    .unwrap();
    assert_eq!(placement.effort.as_deref(), Some("low"));
}

#[test]
fn an_unusable_effort_candidate_does_not_hide_a_later_one() {
    let table = offers_table(
        &[
            ("openai-compatible:opencode-go", "gpt-5.5", &["high"]),
            ("openai-compatible:other", "gpt-5.5", &["low"]),
        ],
        &["read"],
    );
    let mut agents = AgentsConfig::default();
    agents
        .swarm_pool
        .insert("opencode-go:gpt-5.5".into(), vec!["low".into()]);
    let mut ask = request("gpt-5.5");
    ask.effort = Some("low".into());
    let placement = resolve(
        &agents,
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &table,
        &ask,
    )
    .unwrap();
    assert_eq!(placement.route.to_string(), "other:gpt-5.5");
    assert_eq!(placement.effort.as_deref(), Some("low"));
}

#[test]
fn an_unrankable_executor_cap_omits_the_route() {
    let route = ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: None,
        model: "gpt-5.5".into(),
        provider: "OpenCode Go".into(),
        api_method: "openai-compatible:opencode-go".into(),
        available: true,
        detail: String::new(),
        cheapness: None,
        usage: None,
        account: None,
        icon: None,
    };
    let host = HostPolicy {
        allowed_models: Vec::new(),
        tools_allowed: None,
        tools_disabled: Default::default(),
    };
    let mut agents = AgentsConfig::default();
    agents
        .swarm_effort_caps
        .insert("opencode-go:gpt-5.5".into(), "hgh".into());
    let offers = build_offers(&[route], &host, &agents, [3; 32]).unwrap();
    assert!(offers.is_empty());
}

#[test]
fn tool_selectors_cover_mcp_descendants() {
    let table = fake_table(
        &[("gpt-5.5", &["low"])],
        &["mcp__files__read", "mcp__files__write", "read"],
    );
    let owner = OwnerPolicy {
        tools_allowed: Some(vec!["mcp__files".into()]),
        tools_disabled: vec!["mcp__files__write".into()],
        ..OwnerPolicy::default()
    };
    let mut ask = request("openai-compatible:gpt-5.5");
    ask.required_tools = vec!["mcp__files__read".into()];
    ask.optional_tools = vec!["mcp__files__write".into()];
    let placement = resolve(
        &AgentsConfig::default(),
        &owner,
        &GrantConstraints::open(),
        &table,
        &ask,
    )
    .unwrap();
    assert_eq!(placement.tools, vec!["mcp__files__read"]);
    assert_eq!(placement.dropped_optional_tools, vec!["mcp__files__write"]);

    let grant = GrantConstraints {
        tools: Some(vec!["mcp".into()]),
        ..GrantConstraints::open()
    };
    ask.optional_tools = Vec::new();
    let placement = resolve(
        &AgentsConfig::default(),
        &OwnerPolicy::default(),
        &grant,
        &table,
        &ask,
    )
    .unwrap();
    assert!(placement.tools.contains(&"mcp__files__read".to_string()));

    let host = HostPolicy {
        allowed_models: Vec::new(),
        tools_allowed: Some(["mcp__files".to_string()].into_iter().collect()),
        tools_disabled: Default::default(),
    };
    assert!(host.allows_tool("mcp__files__read"));
    assert!(!host.allows_tool("mcp__other__read"));
}

#[test]
fn ancestor_grant_tool_selectors_intersect_by_coverage() {
    let first = jcode_session_types::SpawnGrant {
        tools: Some(vec!["mcp__files".into()]),
        ..Default::default()
    };
    let second = jcode_session_types::SpawnGrant {
        tools: Some(vec!["mcp__files__read".into()]),
        ..Default::default()
    };
    let combined = GrantConstraints::from_grants([&first, &second]).unwrap();
    assert_eq!(combined.tools, Some(vec!["mcp__files__read".to_string()]));
}

#[test]
fn an_invalid_requester_cap_is_not_overwritten_by_the_executor() {
    let table = OfferTable::build(
        vec![
            RouteOffer::new(id(1), FAKE_METHOD, "gpt-5.5", Vec::new(), None)
                .unwrap()
                .with_effort_cap(Some("high".into()))
                .unwrap(),
        ],
        vec![
            ToolManifestEntry::new("read", &serde_json::json!({"type": "object"}), false).unwrap(),
        ],
    )
    .unwrap();
    let mut agents = AgentsConfig::default();
    agents
        .swarm_effort_caps
        .insert("openai-compatible:gpt-5.5".into(), "hgh".into());
    let mut ask = request("openai-compatible:gpt-5.5");
    ask.effort = Some("high".into());
    let refusal = resolve(
        &agents,
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &table,
        &ask,
    )
    .unwrap_err();
    assert_eq!(refusal.cause, PlacementCause::EffortUnsupported);
    assert!(
        refusal.detail.contains("invalid requester effort cap"),
        "{}",
        refusal.detail
    );
}

#[test]
fn requester_and_executor_pools_are_intersected() {
    let table = fake_table(&[("gpt-5.5", &["high"])], &["read"]);
    let ask = PlacementRequest {
        model: Some("openai-compatible:gpt-5.5".into()),
        ..PlacementRequest::default()
    };
    let mut agents = AgentsConfig::default();
    agents
        .swarm_pool
        .insert("openai-compatible:gpt-5.5".into(), vec!["low".into()]);
    let refusal = resolve(
        &agents,
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &table,
        &ask,
    )
    .unwrap_err();
    assert_eq!(refusal.cause, PlacementCause::EffortUnsupported);
    assert!(
        refusal.detail.contains("both R's pool"),
        "{}",
        refusal.detail
    );
    let shared = fake_table(&[("gpt-5.5", &["low", "high"])], &["read"]);
    let placement = resolve(
        &agents,
        &OwnerPolicy::default(),
        &GrantConstraints::open(),
        &shared,
        &ask,
    )
    .unwrap();
    assert_eq!(placement.effort.as_deref(), Some("low"));
}
