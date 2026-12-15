use super::*;

#[test]
fn worker_route_must_match_an_allowlist_entry_on_its_provider() {
    let allowed = [
        "opencode-go:deepseek-v4.1-flash".to_string(),
        "openai:gpt-6.2-sol".to_string(),
    ];
    assert!(worker_route_allowed(
        &allowed,
        "opencode-go",
        "deepseek-v4.1-flash"
    ));
    assert!(worker_route_allowed(
        &allowed,
        "openai-oauth",
        "gpt-6.2-sol"
    ));
    assert!(worker_route_allowed(
        &allowed,
        "openai",
        "gpt-6.2-sol@openai-otter"
    ));
    // The account router moved a worker here: never allowed.
    assert!(!worker_route_allowed(
        &allowed,
        "claude-oauth",
        "claude-fable-5-2"
    ));
    // Same model id on another provider is a different route.
    assert!(!worker_route_allowed(&allowed, "openrouter", "gpt-6.2-sol"));
    assert!(!worker_route_allowed(&allowed, "openaix", "gpt-6.2-sol"));
    // A legacy worker with no recorded provider is judged by model alone.
    assert!(worker_route_allowed(&allowed, "", "gpt-6.2-sol"));
    assert!(!worker_route_allowed(&allowed, "", "claude-fable-5-2"));
    assert!(worker_route_allowed(
        &[],
        "claude-oauth",
        "claude-fable-5-2"
    ));
}
#[test]
fn pool_effort_moves_to_the_nearest_allowed_level() {
    let pool = |levels: &[&str]| levels.iter().map(|l| l.to_string()).collect::<Vec<_>>();
    let all = ["low", "medium", "high", "xhigh", "max"];
    let sonnet = pool(&["high", "xhigh"]);
    assert_eq!(
        pool_effort(&sonnet, "low", &all, None).as_deref(),
        Some("high")
    );
    assert_eq!(
        pool_effort(&sonnet, "xhigh", &all, None).as_deref(),
        Some("xhigh")
    );
    assert_eq!(
        pool_effort(&sonnet, "max", &all, None).as_deref(),
        Some("xhigh")
    );
    let opus = pool(&["medium", "high", "xhigh"]);
    assert_eq!(
        pool_effort(&opus, "max", &all, None).as_deref(),
        Some("xhigh")
    );
    assert_eq!(
        pool_effort(&opus, "low", &all, None).as_deref(),
        Some("medium")
    );
    // A level the model cannot serve is skipped.
    assert_eq!(
        pool_effort(&sonnet, "low", &["low", "medium", "high"], None).as_deref(),
        Some("high")
    );
    assert_eq!(
        pool_effort(&pool(&["xhigh"]), "low", &["low", "high"], None),
        None
    );
}

#[test]
fn pool_applies_per_route_and_overrides_requested_effort() {
    let mut agents = crate::config::AgentsConfig::default();
    agents.swarm_pool.insert(
        "claude:claude-sonnet-5-5".into(),
        vec!["high".into(), "xhigh".into()],
    );
    agents
        .swarm_pool
        .insert("opencode-go:deepseek-v4.1-flash".into(), Vec::new());
    let levels = ["low", "medium", "high", "xhigh", "max"];
    let resolve = |key: &str, model: &str, request: &str| {
        capped_worker_effort(&agents, Some(key), "Claude", model, request, &levels).unwrap()
    };
    assert_eq!(resolve("claude-oauth", "claude-sonnet-5-5", "low"), "high");
    assert_eq!(resolve("claude", "claude-sonnet-5-5", "max"), "xhigh");
    // Empty list: every level allowed.
    assert_eq!(resolve("opencode-go", "deepseek-v4.1-flash", "low"), "low");
    // Not in the pool: untouched here (the route guard refuses it).
    assert_eq!(resolve("claude", "claude-opus-5-5", "low"), "low");
    agents.apply_swarm_pool();
    assert!(agents.worker_may_use_model("claude:claude-sonnet-5-5"));
    assert!(!agents.worker_may_use_model("claude:claude-fable-5-2"));
    assert!(
        agents
            .validate_swarm_model_request(Some("claude:claude-sonnet-5-5"))
            .is_ok()
    );

    // The exact inline-table form written to the user's config.toml.
    let parsed: crate::config::Config = toml::from_str(
        "[agents]\nswarm_pool = { \"claude:claude-opus-5-5\" = [\"medium\", \"high\", \"xhigh\"], \"openai:gpt-6-luna\" = [\"high\", \"xhigh\"] }\n",
    )
    .unwrap();
    let opus = parsed
        .agents
        .swarm_pool_efforts("claude-oauth", "claude-opus-5-5")
        .unwrap();
    assert_eq!(opus, ["medium", "high", "xhigh"]);
}

#[test]
fn model_caps_choose_supported_rung_and_leave_other_routes_unrestricted() {
    let mut agents = crate::config::AgentsConfig::default();
    agents
        .swarm_effort_caps
        .insert("openai:gpt-6.1-sol".into(), "xhigh".into());
    agents
        .swarm_effort_caps
        .insert("openai:gpt-6.3-astra".into(), "xhigh".into());
    let levels = ["low", "medium", "high", "xhigh", "max"];
    let resolve = |provider, model, request, available: &[&str]| {
        capped_worker_effort(&agents, Some(provider), provider, model, request, available).unwrap()
    };
    assert_eq!(resolve("openai", "gpt-6.1-sol", "max", &levels), "xhigh");
    assert_eq!(
        resolve("openai", "gpt-6.1-sol@account", "max", &levels),
        "xhigh"
    );
    assert_eq!(resolve("openai", "gpt-6.1-sol", "high", &levels), "high");
    assert_eq!(
        resolve("openai", "gpt-6.1-sol", "max", &["low", "high", "max"]),
        "high"
    );
    assert_eq!(resolve("openrouter", "gpt-6.1-sol", "max", &levels), "max");
    assert_eq!(resolve("openai", "other", "max", &levels), "max");
    let astra = jcode_provider_core::reasoning::openai_model_efforts("gpt-6.3-astra", None);
    assert_eq!(
        resolve("openai", "gpt-6.3-astra", "persistent", &astra),
        "xhigh"
    );
    assert_eq!(resolve("openai", "gpt-6.3-astra", "high", &astra), "high");
}
