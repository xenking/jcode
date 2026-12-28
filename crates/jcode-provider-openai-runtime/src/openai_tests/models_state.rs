#[test]
fn test_openai_supports_codex_models() {
    let _guard = jcode_base::storage::lock_test_env();
    let home = tempfile::TempDir::new().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _model = EnvVarGuard::remove("JCODE_OPENAI_MODEL");

    let creds = CodexCredentials {
        access_token: "catalog-codex-models-test".to_string(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    };

    let provider = OpenAIProvider::new(creds);
    // Model validation uses the loaded credential's catalog, not the active
    // account's generic slot. Seed exactly that scope under an isolated home.
    jcode_base::provider::populate_account_models_for_scope(
        &provider.catalog_scope(),
        vec![
            "gpt-5.6-sol".to_string(),
            "gpt-5.1-codex".to_string(),
            "gpt-5.1-codex-mini".to_string(),
            "gpt-5.2-codex".to_string(),
        ],
    );
    assert!(provider.available_models().contains(&"gpt-5.2-codex"));
    assert!(provider.available_models().contains(&"gpt-5.1-codex-mini"));
    assert!(provider.available_models().contains(&"gpt-5.6-sol"));

    provider.set_model("gpt-5.6-sol").unwrap();
    assert_eq!(provider.model(), "gpt-5.6-sol");

    provider.set_model("gpt-5.1-codex").unwrap();
    assert_eq!(provider.model(), "gpt-5.1-codex");

    provider.set_model("gpt-5.1-codex-mini").unwrap();
    assert_eq!(provider.model(), "gpt-5.1-codex-mini");
}

#[test]
fn test_openai_switching_models_include_dynamic_catalog_entries() {
    let _guard = jcode_base::storage::lock_test_env();
    let dynamic_model = "gpt-5.9-switching-test";
    jcode_base::auth::codex::set_active_account_override(Some("switching-test".to_string()));

    let provider = OpenAIProvider::new(CodexCredentials {
        access_token: "test".to_string(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    });
    // The catalog is scoped to the credential the runtime holds.
    jcode_base::provider::populate_account_models_for_scope(
        &provider.catalog_scope(),
        vec!["gpt-5.4".to_string(), dynamic_model.to_string()],
    );

    let models = provider.available_models_for_switching();
    assert!(models.contains(&"gpt-5.4".to_string()));
    assert!(models.contains(&dynamic_model.to_string()));

    jcode_base::auth::codex::set_active_account_override(None);
}

#[test]
fn test_openai_scoped_future_model_is_available_for_switching_and_display() {
    let _guard = jcode_base::storage::lock_test_env();
    let home = tempfile::TempDir::new().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _model = EnvVarGuard::remove("JCODE_OPENAI_MODEL");
    let future_model = "gpt-99.7-future";

    let provider = OpenAIProvider::new(CodexCredentials {
        access_token: "scoped-future-model-route-test".to_string(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    });
    // Populate only the held credential's catalog: a future release must not
    // need an entry in the compiled fallback list to reach either picker API.
    jcode_base::provider::populate_account_models_for_scope(
        &provider.catalog_scope(),
        vec![future_model.to_string()],
    );

    let switching = provider.available_models_for_switching();
    let display = provider.available_models_display();
    assert!(
        switching.iter().any(|model| model == future_model)
            && display.iter().any(|model| model == future_model),
        "scoped future model must reach switching and display: switching={switching:?}, display={display:?}"
    );
    provider.set_model(future_model).unwrap();
    assert_eq!(provider.model(), future_model);
}

#[test]
fn test_chatgpt_web_model_bypasses_live_api_catalog() {
    let _guard = jcode_base::storage::lock_test_env();
    let home = tempfile::TempDir::new().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _model = EnvVarGuard::set("JCODE_OPENAI_MODEL", CHATGPT_WEB_MODEL);

    let provider = OpenAIProvider::new(CodexCredentials {
        access_token: "catalog-web-model-test".to_string(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    });

    jcode_base::provider::populate_account_models_for_scope(
        &provider.catalog_scope(),
        vec!["gpt-5.6-sol".to_string()],
    );
    assert_eq!(provider.model(), CHATGPT_WEB_MODEL);
    assert_eq!(provider.transport().as_deref(), Some("browser"));
    assert!(
        provider
            .available_models_for_switching()
            .contains(&CHATGPT_WEB_MODEL.to_string())
    );
    provider.set_model("gpt-5.6-sol").unwrap();
    provider.set_model(CHATGPT_WEB_MODEL).unwrap();
    assert_eq!(provider.model(), CHATGPT_WEB_MODEL);
}

#[test]
fn test_chatgpt_browser_only_runtime_rejects_api_models_and_uses_local_compaction() {
    let _guard = jcode_base::storage::lock_test_env();
    let provider = OpenAIProvider::new_browser_only();

    assert_eq!(provider.model(), CHATGPT_WEB_MODEL);
    assert_eq!(provider.available_models(), vec![CHATGPT_WEB_MODEL]);
    assert_eq!(
        provider.available_models_for_switching(),
        vec![CHATGPT_WEB_MODEL.to_string()]
    );
    assert!(provider.supports_compaction());
    assert!(provider.uses_jcode_compaction());
    assert_eq!(provider.available_transports(), vec!["browser"]);
    provider.set_transport("browser").unwrap();
    assert!(provider.set_transport("auto").is_err());
    let err = provider
        .set_model("gpt-5.6-sol")
        .expect_err("browser-only runtime must not expose API models");
    assert!(err.to_string().contains("OpenAI API credentials"));
}

#[test]
fn test_chatgpt_web_model_environment_override_is_trimmed() {
    let _guard = jcode_base::storage::lock_test_env();
    let _model = EnvVarGuard::set("JCODE_OPENAI_MODEL", "  gpt-5.6-pro[web]  ");
    let provider = OpenAIProvider::new(CodexCredentials {
        access_token: "test".to_string(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    });
    assert_eq!(provider.model(), CHATGPT_WEB_MODEL);
}

#[test]
fn test_summarize_ws_input_counts_tool_outputs() {
    let items = vec![
        serde_json::json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "hello"}]
        }),
        serde_json::json!({
            "type": "function_call",
            "call_id": "call_1",
            "name": "bash",
            "arguments": "{}"
        }),
        serde_json::json!({
            "type": "function_call_output",
            "call_id": "call_1",
            "output": "ok"
        }),
        serde_json::json!({"type": "unknown"}),
    ];

    assert_eq!(
        summarize_ws_input(&items),
        WsInputStats {
            total_items: 4,
            message_items: 1,
            function_call_items: 1,
            function_call_output_items: 1,
            other_items: 1,
        }
    );
}

#[test]
fn test_persistent_ws_idle_policy_thresholds() {
    assert!(!persistent_ws_idle_needs_healthcheck(Duration::from_secs(
        5
    )));
    assert!(persistent_ws_idle_needs_healthcheck(Duration::from_secs(
        WEBSOCKET_PERSISTENT_HEALTHCHECK_IDLE_SECS
    )));

    // Explicit idle-reconnect window: reuse below threshold, reconnect at/above it.
    assert!(!idle_requires_reconnect_with(
        Some(600),
        Duration::from_secs(599)
    ));
    assert!(idle_requires_reconnect_with(
        Some(600),
        Duration::from_secs(600)
    ));

    assert!(!idle_requires_reconnect_with(
        None,
        Duration::from_secs(u32::MAX as u64)
    ));
}

#[tokio::test]
async fn persistent_ws_long_tool_wait_with_recent_ping_stays_healthy() {
    let (mut state, server) = test_persistent_ws_state().await;
    state.last_activity_at = Instant::now();
    state.last_response_completed_at = Instant::now() - Duration::from_secs(680);

    let outcome = ensure_persistent_ws_is_healthy(&mut state, false)
        .await
        .expect("idle policy should not require websocket I/O");
    assert!(matches!(outcome, PersistentWsHealth::Healthy));
    server.abort();
}

#[tokio::test]
async fn persistent_ws_background_keepalive_survives_long_tool_wait() {
    let (mut state, server, ping_notify, pong_notify) =
        test_persistent_ws_state_with_ping_notify().await;
    state.last_activity_at =
        Instant::now() - Duration::from_secs(WEBSOCKET_PERSISTENT_HEALTHCHECK_IDLE_SECS + 1);
    state.last_response_completed_at = Instant::now() - Duration::from_secs(680);
    let connection_started_at = state.connected_at;
    let persistent_ws = Arc::new(Mutex::new(Some(state)));

    let keepalive = spawn_persistent_ws_keepalive_with_interval(
        Arc::downgrade(&persistent_ws),
        Arc::new(WsReconnectTracker::default()),
        connection_started_at,
        "gpt-test".to_string(),
        Duration::from_millis(5),
    );

    tokio::time::timeout(Duration::from_secs(1), ping_notify.notified())
        .await
        .expect("background keepalive should send a ping");
    tokio::time::timeout(Duration::from_secs(1), pong_notify.notified())
        .await
        .expect("background keepalive should answer a server ping");
    keepalive.abort();

    let mut guard = persistent_ws.lock().await;
    let state = guard.as_mut().expect("keepalive should retain the socket");
    assert!(
        !persistent_ws_idle_needs_healthcheck(state.last_activity_at.elapsed()),
        "successful background round trip should refresh socket activity"
    );
    drop(guard);

    *persistent_ws.lock().await = None;
    server.abort();
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "test intentionally serializes process-wide active OpenAI account model cache across async websocket state setup"
)]
async fn selecting_models_without_sending_preserves_persistent_ws_state() {
    let _guard = jcode_base::storage::lock_test_env();
    jcode_base::auth::codex::set_active_account_override(Some(
        "openai-set-model-clears-ws".to_string(),
    ));
    let provider = OpenAIProvider::new(CodexCredentials {
        access_token: "test".to_string(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    });
    jcode_base::provider::populate_account_models_for_scope(
        &provider.catalog_scope(),
        vec!["gpt-5.3-codex".to_string(), "gpt-5.4".to_string()],
    );
    provider.set_model("gpt-5.4").expect("set initial model");
    let (state, server) = test_persistent_ws_state().await;
    *provider.persistent_ws.lock().await = Some(state);

    provider.set_model("gpt-5.3-codex").expect("set model");
    provider
        .set_model("gpt-5.4")
        .expect("restore original model");

    assert!(
        provider.persistent_ws.lock().await.is_some(),
        "unsent model choices should preserve the persistent websocket chain"
    );
    server.abort();
    jcode_base::auth::codex::set_active_account_override(None);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn test_switching_to_https_clears_persistent_ws_state() {
    // Serialize with the tests that set JCODE_OPENAI_MODEL via EnvVarGuard:
    // provider construction reads that process-global env var, so an
    // unsynchronized overlap can construct this provider pinned to the
    // browser-only web model and fail the HTTPS transport switch below.
    let _guard = jcode_base::storage::lock_test_env();
    let provider = OpenAIProvider::new(CodexCredentials {
        access_token: "test".to_string(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    });
    let (state, server) = test_persistent_ws_state().await;
    *provider.persistent_ws.lock().await = Some(state);

    provider
        .set_transport("https")
        .expect("switch transport to https");

    assert!(
        provider.persistent_ws.lock().await.is_none(),
        "switching to HTTPS should drop the websocket continuation chain"
    );
    server.abort();
}

#[test]
fn test_service_tier_can_be_changed_while_a_request_snapshot_is_held() {
    let provider = Arc::new(OpenAIProvider::new(CodexCredentials {
        access_token: "test".to_string(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    }));

    let read_guard = provider
        .service_tier
        .read()
        .expect("service tier read lock should be available");

    let (tx, rx) = std::sync::mpsc::channel();
    let provider_for_write = Arc::clone(&provider);
    let handle = std::thread::spawn(move || {
        let result = provider_for_write.set_service_tier("flex");
        tx.send(result).expect("send result from setter thread");
    });

    std::thread::sleep(Duration::from_millis(20));
    assert!(
        rx.try_recv().is_err(),
        "writer should wait for the in-flight snapshot to finish"
    );

    drop(read_guard);

    rx.recv()
        .expect("receive service tier setter result")
        .expect("service tier update should succeed once read lock is released");
    handle.join().expect("join setter thread");

    assert_eq!(provider.service_tier(), Some("flex".to_string()));
}

/// The OpenAI catalog endpoint and the chat endpoint must be selected by the
/// same authoritative discriminator: the loaded credential's *shape*
/// (`is_chatgpt_mode`), not the requested credential mode or a token-string
/// sniff. A platform API key (`sk-*`, no refresh/id token) must route to the
/// platform endpoints; a ChatGPT/Codex OAuth session must route to the Codex
/// endpoints. If these ever diverge, OpenAI returns 401.
#[test]
fn openai_catalog_and_chat_endpoints_agree_on_credential_shape() {
    let _guard = jcode_base::storage::lock_test_env();
    let _b = EnvVarGuard::remove("JCODE_OPENAI_API_BASE");
    let _c = EnvVarGuard::remove("OPENAI_BASE_URL");
    let _d = EnvVarGuard::remove("OPENAI_API_BASE");
    // API-key-shaped credential: no refresh token, no id token.
    let api_key_creds = CodexCredentials {
        access_token: "sk-platform-key".to_string(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    };
    assert!(
        !OpenAIProvider::is_chatgpt_mode(&api_key_creds),
        "platform API key must not be treated as ChatGPT/Codex mode"
    );
    assert!(
        OpenAIProvider::responses_url(&api_key_creds).starts_with(OPENAI_API_BASE),
        "platform API key chat requests must use the platform API base"
    );

    // OAuth-shaped credential: has a refresh token (Codex/ChatGPT session).
    let oauth_creds = CodexCredentials {
        access_token: "oauth-access".to_string(),
        refresh_token: "oauth-refresh".to_string(),
        id_token: None,
        account_id: None,
        expires_at: None,
    };
    assert!(
        OpenAIProvider::is_chatgpt_mode(&oauth_creds),
        "OAuth session with a refresh token must be treated as ChatGPT/Codex mode"
    );
    assert!(
        OpenAIProvider::responses_url(&oauth_creds).starts_with(CHATGPT_API_BASE),
        "OAuth chat requests must use the ChatGPT/Codex API base"
    );

    // An id-token-only credential is also a ChatGPT/Codex session.
    let id_token_creds = CodexCredentials {
        access_token: "oauth-access".to_string(),
        refresh_token: String::new(),
        id_token: Some("id-token".to_string()),
        account_id: None,
        expires_at: None,
    };
    assert!(
        OpenAIProvider::is_chatgpt_mode(&id_token_creds),
        "credential with an id token must be treated as ChatGPT/Codex mode"
    );
}

/// Issue #343: the native `openai-api` (Responses API) base URL must be
/// overridable for API-key usage so local/proxied Responses endpoints work,
/// while ChatGPT/Codex OAuth mode stays pinned to the Codex backend.
#[test]
fn responses_url_honors_api_base_override_in_api_key_mode() {
    let _guard = jcode_base::storage::lock_test_env();
    let _b = EnvVarGuard::remove("JCODE_OPENAI_API_BASE");
    let _c = EnvVarGuard::remove("OPENAI_BASE_URL");
    let _d = EnvVarGuard::remove("OPENAI_API_BASE");

    let api_key_creds = CodexCredentials {
        access_token: "sk-platform-key".to_string(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    };

    assert_eq!(
        OpenAIProvider::responses_url(&api_key_creds),
        format!("{}/responses", OPENAI_API_BASE),
    );

    let _override = EnvVarGuard::set("JCODE_OPENAI_API_BASE", "http://127.0.0.1:8317/v1/");
    assert_eq!(
        OpenAIProvider::responses_url(&api_key_creds),
        "http://127.0.0.1:8317/v1/responses",
    );
    assert_eq!(
        OpenAIProvider::responses_ws_url(&api_key_creds),
        "ws://127.0.0.1:8317/v1/responses",
    );
    assert_eq!(
        OpenAIProvider::responses_compact_url(&api_key_creds),
        "http://127.0.0.1:8317/v1/responses/compact",
    );
}

#[test]
fn responses_url_ignores_override_in_chatgpt_mode() {
    let _guard = jcode_base::storage::lock_test_env();
    let _override = EnvVarGuard::set("JCODE_OPENAI_API_BASE", "http://127.0.0.1:8317/v1");

    let oauth_creds = CodexCredentials {
        access_token: "oauth-access".to_string(),
        refresh_token: "oauth-refresh".to_string(),
        id_token: None,
        account_id: None,
        expires_at: None,
    };
    // ChatGPT/Codex OAuth backend must stay fixed regardless of the override.
    assert!(
        OpenAIProvider::responses_url(&oauth_creds).starts_with(CHATGPT_API_BASE),
        "ChatGPT/Codex mode must ignore the API base override"
    );
}

#[cfg(feature = "loopback-fixture")]
#[test]
fn oauth_fixture_endpoint_rejects_non_loopback_and_fails_closed() {
    let _guard = jcode_base::storage::lock_test_env();
    let _session = EnvVarGuard::set("JCODE_TEST_SESSION", "1");
    let creds = oauth_creds();
    {
        let _url = EnvVarGuard::set("JCODE_TEST_OPENAI_OAUTH_BASE", "http://127.0.0.1:1234/v1");
        assert_eq!(
            OpenAIProvider::responses_url(&creds),
            "http://127.0.0.1:1234/v1/responses"
        );
    }
    for invalid in [
        "https://127.0.0.1:1234/v1",
        "http://127.0.0.1:1234@example.com/v1",
        "http://example.com:1234/v1",
        "http://127.0.0.1:1234/v1?x=y",
    ] {
        let _url = EnvVarGuard::set("JCODE_TEST_OPENAI_OAUTH_BASE", invalid);
        assert_eq!(
            OpenAIProvider::responses_url(&creds),
            "http://127.0.0.1:1/responses"
        );
    }
    let _unset = EnvVarGuard::remove("JCODE_TEST_OPENAI_OAUTH_BASE");
    assert_eq!(
        OpenAIProvider::responses_url(&creds),
        "http://127.0.0.1:1/responses"
    );
}

#[test]
fn resolve_api_base_precedence_and_validation() {
    let _guard = jcode_base::storage::lock_test_env();
    let _a = EnvVarGuard::remove("JCODE_OPENAI_API_BASE");
    let _b = EnvVarGuard::remove("OPENAI_BASE_URL");
    let _c = EnvVarGuard::remove("OPENAI_API_BASE");

    assert_eq!(OpenAIProvider::resolve_api_base(), OPENAI_API_BASE);

    let _p1 = EnvVarGuard::set("OPENAI_API_BASE", "https://c.example/v1");
    let _p2 = EnvVarGuard::set("OPENAI_BASE_URL", "https://b.example/v1");
    let _p3 = EnvVarGuard::set("JCODE_OPENAI_API_BASE", "https://a.example/v1");
    assert_eq!(OpenAIProvider::resolve_api_base(), "https://a.example/v1");

    let _p4 = EnvVarGuard::set("JCODE_OPENAI_API_BASE", "https://a.example/v1/responses");
    assert_eq!(OpenAIProvider::resolve_api_base(), "https://a.example/v1");

    // Non-URL values are ignored, falling through to the next candidate.
    let _p5 = EnvVarGuard::set("JCODE_OPENAI_API_BASE", "not-a-url");
    assert_eq!(OpenAIProvider::resolve_api_base(), "https://b.example/v1");
}

#[tokio::test]
async fn speed_uses_the_exact_catalog_and_does_not_follow_a_route_change() {
    use jcode_provider_core::{SpeedAvailability, SpeedMode};
    let _guard = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _base = EnvVarGuard::set("JCODE_OPENAI_API_BASE", "https://api.openai.com/v1");
    let oauth = OpenAIProvider::new(oauth_creds());
    let api = OpenAIProvider::new(api_key_creds("sk-speed-fixture"));
    let availability = |provider: &OpenAIProvider, model: &str, speed: SpeedMode| {
        provider
            .speed_options(model)
            .into_iter()
            .find(|option| option.mode == speed)
            .unwrap()
            .availability
    };
    for provider in [&oauth, &api] {
        *provider.model.try_write().unwrap() = "gpt-6.2-astra".into();
        seed_service_tiers(
            provider,
            &[
                ("gpt-6.2-astra", &["priority"]),
                ("future-ultra", &["ultrafast"]),
            ],
        );
    }
    assert_eq!(
        availability(&api, "gpt-6-astra", SpeedMode::Ultrafast),
        SpeedAvailability::Available
    );
    assert_eq!(
        availability(&api, "gpt-6.2-astra", SpeedMode::Ultrafast),
        SpeedAvailability::Unknown
    );
    assert_eq!(
        availability(&oauth, "gpt-6.2-astra", SpeedMode::Ultrafast),
        SpeedAvailability::Unavailable
    );
    assert_eq!(
        availability(&oauth, "gpt-6.2-astra[1m]", SpeedMode::Fast),
        SpeedAvailability::Available
    );
    assert_eq!(
        availability(&oauth, "future-ultra", SpeedMode::Ultrafast),
        SpeedAvailability::Available
    );
    assert_eq!(
        availability(&oauth, "future-uncatalogued", SpeedMode::Ultrafast),
        SpeedAvailability::Unknown
    );
    assert_eq!(
        availability(&api, "future-ultra", SpeedMode::Ultrafast),
        SpeedAvailability::Unavailable
    );
    oauth.set_speed_mode(SpeedMode::Fast).unwrap();
    assert!(oauth.set_speed_mode(SpeedMode::Ultrafast).is_err());
    assert_eq!(oauth.speed_mode(), SpeedMode::Fast);
    assert_eq!(oauth.fork().speed_mode(), SpeedMode::Standard);
    oauth.credentials.write().await.account_id = Some("different-account".into());
    let error = oauth
        .complete(&[], &[], "fixture", None)
        .await
        .err()
        .expect("route change must block before transport");
    assert!(format!("{error:#}").contains("credential route changed"));
    oauth.set_speed_mode(SpeedMode::Standard).unwrap();
    assert_eq!(oauth.speed_mode(), SpeedMode::Standard);
}

#[test]
fn service_tier_capability_refresh_only_for_unknown_oauth_metadata() {
    let _guard = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    for (credentials, expected) in [
        (oauth_creds(), true),
        (api_key_creds("sk-refresh-probe"), false),
    ] {
        let provider = OpenAIProvider::new(credentials);
        *provider.model.try_write().unwrap() = "gpt-6-astra[1m]".into();
        assert_eq!(provider.model_capabilities_need_refresh(), expected);
        {
            let _credentials = provider.credentials.try_write().unwrap();
            assert!(
                !provider.model_capabilities_need_refresh(),
                "sync probe must not wait for credentials"
            );
        }
        seed_service_tiers(&provider, &[("gpt-6-astra", &[])]);
        for model in ["gpt-6-astra", "gpt-6-astra[1m]", "openai/gpt-6-astra"] {
            *provider.model.try_write().unwrap() = model.into();
            assert!(
                !provider.model_capabilities_need_refresh(),
                "known empty metadata is not missing"
            );
        }
        *provider.model.try_write().unwrap() = "gpt-6.1-sol".into();
        assert_eq!(provider.model_capabilities_need_refresh(), expected);
        provider.browser_only.store(true, AtomicOrdering::Release);
        assert!(!provider.model_capabilities_need_refresh());
    }
}

fn api_key_creds(key: &str) -> CodexCredentials {
    CodexCredentials {
        access_token: key.to_string(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    }
}

fn oauth_creds() -> CodexCredentials {
    CodexCredentials {
        access_token: "oauth-access".to_string(),
        refresh_token: "oauth-refresh".to_string(),
        id_token: None,
        account_id: Some("acct".to_string()),
        expires_at: None,
    }
}

#[test]
fn oauth_astra_uses_the_configured_compaction_policy_in_responses() {
    let _guard = jcode_base::storage::lock_test_env();
    let temp = tempfile::TempDir::new().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", temp.path());
    std::fs::write(
        temp.path().join("config.toml"),
        "[provider]\nopenai_native_compaction_mode = 'auto'\n\
         openai_native_compaction_threshold_tokens = 200000\n\
         [compaction]\nsnapcompact = true\nreactive_threshold_tokens = 400000\n",
    )
    .unwrap();
    jcode_base::config::invalidate_config_cache();
    let provider = OpenAIProvider::new(oauth_creds());
    jcode_base::provider::populate_account_models_for_scope(
        &provider.catalog_scope(),
        vec!["gpt-6.2-astra".into()],
    );
    provider.set_model("gpt-6.2-astra").unwrap();

    let request =
        provider.response_request_for_model("gpt-6.2-astra", &[][..], &[], "fixture only", true);
    assert!(
        provider.uses_jcode_compaction(),
        "SnapCompact owns the reactive threshold"
    );
    assert!(request.get("context_management").is_none());
    assert_eq!(provider.native_compaction_threshold_tokens(), None);
}

#[test]
fn native_responses_uses_the_request_model_and_its_compaction_overrides() {
    let _guard = jcode_base::storage::lock_test_env();
    let temp = tempfile::TempDir::new().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", temp.path());
    std::fs::write(
        temp.path().join("config.toml"),
        "[provider]\nopenai_native_compaction_mode = 'auto'\n\
         [compaction]\nreactive_threshold_tokens = 400000\n\
         [compaction.providers.openai]\nsnapcompact = false\nreactive_threshold_tokens = 325000\n\
         [compaction.models.'gpt-6.2-astra']\nreactive_threshold_tokens = 0\n\
         reactive_threshold = 0.5\nmax_context_tokens = 500000\n",
    )
    .unwrap();
    jcode_base::config::invalidate_config_cache();
    let mut provider = OpenAIProvider::new(oauth_creds());
    jcode_base::provider::populate_account_models_for_scope(
        &provider.catalog_scope(),
        vec!["gpt-6.1-sol".into(), "gpt-6.2-astra".into()],
    );
    provider.set_model("gpt-6.1-sol").unwrap();
    assert_eq!(provider.native_compaction_threshold_tokens(), Some(325_000));
    let request =
        provider.response_request_for_model("gpt-6.2-astra", &[][..], &[], "fixture only", true);
    assert_eq!(
        request["context_management"][0]["compact_threshold"],
        250_000
    );
    provider.set_model("gpt-6.2-astra").unwrap();
    assert_eq!(provider.native_compaction_threshold_tokens(), Some(250_000));
    provider.native_compaction_mode = OpenAINativeCompactionMode::Explicit;
    let request =
        provider.response_request_for_model("gpt-6.2-astra", &[][..], &[], "fixture only", true);
    assert!(request.get("context_management").is_none());
    assert_eq!(provider.native_compaction_threshold_tokens(), None);
}

#[test]
fn oauth_astra_context_meter_threshold_matches_responses_request() {
    let _guard = jcode_base::storage::lock_test_env();
    let temp = tempfile::TempDir::new().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", temp.path());
    std::fs::write(
        temp.path().join("config.toml"),
        "[compaction]\nsnapcompact = false\n",
    )
    .unwrap();
    jcode_base::config::invalidate_config_cache();
    let mut provider = OpenAIProvider::new(oauth_creds());
    jcode_base::provider::populate_account_models_for_scope(
        &provider.catalog_scope(),
        vec!["gpt-6.2-astra".into()],
    );
    provider.set_model("gpt-6.2-astra").unwrap();
    provider.native_compaction_mode = OpenAINativeCompactionMode::Auto;
    provider.native_compaction_threshold_tokens = 200_000;

    let request =
        provider.response_request_for_model("gpt-6.2-astra", &[][..], &[], "fixture only", true);
    assert!(!provider.uses_jcode_compaction());
    assert_eq!(provider.native_compaction_threshold_tokens(), Some(200_000));
    assert_eq!(
        request["context_management"][0]["compact_threshold"],
        200_000
    );
    assert_eq!(provider.context_window(), 1_000_000);
    assert_eq!(
        provider.active_long_context_pricing(),
        jcode_provider_core::context_pricing::LongContextPricing::Unknown,
    );
}

/// Regression: the ChatGPT/Codex OAuth catalog and the platform API-key
/// catalog used to share one per-account scope. Whichever refresh landed last
/// overwrote the other, so selecting `openai-api:<api-only model>` failed with
/// "Unsupported OpenAI model" right after an OAuth catalog refresh.
#[test]
fn oauth_catalog_refresh_does_not_clobber_api_key_catalog() {
    let _guard = jcode_base::storage::lock_test_env();
    let temp = tempfile::TempDir::new().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", temp.path());
    jcode_base::auth::codex::set_active_account_override(Some("split-scope".to_string()));

    let api = OpenAIProvider::new(api_key_creds("sk-split-scope-test"));
    let oauth = OpenAIProvider::new(oauth_creds());
    let api_scope = api.catalog_scope();
    let oauth_scope = oauth.catalog_scope();
    assert_ne!(api_scope, oauth_scope);
    assert!(
        !api_scope.contains("sk-split-scope-test"),
        "raw key leaked into scope"
    );

    // API-key refresh lists an API-only model, then an OAuth refresh lands.
    jcode_base::provider::populate_account_models_for_scope(
        &api_scope,
        vec!["gpt-5.5".into(), "gpt-split-api-only".into()],
    );
    jcode_base::provider::populate_account_models_for_scope(
        &oauth_scope,
        vec!["gpt-5.5".into(), "gpt-split-oauth-only".into()],
    );

    api.set_model("gpt-split-api-only")
        .expect("API-key runtime must validate against its own catalog");
    let err = api
        .set_model("gpt-split-oauth-only")
        .unwrap_err()
        .to_string();
    assert!(err.contains("Unsupported OpenAI model"), "{err}");

    oauth
        .set_model("gpt-split-oauth-only")
        .expect("OAuth runtime must validate against its own catalog");
    let err = oauth
        .set_model("gpt-split-api-only")
        .unwrap_err()
        .to_string();
    assert!(err.contains("Unsupported OpenAI model"), "{err}");

    // A runtime unavailability marker on one route must not hide the model on
    // the other route.
    jcode_base::provider::record_model_unavailable_for_scope(&oauth_scope, "gpt-5.5", "denied");
    assert!(api.set_model("gpt-5.5").is_ok());

    jcode_base::auth::codex::set_active_account_override(None);
}

#[test]
fn openai_api_key_scope_is_per_key() {
    let a = OpenAIProvider::catalog_scope_for(&api_key_creds("sk-key-a"));
    let b = OpenAIProvider::catalog_scope_for(&api_key_creds("sk-key-b"));
    assert_ne!(a, b);
    assert_eq!(
        a,
        OpenAIProvider::catalog_scope_for(&api_key_creds(" sk-key-a "))
    );
}

#[test]
fn api_key_catalog_never_crosses_responses_endpoints() {
    let _lock = jcode_base::storage::lock_test_env();
    let dir = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", dir.path());
    let _runtime = EnvVarGuard::set("JCODE_RUNTIME_PROVIDER", "auto");
    let _model = EnvVarGuard::remove("JCODE_OPENAI_MODEL");
    let _base = EnvVarGuard::set("JCODE_OPENAI_API_BASE", OPENAI_API_BASE);
    let creds = api_key_creds("sk-profile-scope-fixture");
    let native = OpenAIProvider::catalog_scope_for(&creds);
    jcode_base::provider::populate_account_models_for_scope(&native, vec!["gpt-70-astra".into()]);
    {
        let _custom = EnvVarGuard::set("JCODE_OPENAI_API_BASE", "http://127.0.0.1:9999/v1");
        let scope = OpenAIProvider::catalog_scope_for(&creds);
        assert_ne!(scope, native);
        assert!(!scope.contains("fixture"));
        assert_eq!(OpenAIProvider::new(creds.clone()).model(), DEFAULT_MODEL);
        jcode_base::provider::populate_account_models_for_scope(
            &scope,
            vec!["gpt-81-solar".into()],
        );
        let _alias = EnvVarGuard::set(
            "JCODE_OPENAI_API_BASE",
            "http://127.0.0.1:9999/v1/responses/",
        );
        assert_eq!(OpenAIProvider::new(creds.clone()).model(), "gpt-81-solar");
    }
    assert_eq!(OpenAIProvider::new(creds).model(), "gpt-70-astra");
}

#[tokio::test]
async fn late_catalog_is_consumed_once_without_overriding_an_existing_gpt_session() {
    let _lock = jcode_base::storage::lock_test_env();
    let dir = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", dir.path());
    let _runtime = EnvVarGuard::set("JCODE_RUNTIME_PROVIDER", "auto");
    let _model = EnvVarGuard::remove("JCODE_OPENAI_MODEL");
    let creds = oauth_creds();
    let scope = OpenAIProvider::catalog_scope_for(&creds);
    const STARTER: &str = "gpt-6.3-astra";
    let populate = |next: &str| {
        let mut models = vec![STARTER.into(), "gpt-99-codex".into()];
        let mut service_tiers = HashMap::from([(STARTER.into(), vec!["priority".into()])]);
        if next != STARTER {
            models.push(next.into());
            service_tiers.insert(next.into(), vec![]);
        }
        jcode_base::provider::populate_account_models_for_scope(&scope, models.clone());
        jcode_base::provider::persist_openai_model_catalog_for_scope(
            &scope,
            &jcode_base::provider::OpenAIModelCatalog {
                available_models: models,
                service_tiers,
                ..Default::default()
            },
        );
    };
    populate(STARTER);
    let automatic = OpenAIProvider::new(creds.clone());
    let resumed = OpenAIProvider::new(creds.clone());
    let continued = OpenAIProvider::new(creds.clone());
    let pinned = OpenAIProvider::new(creds.clone());
    let explicit_effort = OpenAIProvider::new(creds.clone());
    explicit_effort.set_reasoning_effort("persistent").unwrap();
    let explicit_tier = OpenAIProvider::new(creds.clone());
    explicit_tier.set_service_tier("priority").unwrap();
    let with_video = OpenAIProvider::new(creds);
    pinned.set_model(STARTER).unwrap();
    assert!(!pinned.fork().catalog_default_pending());
    populate("gpt-70.10-aurora");
    let first = &[ChatMessage::user("hello")];
    let mut video = ChatMessage::user("watch");
    video
        .content
        .push(jcode_message_types::ContentBlock::Video {
            media_type: "video/mp4".into(),
            data: "AA==".into(),
        });
    with_video.finalize_catalog_default(&[video], None).await;
    explicit_effort.finalize_catalog_default(first, None).await;
    explicit_tier.finalize_catalog_default(first, None).await;
    assert_eq!(
        explicit_effort.reasoning_effort().as_deref(),
        Some("persistent")
    );
    assert_eq!(explicit_tier.service_tier().as_deref(), Some("priority"));
    resumed.finalize_catalog_default(first, Some("id")).await;
    continued
        .finalize_catalog_default(&[ChatMessage::assistant_text("previous")], None)
        .await;
    automatic.finalize_catalog_default(first, None).await;
    assert_eq!(automatic.model(), "gpt-70.10-aurora");
    populate("gpt-71");
    automatic.finalize_catalog_default(first, None).await;
    assert_eq!(automatic.model(), "gpt-70.10-aurora");
    for provider in [
        pinned,
        resumed,
        continued,
        with_video,
        explicit_effort,
        explicit_tier,
    ] {
        provider.finalize_catalog_default(first, None).await;
        assert_eq!(provider.model(), STARTER);
    }
}

#[test]
fn startup_uses_scoped_named_frontier_catalog_and_preserves_explicit_override() {
    let _guard = jcode_base::storage::lock_test_env();
    let home = tempfile::TempDir::new().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _model = EnvVarGuard::remove("JCODE_OPENAI_MODEL");
    let credentials = CodexCredentials {
        access_token: "startup-named-frontier-test".into(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    };
    let scope = OpenAIProvider::catalog_scope_for(&credentials);
    jcode_base::provider::populate_account_models_for_scope(
        &scope,
        vec![
            "gpt-6.1-sol".into(),
            "gpt-6.2-astra".into(),
            "gpt-99-mini".into(),
        ],
    );
    jcode_base::provider::populate_account_models_for_scope(
        "unrelated-startup-frontier-credential",
        vec!["gpt-99-aurora".into()],
    );
    let provider = OpenAIProvider::new(credentials.clone());
    assert_eq!(provider.model(), "gpt-6.2-astra");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    assert_eq!(runtime.block_on(provider.model_id()), "gpt-6.2-astra");
    let _explicit = EnvVarGuard::set("JCODE_OPENAI_MODEL", "gpt-6.1-sol");
    let provider = OpenAIProvider::new(credentials);
    assert_eq!(provider.model(), "gpt-6.1-sol");
    assert_eq!(runtime.block_on(provider.model_id()), "gpt-6.1-sol");
}

#[test]
fn startup_hydrates_last_good_disk_catalog_before_selecting_default() {
    let _guard = jcode_base::storage::lock_test_env();
    let home = tempfile::TempDir::new().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", home.path());
    let _model = EnvVarGuard::remove("JCODE_OPENAI_MODEL");
    let credentials = CodexCredentials {
        access_token: "startup-disk-named-frontier-test".into(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    };
    let scope = OpenAIProvider::catalog_scope_for(&credentials);
    let store = serde_json::json!({"scopes": {scope: {
        "models": ["gpt-6.1-sol", "gpt-42.7-aurora"],
        "context_limits": {},
        // Deliberately stale. Last-good discovery must not regress to the
        // bundled default while refresh is offline or still pending.
        "observed_at_unix_secs": 1,
    }}});
    let path = jcode_base::storage::app_config_dir()
        .unwrap()
        .join("openai_model_catalog_cache.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_vec(&store).unwrap()).unwrap();
    let provider = OpenAIProvider::new(credentials);
    assert_eq!(provider.model(), "gpt-42.7-aurora");
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "serializes the process-wide JCODE_HOME and API base across the catalog fetches"
)]
async fn failing_catalog_prefetch_is_not_retried_by_every_fork() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let _guard = jcode_base::storage::lock_test_env();
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let temp = tempfile::TempDir::new().unwrap();
    let _home = EnvVarGuard::set_path("JCODE_HOME", temp.path());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _base = EnvVarGuard::set("JCODE_OPENAI_API_BASE", &format!("http://{addr}/v1"));
    jcode_base::config::invalidate_config_cache();
    let fetches = Arc::new(AtomicUsize::new(0));
    let server_fetches = Arc::clone(&fetches);
    // An undecodable body, as the Codex catalog returned during the storm.
    let server = tokio::spawn(async move {
        loop {
            let (mut tcp, _) = listener.accept().await.unwrap();
            server_fetches.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0; 4096];
            let _ = tcp.read(&mut buf).await;
            let _ = tcp
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 8\r\nConnection: close\r\n\r\nnot json")
                .await;
        }
    });

    let provider = OpenAIProvider::new(api_key_creds("catalog-retry-storm-key"));
    for _ in 0..20 {
        let _ = provider.fork().prefetch_models().await;
    }
    server.abort();
    assert_eq!(
        fetches.load(Ordering::SeqCst),
        1,
        "forks must share one fetch and wait out the retry interval after a failure"
    );
}
