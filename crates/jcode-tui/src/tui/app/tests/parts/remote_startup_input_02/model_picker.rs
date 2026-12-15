#[test]
fn test_model_picker_cursor_models_have_cursor_route() {
    let mut app = create_test_app();
    configure_test_remote_models_with_cursor(&mut app);

    app.open_model_picker();

    let picker = app
        .inline_interactive_state
        .as_ref()
        .expect("model picker should be open");

    let composer_entry = picker
        .entries
        .iter()
        .find(|m| m.name == "composer-2-fast")
        .expect("composer-2-fast should be in picker");

    assert!(
        composer_entry
            .options
            .iter()
            .any(|r| r.api_method == "cursor"),
        "composer-2-fast should have a cursor route, got: {:?}",
        composer_entry.options
    );
}

#[test]
fn test_model_picker_cursor_selection_prefixes_model() {
    let mut app = create_test_app();
    configure_test_remote_models_with_cursor(&mut app);

    app.open_model_picker();

    let picker = app
        .inline_interactive_state
        .as_ref()
        .expect("model picker should be open");

    let composer_idx = picker
        .entries
        .iter()
        .position(|m| m.name == "composer-2-fast")
        .expect("composer-2-fast should be in picker");

    let filtered_pos = picker
        .filtered
        .iter()
        .position(|&i| i == composer_idx)
        .expect("composer-2-fast should be in filtered list");

    app.inline_interactive_state.as_mut().unwrap().selected = filtered_pos;

    app.handle_key(KeyCode::Enter, KeyModifiers::empty())
        .unwrap();

    assert_eq!(
        app.pending_model_switch.as_deref(),
        Some("cursor:composer-2-fast")
    );
    assert!(app.inline_interactive_state.is_none());
}

#[test]
fn test_model_picker_bedrock_selection_prefixes_model() {
    let mut app = create_test_app();
    app.is_remote = true;
    app.remote_available_entries = vec!["amazon.nova-pro-v1:0".to_string()];
    app.remote_model_options = vec![crate::provider::ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: None,
        model: "amazon.nova-pro-v1:0".to_string(),
        provider: "AWS Bedrock".to_string(),
        api_method: "bedrock".to_string(),
        available: true,
        detail: String::new(),
        usage: None,
        cheapness: None,
        account: None,
        icon: None,
    }];

    app.open_model_picker();

    let picker = app
        .inline_interactive_state
        .as_ref()
        .expect("model picker should be open");
    let model_idx = picker
        .entries
        .iter()
        .position(|m| m.name == "amazon.nova-pro-v1:0")
        .expect("Bedrock model should be in picker");
    let filtered_pos = picker
        .filtered
        .iter()
        .position(|&i| i == model_idx)
        .expect("Bedrock model should be in filtered list");

    app.inline_interactive_state.as_mut().unwrap().selected = filtered_pos;
    app.handle_key(KeyCode::Enter, KeyModifiers::empty())
        .unwrap();

    assert_eq!(
        app.pending_model_switch.as_deref(),
        Some("bedrock:amazon.nova-pro-v1:0")
    );
    assert!(app.inline_interactive_state.is_none());
}

#[test]
fn test_model_picker_bedrock_arn_selection_prefixes_model() {
    let mut app = create_test_app();
    app.is_remote = true;
    let model = "arn:aws:bedrock:us-east-2:302154194530:inference-profile/us.deepseek.r1-v1:0";
    app.remote_available_entries = vec![model.to_string()];
    app.remote_model_options = vec![crate::provider::ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: None,
        model: model.to_string(),
        provider: "AWS Bedrock".to_string(),
        api_method: "bedrock".to_string(),
        available: true,
        detail: String::new(),
        usage: None,
        cheapness: None,
        account: None,
        icon: None,
    }];

    app.open_model_picker();

    let picker = app
        .inline_interactive_state
        .as_ref()
        .expect("model picker should be open");
    let model_idx = picker
        .entries
        .iter()
        .position(|m| m.name == model)
        .expect("Bedrock ARN should be in picker");
    let filtered_pos = picker
        .filtered
        .iter()
        .position(|&i| i == model_idx)
        .expect("Bedrock ARN should be in filtered list");

    app.inline_interactive_state.as_mut().unwrap().selected = filtered_pos;
    app.handle_key(KeyCode::Enter, KeyModifiers::empty())
        .unwrap();

    let expected = format!("bedrock:{model}");
    assert_eq!(app.pending_model_switch.as_deref(), Some(expected.as_str()));
    assert!(app.inline_interactive_state.is_none());
}

#[test]
fn test_remote_fallback_bedrock_arn_does_not_create_openrouter_route() {
    let mut app = create_test_app();
    app.is_remote = true;
    let model = "arn:aws:bedrock:us-east-2:302154194530:inference-profile/us.deepseek.r1-v1:0";
    app.remote_available_entries = vec![model.to_string()];
    app.remote_model_options.clear();

    let routes = app.build_remote_model_routes_fallback();

    assert!(routes.iter().any(|route| {
        route.model == model && route.api_method == "bedrock" && route.provider == "AWS Bedrock"
    }));
    assert!(
        !routes
            .iter()
            .any(|route| route.model == model && route.api_method == "openrouter")
    );
}

#[test]
fn test_remote_placeholder_only_openai_routes_are_replaced_with_real_routes() {
    // A poisoned persisted catalog can pin OpenAI models to placeholder
    // "remote-catalog" routes (provider "OpenAI", detail "refreshing route
    // details…"). Opening the picker must re-synthesize the model's real
    // routes (OpenAI OAuth/API key) instead of showing the placeholder as
    // the only option.
    with_temp_jcode_home(|| {
        crate::env::set_var("OPENAI_API_KEY", "sk-test-openai-key");
        crate::auth::AuthStatus::invalidate_cache();

        let model = "gpt-5.5";
        let mut app = create_test_app();
        app.is_remote = true;
        app.remote_provider_name = Some("OpenAI".to_string());
        app.remote_available_entries = vec![model.to_string()];
        app.remote_model_options = vec![crate::provider::ModelRoute {
            speed_options: Vec::new(),
            reasoning_efforts: None,
            model: model.to_string(),
            provider: "OpenAI".to_string(),
            api_method: "remote-catalog".to_string(),
            available: true,
            detail: "refreshing route details…".to_string(),
            usage: None,
            cheapness: None,
            account: None,
            icon: None,
        }];

        app.open_model_picker();

        crate::env::remove_var("OPENAI_API_KEY");
        crate::auth::AuthStatus::invalidate_cache();

        assert!(
            app.remote_model_options.iter().any(|route| {
                route.model == model
                    && crate::provider::ModelRouteApiMethod::parse(&route.api_method)
                        .is_openai_credential_route()
            }),
            "expected a real OpenAI credential route for {model}, got {:?}",
            app.remote_model_options
        );
    });
}

#[test]
fn test_remote_hydrated_catalog_restores_missing_direct_bedrock_route() {
    with_temp_jcode_home(|| {
        let previous_enable = jcode_env::var_os("JCODE_BEDROCK_ENABLE");
        crate::env::set_var("JCODE_BEDROCK_ENABLE", "1");
        crate::auth::AuthStatus::invalidate_cache();

        let model = "amazon.nova-pro-v1:0";
        let mut app = create_test_app();
        app.is_remote = true;
        app.remote_provider_name = Some("OpenAI".to_string());
        app.remote_available_entries = vec![model.to_string()];
        app.remote_model_options = vec![crate::provider::ModelRoute {
            speed_options: Vec::new(),
            reasoning_efforts: None,
            model: model.to_string(),
            provider: "OpenAI".to_string(),
            api_method: "remote-catalog".to_string(),
            available: true,
            detail: "compacted route snapshot".to_string(),
            usage: None,
            cheapness: None,
            account: None,
            icon: None,
        }];

        app.open_model_picker();

        match previous_enable {
            Some(value) => crate::env::set_var("JCODE_BEDROCK_ENABLE", value),
            None => crate::env::remove_var("JCODE_BEDROCK_ENABLE"),
        }
        crate::auth::AuthStatus::invalidate_cache();

        assert!(app.remote_model_options.iter().any(|route| {
            route.model == model
                && route.provider == "AWS Bedrock"
                && route.api_method == "bedrock"
                && route.available
        }));
        assert!(app.remote_model_options.iter().any(|route| {
            route.model == model
                && route.provider == "OpenAI"
                && route.api_method == "remote-catalog"
        }));
    });
}

#[test]
fn test_remote_current_fpt_live_model_uses_fpt_route_not_copilot_without_cache() {
    with_temp_jcode_home(|| {
        crate::env::set_var("FPT_API_KEY", "test-fpt-key");

        let mut app = create_test_app();
        app.is_remote = true;
        app.remote_provider_name = Some("FPT AI Marketplace".to_string());
        app.remote_available_entries = vec!["GLM-5.1".to_string()];
        app.remote_model_options.clear();

        let routes = app.build_remote_model_routes_fallback();

        assert!(
            routes.iter().any(|route| {
                route.model == "GLM-5.1"
                    && route.provider == "FPT AI Marketplace"
                    && route.api_method == "openai-compatible:fpt"
            }),
            "FPT current-provider live model should use FPT route, got {routes:?}"
        );
        assert!(
            !routes
                .iter()
                .any(|route| route.model == "GLM-5.1" && route.api_method == "copilot"),
            "FPT current-provider live model must not be guessed as Copilot: {routes:?}"
        );

        crate::env::remove_var("FPT_API_KEY");
    });
}

#[test]
fn test_remote_fallback_claude_model_gets_api_key_route_without_oauth() {
    // A newly released Claude model can reach the picker via the names-only
    // catalog fallback (oversized route frames are downgraded to model names).
    // With only ANTHROPIC_API_KEY configured, the fallback must synthesize a
    // claude-api route; previously it only ever emitted claude-oauth routes.
    with_temp_jcode_home(|| {
        crate::env::set_var("ANTHROPIC_API_KEY", "sk-ant-test-key");
        crate::auth::AuthStatus::invalidate_cache();

        let mut app = create_test_app();
        app.is_remote = true;
        app.remote_available_entries = vec!["claude-fable-5".to_string()];
        app.remote_model_options.clear();

        let routes = app.build_remote_model_routes_fallback();

        assert!(
            routes.iter().any(|route| {
                route.model == "claude-fable-5"
                    && route.provider == "Anthropic"
                    && route.api_method == "claude-api"
                    && route.available
            }),
            "claude model with only an API key should get a claude-api fallback route, got {routes:?}"
        );

        crate::env::remove_var("ANTHROPIC_API_KEY");
        crate::auth::AuthStatus::invalidate_cache();
    });
}

#[test]
fn test_remote_cached_oauth_only_claude_route_gains_api_key_route_in_picker() {
    struct AnthropicApiKeyGuard(Option<String>);

    impl Drop for AnthropicApiKeyGuard {
        fn drop(&mut self) {
            if let Some(value) = self.0.take() {
                crate::env::set_var("ANTHROPIC_API_KEY", value);
            } else {
                crate::env::remove_var("ANTHROPIC_API_KEY");
            }
            crate::auth::AuthStatus::invalidate_cache();
        }
    }

    // A stale persisted catalog can carry an OAuth-only route for a newly
    // released Claude model. When an Anthropic API key is configured, opening
    // the picker must add the claude-api route instead of trusting the stale
    // single-route cache forever.
    with_temp_jcode_home(|| {
        let _api_key_guard = AnthropicApiKeyGuard(jcode_env::var("ANTHROPIC_API_KEY").ok());
        crate::env::set_var("ANTHROPIC_API_KEY", "sk-ant-test-key");
        crate::auth::AuthStatus::invalidate_cache();

        let mut app = create_test_app();
        app.is_remote = true;
        app.remote_available_entries = vec!["claude-fable-5".to_string()];
        app.remote_model_options = vec![crate::provider::ModelRoute {
            speed_options: Vec::new(),
            reasoning_efforts: None,
            model: "claude-fable-5".to_string(),
            provider: "Anthropic".to_string(),
            api_method: "claude-oauth".to_string(),
            available: true,
            detail: String::new(),
            usage: None,
            cheapness: None,
            account: None,
            icon: None,
        }];

        app.open_model_picker();

        let picker = app
            .inline_interactive_state
            .as_ref()
            .expect("model picker should be open");
        let fable_entries = picker
            .entries
            .iter()
            .filter(|entry| {
                entry.name == "claude-fable-5" || entry.name.starts_with("claude-fable-5 (")
            })
            .collect::<Vec<_>>();
        assert!(!fable_entries.is_empty(), "fable should be in the picker");
        assert!(
            fable_entries.iter().any(|entry| entry
                .options
                .iter()
                .any(|option| option.api_method == "claude-api" && option.available)),
            "stale oauth-only cached route should be augmented with claude-api, got {:?}",
            fable_entries
        );
    });
}

#[test]
fn test_remote_jcode_subscription_catalog_is_not_augmented_with_local_auth_routes() {
    with_temp_jcode_home(|| {
        let previous_anthropic_key = jcode_env::var_os("ANTHROPIC_API_KEY");
        crate::env::set_var("ANTHROPIC_API_KEY", "sk-ant-test-key");
        crate::auth::AuthStatus::invalidate_cache();

        let mut app = create_test_app();
        app.is_remote = true;
        app.remote_provider_name =
            Some(crate::subscription_catalog::JCODE_PROVIDER_DISPLAY_NAME.to_string());
        app.remote_available_entries = vec![
            "claude-opus-4-8".to_string(),
            "gpt-5.5".to_string(),
            "gpt-5.6-sol".to_string(),
        ];
        app.remote_model_options = vec![crate::provider::ModelRoute {
            speed_options: Vec::new(),
            reasoning_efforts: None,
            model: "claude-opus-4-8".to_string(),
            provider: "Anthropic".to_string(),
            api_method: "claude-api".to_string(),
            available: true,
            detail: "stale cached route".to_string(),
            usage: None,
            cheapness: None,
            account: None,
            icon: None,
        }];

        app.open_model_picker();

        match previous_anthropic_key {
            Some(value) => crate::env::set_var("ANTHROPIC_API_KEY", value),
            None => crate::env::remove_var("ANTHROPIC_API_KEY"),
        }
        crate::auth::AuthStatus::invalidate_cache();

        assert!(
            app.remote_model_options.is_empty(),
            "do not replace the removed hosted catalog with local routes"
        );
    });
}

#[test]
fn test_remote_mixed_catalog_keeps_jcode_subscription_separate_from_other_providers() {
    // The route count asserted here depends on `AuthStatus::check_fast()`,
    // which reads real credentials from the environment. Without isolation the
    // test observes whatever auth state a concurrently running test happens to
    // have set, so it intermittently found extra provider routes (20 not 5).
    // `with_temp_jcode_home` takes the shared env lock and points auth at an
    // empty home, which is what the sibling subscription-catalog test already
    // does for exactly this reason.
    with_temp_jcode_home(|| {
        crate::auth::AuthStatus::invalidate_cache();
        clear_persisted_test_ui_state();
        crate::tui::ui::clear_test_render_state_for_tests();

        let mut app = create_test_app();
        app.is_remote = true;
        app.remote_provider_name = Some("Claude".to_string());
        app.remote_available_entries = vec![
            "claude-fable-5".to_string(),
            "claude-opus-4-8".to_string(),
            "gpt-5.5".to_string(),
            "gpt-5.6-sol".to_string(),
            "deepseek/deepseek-v4-pro".to_string(),
        ];
        app.remote_model_options = vec![
            crate::provider::ModelRoute {
                speed_options: Vec::new(),
                reasoning_efforts: None,
                model: "claude-fable-5".to_string(),
                provider: "Anthropic".to_string(),
                api_method: "claude-oauth".to_string(),
                available: true,
                detail: String::new(),
                usage: None,
                cheapness: None,
                account: None,
                icon: None,
            },
            crate::provider::ModelRoute {
                speed_options: Vec::new(),
                reasoning_efforts: None,
                model: "claude-opus-4-8".to_string(),
                provider: crate::subscription_catalog::JCODE_PROVIDER_DISPLAY_NAME.to_string(),
                api_method: crate::subscription_catalog::JCODE_ROUTE_API_METHOD.to_string(),
                available: true,
                detail: "managed subscription route".to_string(),
                usage: None,
                cheapness: None,
                account: None,
                icon: None,
            },
            crate::provider::ModelRoute {
                speed_options: Vec::new(),
                reasoning_efforts: None,
                model: "gpt-5.5".to_string(),
                provider: crate::subscription_catalog::JCODE_PROVIDER_DISPLAY_NAME.to_string(),
                api_method: crate::subscription_catalog::JCODE_ROUTE_API_METHOD.to_string(),
                available: true,
                detail: "managed subscription route".to_string(),
                usage: None,
                cheapness: None,
                account: None,
                icon: None,
            },
            crate::provider::ModelRoute {
                speed_options: Vec::new(),
                reasoning_efforts: None,
                model: "gpt-5.6-sol".to_string(),
                provider: crate::subscription_catalog::JCODE_PROVIDER_DISPLAY_NAME.to_string(),
                api_method: crate::subscription_catalog::JCODE_ROUTE_API_METHOD.to_string(),
                available: true,
                detail: "managed subscription route".to_string(),
                usage: None,
                cheapness: None,
                account: None,
                icon: None,
            },
            crate::provider::ModelRoute {
                speed_options: Vec::new(),
                reasoning_efforts: None,
                model: "deepseek/deepseek-v4-pro".to_string(),
                provider: "auto".to_string(),
                api_method: "openrouter".to_string(),
                available: true,
                detail: String::new(),
                usage: None,
                cheapness: None,
                account: None,
                icon: None,
            },
        ];

        app.open_model_picker();

        assert_eq!(app.remote_model_options.len(), 5);
        let jcode_routes = app
            .remote_model_options
            .iter()
            .filter(|route| {
                route.provider == crate::subscription_catalog::JCODE_PROVIDER_DISPLAY_NAME
                    && route.api_method == crate::subscription_catalog::JCODE_ROUTE_API_METHOD
            })
            .collect::<Vec<_>>();
        assert_eq!(jcode_routes.len(), 3);
        assert_eq!(
            jcode_routes
                .iter()
                .map(|route| route.model.as_str())
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from(["claude-opus-4-8", "gpt-5.5", "gpt-5.6-sol",])
        );
        assert!(app.remote_model_options.iter().any(|route| {
            route.model == "claude-fable-5"
                && route.provider == "Anthropic"
                && route.api_method == "claude-oauth"
        }));
        assert!(app.remote_model_options.iter().any(|route| {
            route.model == "deepseek/deepseek-v4-pro"
                && route.provider == "auto"
                && route.api_method == "openrouter"
        }));
        assert!(app.remote_model_options.iter().all(|route| {
            route.provider != crate::subscription_catalog::JCODE_PROVIDER_DISPLAY_NAME
                || matches!(
                    route.model.as_str(),
                    "claude-opus-4-8" | "gpt-5.5" | "gpt-5.6-sol"
                )
        }));
    });
}

#[test]
fn test_remote_hydrated_catalog_adds_entitled_jcode_subscription_routes() {
    with_temp_jcode_home(|| {
        let previous_key = jcode_env::var_os(crate::subscription_catalog::JCODE_API_KEY_ENV);
        let previous_tier = jcode_env::var_os(crate::subscription_catalog::JCODE_TIER_ENV);
        crate::env::set_var(
            crate::subscription_catalog::JCODE_API_KEY_ENV,
            "jcode_test_subscription_key",
        );
        crate::env::set_var(crate::subscription_catalog::JCODE_TIER_ENV, "plus");

        let mut app = create_test_app();
        app.is_remote = true;
        app.remote_provider_name = Some("OpenAI".to_string());
        app.remote_available_entries = vec![
            "claude-fable-5".to_string(),
            "claude-opus-4-8".to_string(),
            "gpt-5.5".to_string(),
            "gpt-5.6-sol".to_string(),
            "deepseek/deepseek-v4-pro".to_string(),
        ];
        app.remote_model_options = vec![
            crate::provider::ModelRoute {
                speed_options: Vec::new(),
                reasoning_efforts: None,
                model: "claude-opus-4-8".to_string(),
                provider: "Anthropic".to_string(),
                api_method: "claude-api".to_string(),
                available: true,
                detail: String::new(),
                usage: None,
                cheapness: None,
                account: None,
                icon: None,
            },
            crate::provider::ModelRoute {
                speed_options: Vec::new(),
                reasoning_efforts: None,
                model: "gpt-5.5".to_string(),
                provider: "OpenAI".to_string(),
                api_method: "openai-oauth".to_string(),
                available: true,
                detail: String::new(),
                usage: None,
                cheapness: None,
                account: None,
                icon: None,
            },
            crate::provider::ModelRoute {
                speed_options: Vec::new(),
                reasoning_efforts: None,
                model: "gpt-5.6-sol".to_string(),
                provider: "OpenAI".to_string(),
                api_method: "openai-oauth".to_string(),
                available: true,
                detail: String::new(),
                usage: None,
                cheapness: None,
                account: None,
                icon: None,
            },
            crate::provider::ModelRoute {
                speed_options: Vec::new(),
                reasoning_efforts: None,
                model: "deepseek/deepseek-v4-pro".to_string(),
                provider: "auto".to_string(),
                api_method: "openrouter".to_string(),
                available: true,
                detail: String::new(),
                usage: None,
                cheapness: None,
                account: None,
                icon: None,
            },
        ];

        app.open_model_picker();

        match previous_key {
            Some(value) => {
                crate::env::set_var(crate::subscription_catalog::JCODE_API_KEY_ENV, value)
            }
            None => crate::env::remove_var(crate::subscription_catalog::JCODE_API_KEY_ENV),
        }
        match previous_tier {
            Some(value) => crate::env::set_var(crate::subscription_catalog::JCODE_TIER_ENV, value),
            None => crate::env::remove_var(crate::subscription_catalog::JCODE_TIER_ENV),
        }

        let jcode_routes = app
            .remote_model_options
            .iter()
            .filter(|route| {
                route.provider == crate::subscription_catalog::JCODE_PROVIDER_DISPLAY_NAME
                    && route.api_method == crate::subscription_catalog::JCODE_ROUTE_API_METHOD
            })
            .collect::<Vec<_>>();
        let expected = crate::subscription_catalog::curated_models()
            .iter()
            .filter(|model| crate::subscription_catalog::JcodeTier::Plus.allows(model.min_tier))
            .map(|model| model.id)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(jcode_routes.len(), expected.len());
        assert_eq!(
            jcode_routes
                .iter()
                .map(|route| route.model.as_str())
                .collect::<std::collections::BTreeSet<_>>(),
            expected
        );
        assert!(app.remote_model_options.iter().any(|route| {
            route.model == "claude-opus-4-8"
                && route.provider == "Anthropic"
                && route.api_method == "claude-api"
        }));
        assert!(app.remote_model_options.iter().any(|route| {
            route.model == "deepseek/deepseek-v4-pro"
                && route.provider == "auto"
                && route.api_method == "openrouter"
        }));
        assert!(app.remote_model_options.iter().all(|route| {
            route.provider != crate::subscription_catalog::JCODE_PROVIDER_DISPLAY_NAME
                || crate::subscription_catalog::find_curated_model(&route.model).is_some_and(
                    |model| crate::subscription_catalog::JcodeTier::Plus.allows(model.min_tier),
                )
        }));
    });
}

#[test]
fn test_remote_non_jcode_catalog_repairs_poisoned_all_jcode_routes() {
    with_temp_jcode_home(|| {
        let previous_tier = jcode_env::var_os(crate::subscription_catalog::JCODE_TIER_ENV);
        crate::env::set_var(crate::subscription_catalog::JCODE_TIER_ENV, "plus");

        let mut app = create_test_app();
        app.is_remote = true;
        app.remote_provider_name = Some("OpenAI".to_string());
        app.remote_available_entries = vec![
            "claude-haiku-5-5".to_string(),
            "claude-opus-5-5".to_string(),
            "claude-sonnet-5-5".to_string(),
            "gpt-6.1-sol".to_string(),
            "deepseek/deepseek-v4-pro".to_string(),
            "deepseek/deepseek-v4-flash".to_string(),
        ];
        app.remote_model_options = app
            .remote_available_entries
            .iter()
            .map(|model| crate::provider::ModelRoute {
                speed_options: Vec::new(),
                reasoning_efforts: None,
                model: model.clone(),
                provider: crate::subscription_catalog::JCODE_PROVIDER_DISPLAY_NAME.to_string(),
                api_method: crate::subscription_catalog::JCODE_ROUTE_API_METHOD.to_string(),
                available: true,
                detail: "poisoned version 1 cache".to_string(),
                usage: None,
                cheapness: None,
                account: None,
                icon: None,
            })
            .collect();

        app.open_model_picker();

        match previous_tier {
            Some(value) => crate::env::set_var(crate::subscription_catalog::JCODE_TIER_ENV, value),
            None => crate::env::remove_var(crate::subscription_catalog::JCODE_TIER_ENV),
        }

        assert!(app.remote_model_options.iter().any(|route| {
            route.model == "deepseek/deepseek-v4-flash" && route.api_method == "openrouter"
        }));
        assert!(app.remote_model_options.iter().all(|route| {
            route.model != "deepseek/deepseek-v4-pro"
                && route.provider != crate::subscription_catalog::JCODE_PROVIDER_DISPLAY_NAME
                && route.api_method != crate::subscription_catalog::JCODE_ROUTE_API_METHOD
        }));
    });
}

#[test]
fn test_model_picker_ctrl_b_bedrock_selection_saves_bedrock_default() {
    with_temp_jcode_home(|| {
        let mut app = create_test_app();
        app.is_remote = true;
        app.remote_available_entries = vec!["amazon.nova-pro-v1:0".to_string()];
        app.remote_model_options = vec![crate::provider::ModelRoute {
            speed_options: Vec::new(),
            reasoning_efforts: None,
            model: "amazon.nova-pro-v1:0".to_string(),
            provider: "AWS Bedrock".to_string(),
            api_method: "bedrock".to_string(),
            available: true,
            detail: String::new(),
            usage: None,
            cheapness: None,
            account: None,
            icon: None,
        }];

        app.open_model_picker();

        let picker = app
            .inline_interactive_state
            .as_ref()
            .expect("model picker should be open");
        let model_idx = picker
            .entries
            .iter()
            .position(|m| m.name == "amazon.nova-pro-v1:0")
            .expect("Bedrock model should be in picker");
        let filtered_pos = picker
            .filtered
            .iter()
            .position(|&i| i == model_idx)
            .expect("Bedrock model should be in filtered list");
        app.inline_interactive_state.as_mut().unwrap().selected = filtered_pos;

        // Ctrl+O replaced Ctrl+B so the picker no longer steals tmux's prefix.
        app.handle_key(KeyCode::Char('o'), KeyModifiers::CONTROL)
            .unwrap();

        let cfg = crate::config::Config::load();
        assert_eq!(
            cfg.provider.default_model.as_deref(),
            Some("bedrock:amazon.nova-pro-v1:0")
        );
        assert_eq!(cfg.provider.default_provider.as_deref(), Some("bedrock"));
    });
}

/// Regression for issue #427: the picker's second step must stage the chosen
/// reasoning level alongside the pending model switch. Previously only the
/// model spec was staged, so the server kept its configured default effort
/// (low) and the session silently ran at low effort.
#[test]
fn test_model_picker_effort_variant_selection_stages_effort_in_remote_mode() {
    let mut app = create_test_app();
    configure_test_remote_models_with_openai_recommendations(&mut app);

    app.open_model_picker();
    select_picker_entry(&mut app, |entry| entry.name == "gpt-5.5");

    // Step one opens the level list instead of switching.
    app.handle_key(KeyCode::Enter, KeyModifiers::empty())
        .unwrap();
    assert!(
        app.pending_model_switch.is_none(),
        "the level is chosen before the switch is staged"
    );
    select_picker_entry(&mut app, |row| row.effort.as_deref() == Some("high"));

    app.handle_key(KeyCode::Enter, KeyModifiers::empty())
        .unwrap();

    assert!(
        app.inline_interactive_state.is_none(),
        "picker should close"
    );
    assert!(
        app.pending_route_selection.is_some(),
        "model switch should be staged for the remote dispatcher"
    );
    assert_eq!(
        app.pending_reasoning_effort.as_deref(),
        Some("high"),
        "the picked effort must be staged so it reaches the server (issue #427)"
    );
}

/// Each route's level list follows its own runtime vocabulary: native OpenAI
/// offers `max`, OpenRouter aliases it to `xhigh` and must not advertise it.
#[test]
fn test_model_picker_effort_variants_follow_each_route_vocabulary() {
    let mut app = create_test_app();
    configure_test_remote_models_with_openai_recommendations(&mut app);
    app.remote_model_options.push(crate::provider::ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: None,
        model: "gpt-5.5".to_string(),
        provider: "OpenRouter".to_string(),
        api_method: "openrouter".to_string(),
        available: true,
        detail: String::new(),
        usage: None,
        cheapness: None,
        account: None,
        icon: None,
    });

    for (api_method, expected, forbidden) in [
        ("openai-oauth", &["max", "minimal"][..], &[][..]),
        ("openrouter", &["xhigh", "minimal"][..], &["max"][..]),
    ] {
        app.open_model_picker();
        select_picker_entry(&mut app, |entry| {
            entry.name == "gpt-5.5"
                && entry
                    .active_option()
                    .is_some_and(|route| route.api_method == api_method)
        });
        app.handle_key(KeyCode::Enter, KeyModifiers::empty())
            .unwrap();
        let levels: Vec<String> = app
            .inline_interactive_state
            .as_ref()
            .expect("effort step")
            .entries
            .iter()
            .filter_map(|row| row.effort.clone())
            .collect();
        for level in expected {
            assert!(
                levels.iter().any(|candidate| candidate == level),
                "{api_method} should offer {level}: {levels:?}"
            );
        }
        for level in forbidden {
            assert!(
                !levels.iter().any(|candidate| candidate == level),
                "{api_method} must not advertise {level}: {levels:?}"
            );
        }
        app.inline_interactive_state = None;
    }
}

/// A route whose runtime cannot apply a reasoning effort (Copilot) switches in
/// one step and must not touch the server's effort.
#[test]
fn test_model_picker_plain_selection_stages_no_effort_in_remote_mode() {
    let mut app = create_test_app();
    configure_test_remote_models_with_openai_recommendations(&mut app);
    // A Copilot-backed route cannot apply per-request reasoning effort, so it
    // must render as a plain row (issue #458 route gating).
    app.remote_model_options.push(crate::provider::ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: None,
        model: "claude-opus-4-8".to_string(),
        provider: "Copilot".to_string(),
        api_method: "copilot".to_string(),
        available: true,
        detail: String::new(),
        usage: None,
        cheapness: None,
        account: None,
        icon: None,
    });

    app.open_model_picker();
    select_picker_entry(&mut app, |entry| {
        entry.name == "claude-opus-4-8"
            && entry.effort.is_none()
            && entry
                .active_option()
                .is_some_and(|route| route.api_method == "copilot")
    });

    app.handle_key(KeyCode::Enter, KeyModifiers::empty())
        .unwrap();

    assert!(
        app.inline_interactive_state.is_none(),
        "picker should close"
    );
    assert!(
        app.pending_reasoning_effort.is_none(),
        "plain rows must not override the server's effort"
    );
}

/// Point the picker at the first row matching `matches`, as a user would after
/// arrowing down to it.
fn select_picker_entry(app: &mut App, matches: impl Fn(&crate::tui::PickerEntry) -> bool) {
    let picker = app
        .inline_interactive_state
        .as_ref()
        .expect("picker should be open");
    let index = picker.entries.iter().position(matches).unwrap_or_else(|| {
        panic!(
            "no row matched in {:?}",
            picker
                .entries
                .iter()
                .map(|entry| (entry.name.clone(), entry.effort.clone()))
                .collect::<Vec<_>>()
        )
    });
    let filtered = picker
        .filtered
        .iter()
        .position(|&i| i == index)
        .expect("row should be in the filtered list");
    app.inline_interactive_state.as_mut().unwrap().selected = filtered;
}

#[test]
fn test_model_switch_notice_omits_placeholder_route_details() {
    // Selecting a model whose chosen row is a placeholder ("remote-catalog")
    // must not advertise a bogus provider/method or the "refreshing route
    // details…" text; those describe a catalog still being refreshed.
    with_temp_jcode_home(|| {
        let model = "placeholder-only-model";
        let mut app = create_test_app();
        app.is_remote = true;
        app.remote_provider_name = Some("Some Server".to_string());
        app.remote_provider_model = Some("other-model".to_string());
        app.remote_available_entries = vec![model.to_string()];
        app.remote_model_options = vec![crate::provider::ModelRoute {
            speed_options: Vec::new(),
            reasoning_efforts: None,
            model: model.to_string(),
            provider: "Some Server".to_string(),
            api_method: "remote-catalog".to_string(),
            available: true,
            detail: "refreshing route details…".to_string(),
            usage: None,
            cheapness: None,
            account: None,
            icon: None,
        }];

        app.open_model_picker();
        // Placeholder-only entries also get real routes synthesized, so locate
        // the entry/option pair that is still the placeholder and pick it.
        let (entry_idx, option_idx) = {
            let picker = app
                .inline_interactive_state
                .as_ref()
                .expect("model picker should be open");
            picker
                .entries
                .iter()
                .enumerate()
                .find_map(|(entry_idx, entry)| {
                    entry
                        .options
                        .iter()
                        .position(|route| route.api_method == "remote-catalog")
                        .map(|option_idx| (entry_idx, option_idx))
                })
                .expect("a placeholder route option should be present")
        };
        let filtered_pos = app
            .inline_interactive_state
            .as_ref()
            .unwrap()
            .filtered
            .iter()
            .position(|&i| i == entry_idx)
            .expect("placeholder entry should be in the filtered list");
        {
            let picker = app.inline_interactive_state.as_mut().unwrap();
            picker.selected = filtered_pos;
            picker.entries[entry_idx].selected_option = option_idx;
        }

        app.handle_key(KeyCode::Enter, KeyModifiers::empty())
            .unwrap();

        let notice = app
            .status_notice
            .as_ref()
            .map(|(text, _)| text.clone())
            .expect("a model switch notice should be set");
        assert!(!notice.contains("remote-catalog"), "got {notice}");
        assert!(!notice.contains("refreshing route details"), "got {notice}");
        assert!(notice.starts_with("Model → "), "got {notice}");
        assert!(!notice.contains(" via "), "got {notice}");
    });
}
