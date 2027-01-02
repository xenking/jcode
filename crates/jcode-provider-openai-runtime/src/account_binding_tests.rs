use super::*;

struct AccountSandbox {
    _home: tempfile::TempDir,
    previous_home: Option<std::ffi::OsString>,
    previous_runtime: Option<std::ffi::OsString>,
    previous_api_key: Option<std::ffi::OsString>,
    previous_account: Option<String>,
}

impl AccountSandbox {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let previous_home = jcode_env::var_os("JCODE_HOME");
        let previous_runtime = jcode_env::var_os("JCODE_RUNTIME_PROVIDER");
        let previous_api_key = jcode_env::var_os("OPENAI_API_KEY");
        let previous_account = jcode_base::auth::codex::get_active_account_override();
        jcode_base::env::set_var("JCODE_HOME", home.path());
        jcode_base::env::set_var("JCODE_RUNTIME_PROVIDER", "openai-oauth");
        jcode_base::auth::codex::set_active_account_override(None);
        Self {
            _home: home,
            previous_home,
            previous_runtime,
            previous_api_key,
            previous_account,
        }
    }
}

impl Drop for AccountSandbox {
    fn drop(&mut self) {
        jcode_base::auth::codex::set_active_account_override(self.previous_account.take());
        for (key, value) in [
            ("JCODE_HOME", self.previous_home.take()),
            ("JCODE_RUNTIME_PROVIDER", self.previous_runtime.take()),
            ("OPENAI_API_KEY", self.previous_api_key.take()),
        ] {
            match value {
                Some(value) => jcode_base::env::set_var(key, value),
                None => jcode_base::env::remove_var(key),
            }
        }
    }
}

fn save_account(label: &str, token: &str, refresh: &str, identity: &str) -> String {
    jcode_base::auth::codex::upsert_account(jcode_base::auth::codex::OpenAiAccount {
        label: label.into(),
        access_token: token.into(),
        refresh_token: refresh.into(),
        expires_at: Some(chrono::Utc::now().timestamp_millis() + 3_600_000),
        id_token: None,
        account_id: Some(identity.into()),
        email: None,
    })
    .unwrap()
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "isolates the fixture's JCODE_HOME and catalog base"
)]
async fn codex_catalog_discovery_updates_existing_forks_and_survives_failed_refresh() {
    use jcode_provider_core::{SpeedAvailability, SpeedMode};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::oneshot;

    const CHILD: &str = "JCODE_TEST_CODEX_CATALOG_CHILD";
    if jcode_env::var(CHILD).as_deref() != Ok("1") {
        let output = jcode_env::command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                concat!(
                    "account_binding_tests::",
                    "codex_catalog_discovery_updates_existing_forks_and_survives_failed_refresh"
                ),
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    const FUTURE: &str = "gpt-99.7-catalog-future";
    let _lock = jcode_base::storage::lock_test_env();
    let _sandbox = AccountSandbox::new();
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _test_session = jcode_env::EnvVarGuard::set("JCODE_TEST_SESSION", "1");
    let _base = jcode_env::EnvVarGuard::set(
        "JCODE_TEST_OPENAI_CATALOG_BASE",
        format!(
            "http://{}/backend-api/codex",
            listener.local_addr().unwrap()
        ),
    );
    let label = save_account(
        "catalog-future",
        "fixture-access",
        "fixture-refresh",
        "fixture-id",
    );
    let provider =
        OpenAIProvider::new(jcode_base::auth::codex::load_credentials_for_account(&label).unwrap());
    provider.set_oauth_account(Some(&label)).unwrap();
    let fetching = provider.fork();
    let in_flight = provider.fork();
    let fresh = provider.fork();

    let (request_started, started) = oneshot::channel();
    let (release, release_response) = oneshot::channel();
    let server = tokio::spawn(async move {
        let model = |slug, effort, tiers| {
            serde_json::json!({"slug": slug, "supported_reasoning_levels": [
                {"effort": effort, "description": "Fixture capability"}
            ], "service_tiers": tiers})
        };
        let one = serde_json::json!({"models": [
            model(FUTURE, "low", serde_json::json!([{"id": "priority"}]))
        ]});
        let two = serde_json::json!({"models": [
            model(FUTURE, "high", serde_json::json!([]))
        ]});
        let mut first = Some((request_started, release_response));
        for body in [one.to_string(), two.to_string(), "not json".into()] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            socket.read_line(&mut request).await.unwrap();
            assert_eq!(
                request.trim_end(),
                "GET /backend-api/codex/models?client_version=1.0.0 HTTP/1.1"
            );
            if let Some((started, release)) = first.take() {
                started.send(()).unwrap();
                release.await.unwrap();
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        }
    });

    assert!(
        !fresh
            .available_models_display()
            .iter()
            .any(|model| model == FUTURE)
    );
    let mut task = tokio::spawn(async move { fetching.prefetch_models().await });
    tokio::select! {
        result = &mut task => panic!("catalog returned before the loopback request: {result:?}"),
        result = tokio::time::timeout(std::time::Duration::from_secs(5), started) => {
            result.expect("catalog did not reach loopback").unwrap();
        }
    }
    in_flight.prefetch_models().await.unwrap();
    assert!(
        !in_flight
            .available_models_display()
            .iter()
            .any(|model| model == FUTURE)
    );
    release.send(()).unwrap();
    task.await.unwrap().unwrap();
    fresh.prefetch_models().await.unwrap();

    let assert_capabilities = |runtime: &dyn Provider, effort, speed| {
        assert!(
            runtime
                .available_models_display()
                .iter()
                .any(|model| model == FUTURE)
        );
        runtime.set_model(FUTURE).unwrap();
        assert_eq!(runtime.available_efforts(), [effort, "swarm"]);
        assert_eq!(
            runtime
                .speed_options(FUTURE)
                .iter()
                .find(|option| option.mode == SpeedMode::Fast)
                .unwrap()
                .availability,
            speed
        );
        let routes = jcode_base::provider::simplified_model_routes_for_picker(
            "openai",
            FUTURE,
            runtime.available_models_display(),
        );
        let route = routes
            .iter()
            .find(|route| {
                route.model == FUTURE
                    && route.available
                    && jcode_provider_core::oauth_account_label(&route.api_method)
                        == Some(label.as_str())
            })
            .unwrap();
        assert_eq!(
            route.reasoning_efforts.as_deref(),
            Some(&[effort.to_owned()][..])
        );
        assert_eq!(
            route
                .speed_options
                .iter()
                .find(|option| option.mode == SpeedMode::Fast)
                .unwrap()
                .availability,
            speed
        );
    };
    for runtime in [&*in_flight, &*fresh] {
        assert_capabilities(runtime, "low", SpeedAvailability::Available);
    }
    in_flight.set_reasoning_effort("low").unwrap();
    jcode_base::bus::reset_models_updated_publish_state_for_tests();
    let mut updates = jcode_base::bus::Bus::global().subscribe();
    let refresh = fresh.refresh_model_catalog().await.unwrap();
    assert_eq!((refresh.models_added, refresh.models_removed), (0, 0));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !matches!(
            updates.recv().await.unwrap(),
            jcode_base::bus::BusEvent::ModelsUpdated
        ) {}
    })
    .await
    .expect("capability-only refresh must notify long-lived sessions");
    assert_eq!(
        in_flight.reasoning_effort(),
        None,
        "the removed explicit effort must no longer be sent"
    );
    for runtime in [&*in_flight, &*fresh] {
        assert_capabilities(runtime, "high", SpeedAvailability::Unavailable);
    }
    assert!(in_flight.refresh_model_catalog().await.is_err());
    server.await.unwrap();
    for runtime in [&*in_flight, &*fresh] {
        assert_capabilities(runtime, "high", SpeedAvailability::Unavailable);
    }
}

#[tokio::test]
async fn external_login_is_not_replaced_by_an_unrelated_global_active_account() {
    let _lock = jcode_base::storage::lock_test_env();
    let _sandbox = AccountSandbox::new();
    let provider = OpenAIProvider::new(CodexCredentials {
        access_token: "external-access".into(),
        refresh_token: "external-refresh".into(),
        id_token: None,
        account_id: None,
        expires_at: Some(chrono::Utc::now().timestamp_millis() + 3_600_000),
    });
    save_account("unrelated", "saved-access", "saved-refresh", "saved-id");
    assert!(jcode_base::auth::codex::active_account_label().is_some());
    assert_eq!(provider.refresh_account_label(), None);
    assert_eq!(
        openai_access_token(provider.refresh_account_label(), &provider.credentials)
            .await
            .unwrap(),
        "external-access"
    );
}

#[tokio::test]
async fn rejected_refresh_preserves_access_only_until_actual_expiry() {
    let _lock = jcode_base::storage::lock_test_env();
    let _sandbox = AccountSandbox::new();
    let label = save_account("short-lived", "live", "used", "account");
    jcode_base::auth::refresh_state::record_permanent_rejection(
        "openai",
        "used",
        "refresh_token_reused",
    )
    .unwrap();
    let provider =
        OpenAIProvider::new(jcode_base::auth::codex::load_credentials_for_account(&label).unwrap());
    let near_expiry = chrono::Utc::now().timestamp_millis() + 60_000;
    for expiry in [near_expiry, 1] {
        jcode_base::auth::codex::update_account_tokens(
            &label,
            "live",
            "used",
            None,
            None,
            Some(expiry),
        )
        .unwrap();
        let result = openai_access_token(Some(label.clone()), &provider.credentials).await;
        if expiry == near_expiry {
            assert_eq!(result.unwrap(), "live");
        } else {
            assert!(result.unwrap_err().to_string().contains("/login openai"));
        }
    }
}

#[tokio::test]
async fn cloud_import_replaces_live_daemon_cached_bearer() {
    let _lock = jcode_base::storage::lock_test_env();
    let _sandbox = AccountSandbox::new();
    let label = save_account("cloud-account", "old-access", "old-refresh", "same-id");
    let provider =
        OpenAIProvider::new(jcode_base::auth::codex::load_credentials_for_account(&label).unwrap());
    provider.set_oauth_account(Some(&label)).unwrap();
    save_account(&label, "imported-access", "imported-refresh", "same-id");
    let token = openai_access_token(provider.refresh_account_label(), &provider.credentials)
        .await
        .unwrap();
    assert_eq!(token, "imported-access");
    assert_eq!(
        provider.credentials.read().await.refresh_token,
        "imported-refresh"
    );
}

#[tokio::test]
async fn route_pin_identity_uses_the_credentials_loaded_in_each_fork() {
    use jcode_provider_core::{CredentialMode, ResolvedCredential};
    let _lock = jcode_base::storage::lock_test_env();
    let _sandbox = AccountSandbox::new();
    let team = save_account("team", "fixture-access", "fixture-refresh", "fixture-id");
    let source =
        OpenAIProvider::new(jcode_base::auth::codex::load_credentials_for_account(&team).unwrap());
    let oauth = source.fork();
    oauth.set_oauth_account(Some(&team)).unwrap();
    oauth
        .set_session_credential_mode(CredentialMode::OAuth)
        .unwrap();
    assert_eq!(
        oauth.active_resolved_credential(),
        Some(ResolvedCredential::Oauth)
    );
    assert_eq!(oauth.oauth_account_label().as_deref(), Some(team.as_str()));
    jcode_base::env::set_var("OPENAI_API_KEY", "sk-fixture-only");
    let api = source.fork();
    api.set_session_credential_mode(CredentialMode::ApiKey)
        .unwrap();
    assert_eq!(
        api.active_resolved_credential(),
        Some(ResolvedCredential::ApiKey)
    );
    assert_eq!(
        oauth.active_resolved_credential(),
        Some(ResolvedCredential::Oauth)
    );
    assert_eq!(
        source.active_resolved_credential(),
        Some(ResolvedCredential::Oauth)
    );
    assert_eq!(
        OpenAIProvider::new_browser_only().active_resolved_credential(),
        None
    );
    let _writing = source.credentials.write().await;
    assert_eq!(source.active_resolved_credential(), None);
}

#[tokio::test]
async fn service_tier_catalog_is_scoped_across_account_mode_reload_and_fork() {
    let _lock = jcode_base::storage::lock_test_env();
    let _sandbox = AccountSandbox::new();
    let personal = save_account("tier-personal", "tier-personal-token", "refresh-p", "id-p");
    let work = save_account("tier-work", "tier-work-token", "refresh-w", "id-w");
    let model = "gpt-6-astra";
    for (scope, tiers) in [
        (&personal, vec!["priority".into()]),
        (&work, vec!["ultrafast".into()]),
    ] {
        let mut catalog = jcode_base::provider::OpenAIModelCatalog::default();
        catalog.available_models.push(model.into());
        catalog.service_tiers.insert(model.into(), tiers);
        jcode_base::provider::persist_openai_model_catalog_for_scope(scope, &catalog);
    }
    jcode_base::auth::codex::set_active_account(&personal).unwrap();
    let provider = OpenAIProvider::new(
        jcode_base::auth::codex::load_credentials_for_account(&personal).unwrap(),
    );
    *provider.model.try_write().unwrap() = model.into();
    provider.set_oauth_account(Some(&personal)).unwrap();
    *provider.service_tier.write().unwrap() = Some("ultrafast".into());
    assert_eq!(provider.service_tier(), None);
    let fork = provider.fork();
    fork.set_oauth_account(Some(&work)).unwrap();
    assert_eq!(fork.service_tier().as_deref(), Some("ultrafast"));
    assert_eq!(provider.service_tier(), None);
    jcode_base::auth::codex::set_active_account(&work).unwrap();
    // These sync reloads formerly read metadata while holding the credential
    // write lock, accidentally falling back to the globally selected account.
    provider.reload_credentials_now();
    provider
        .set_credential_mode(OpenAICredentialMode::OAuth)
        .unwrap();
    provider.invalidate_credentials().await;
    assert_eq!(provider.available_service_tiers(), vec!["priority", "flex"]);
    assert_eq!(provider.service_tier(), None);
    provider.set_oauth_account(Some(&work)).unwrap();
    assert_eq!(provider.service_tier().as_deref(), Some("ultrafast"));
    assert_eq!(fork.service_tier().as_deref(), Some("ultrafast"));
    // API-key catalogs with unknown capability metadata retain legacy behavior.
    let api = CodexCredentials {
        access_token: "sk-tier-scope".into(),
        refresh_token: String::new(),
        expires_at: None,
        id_token: None,
        account_id: None,
    };
    let api_scope = OpenAIProvider::catalog_scope_for(&api);
    let api_catalog = jcode_base::provider::OpenAIModelCatalog {
        available_models: vec![model.into()],
        ..Default::default()
    };
    jcode_base::provider::persist_openai_model_catalog_for_scope(&api_scope, &api_catalog);
    jcode_base::env::set_var("OPENAI_API_KEY", &api.access_token);
    provider
        .set_credential_mode(OpenAICredentialMode::ApiKey)
        .unwrap();
    assert_eq!(provider.service_tier().as_deref(), Some("ultrafast"));
    assert_eq!(
        provider.available_service_tiers(),
        vec!["priority", "ultrafast", "flex"]
    );
    assert_eq!(fork.available_service_tiers(), vec!["ultrafast", "flex"]);
}

#[tokio::test]
async fn unbound_catalog_follows_loaded_credentials_across_global_switch_reload_and_fork() {
    let _lock = jcode_base::storage::lock_test_env();
    let _sandbox = AccountSandbox::new();
    // Auto mode preserves supplied credentials instead of loading the global login.
    jcode_base::env::remove_var("JCODE_RUNTIME_PROVIDER");
    let eligible = save_account("eligible", "eligible-token", "refresh-a", "id-a");
    let ineligible = save_account("ineligible", "ineligible-token", "refresh-b", "id-b");
    let model = "gpt-6-astra";
    for (scope, tier, effort) in [
        (&eligible, "ultrafast", "high"),
        (&ineligible, "priority", "low"),
    ] {
        let mut catalog = jcode_base::provider::OpenAIModelCatalog::default();
        catalog.available_models.push(model.into());
        catalog
            .service_tiers
            .insert(model.into(), vec![tier.into()]);
        catalog
            .reasoning_efforts
            .insert(model.into(), vec![effort.into()]);
        jcode_base::provider::persist_openai_model_catalog_for_scope(scope, &catalog);
    }
    jcode_base::auth::codex::set_active_account(&ineligible).unwrap();
    let provider = OpenAIProvider::new(
        jcode_base::auth::codex::load_credentials_for_account(&eligible).unwrap(),
    );
    *provider.model.try_write().unwrap() = model.into();
    *provider.service_tier.write().unwrap() = Some("ultrafast".into());
    assert_eq!(provider.oauth_account_label(), None);
    assert_eq!(provider.catalog_scope(), eligible);
    assert_eq!(provider.service_tier().as_deref(), Some("ultrafast"));
    for active in [&eligible, &ineligible] {
        jcode_base::auth::codex::set_active_account(active).unwrap();
        let fork = provider.fork();
        assert_eq!(provider.catalog_scope(), eligible);
        for runtime in [&provider as &dyn Provider, fork.as_ref()] {
            assert_eq!(runtime.oauth_account_label(), None);
            assert_eq!(runtime.available_efforts(), ["high", "swarm"]);
            assert_eq!(runtime.available_service_tiers(), vec!["ultrafast", "flex"]);
            assert_eq!(runtime.service_tier().as_deref(), Some("ultrafast"));
        }
    }
}

#[tokio::test]
async fn active_oauth_email_follows_cached_unbound_credentials_not_global_account() {
    let _lock = jcode_base::storage::lock_test_env();
    let _sandbox = AccountSandbox::new();
    let personal = save_account(
        "new-personal",
        "personal-access",
        "personal-refresh",
        "personal-id",
    );
    let work = save_account("new-work", "work-access", "work-refresh", "work-id");
    jcode_base::auth::codex::update_account_profile(&personal, Some("personal@example.com".into()))
        .unwrap();
    jcode_base::auth::codex::update_account_profile(&work, Some("work@example.com".into()))
        .unwrap();
    jcode_base::auth::codex::set_active_account(&personal).unwrap();
    let provider = OpenAIProvider::new(
        jcode_base::auth::codex::load_credentials_for_account(&personal).unwrap(),
    );
    assert_eq!(provider.oauth_account_label(), None);
    jcode_base::auth::codex::set_active_account(&work).unwrap();
    assert_eq!(
        provider.active_oauth_account_email().as_deref(),
        Some("personal@example.com")
    );
    provider.credentials.write().await.access_token = "rotated-access".into();
    assert_eq!(
        provider.active_oauth_account_email().as_deref(),
        Some("personal@example.com")
    );

    // An actual API-key credential excludes saved identities even if access matches.
    {
        let mut credentials = provider.credentials.write().await;
        credentials.access_token = "personal-access".into();
        credentials.refresh_token.clear();
        credentials.id_token = None;
    }
    assert_eq!(provider.active_oauth_account_email(), None);
    {
        let mut credentials = provider.credentials.write().await;
        credentials.access_token = "unknown-access".into();
        credentials.refresh_token = "unknown-refresh".into();
    }
    assert_eq!(provider.active_oauth_account_email(), None);
    {
        let mut credentials = provider.credentials.write().await;
        // JWT payload: {"email":"id@example.com"}. No saved-account match.
        credentials.id_token = Some("header.eyJlbWFpbCI6ImlkQGV4YW1wbGUuY29tIn0.signature".into());
        assert_eq!(provider.active_oauth_account_email(), None);
    }
    assert_eq!(
        provider.active_oauth_account_email().as_deref(),
        Some("id@example.com")
    );
}

#[tokio::test]
async fn oauth_account_binding_survives_global_switch_refresh_and_fork() {
    let _lock = jcode_base::storage::lock_test_env();
    let _sandbox = AccountSandbox::new();
    let personal = save_account(
        "new-personal",
        "personal-access",
        "personal-refresh-old",
        "personal-id",
    );
    let work = save_account("new-work", "work-access", "work-refresh", "work-id");
    jcode_base::auth::codex::set_active_account(&personal).unwrap();
    let provider = OpenAIProvider::new(
        jcode_base::auth::codex::load_credentials_for_account(&personal).unwrap(),
    );
    provider.set_oauth_account(Some(&personal)).unwrap();
    provider
        .set_credential_mode(OpenAICredentialMode::OAuth)
        .unwrap();
    assert_eq!(
        openai_access_token(provider.refresh_account_label(), &provider.credentials)
            .await
            .unwrap(),
        "personal-access"
    );

    jcode_base::auth::codex::set_active_account(&work).unwrap();
    provider.reload_credentials_now();
    provider.invalidate_credentials().await;
    provider
        .set_credential_mode(OpenAICredentialMode::OAuth)
        .unwrap();
    assert_eq!(
        openai_access_token(provider.refresh_account_label(), &provider.credentials)
            .await
            .unwrap(),
        "personal-access"
    );
    assert_eq!(
        provider.credentials.read().await.account_id.as_deref(),
        Some("personal-id")
    );
    assert_eq!(provider.catalog_scope(), personal);
    assert_eq!(
        provider.refresh_account_label().as_deref(),
        Some(personal.as_str())
    );

    // An already-rotated account refresh must join personal's single-flight
    // transaction even though work is now the globally active saved login.
    save_account(
        &personal,
        "personal-access-rotated",
        "personal-refresh-new",
        "personal-id",
    );
    let token = openai_stream_runtime::force_refresh_openai_token(
        &provider.credentials,
        "personal-refresh-old",
        provider.refresh_account_label(),
    )
    .await
    .unwrap();
    assert_eq!(token, "personal-access-rotated");
    assert_eq!(
        provider.credentials.read().await.account_id.as_deref(),
        Some("personal-id")
    );
    assert_eq!(
        jcode_base::auth::codex::load_credentials_for_account(&work)
            .unwrap()
            .access_token,
        "work-access"
    );
    assert_eq!(
        jcode_base::auth::codex::active_account_label().as_deref(),
        Some(work.as_str())
    );

    jcode_base::provider::persist_openai_model_catalog_for_scope(
        &personal,
        &jcode_base::provider::OpenAIModelCatalog {
            available_models: vec!["personal-only".into()],
            reasoning_efforts: HashMap::from([("personal-only".into(), vec!["max".into()])]),
            ..Default::default()
        },
    );
    let fork = provider.fork();
    assert_eq!(
        fork.oauth_account_label().as_deref(),
        Some(personal.as_str())
    );
    fork.set_oauth_account(Some(&work)).unwrap();
    fork.set_credential_mode(OpenAICredentialMode::OAuth)
        .unwrap();
    assert!(
        provider
            .current_catalog()
            .unwrap()
            .reasoning_efforts
            .contains_key("personal-only")
    );
    assert_eq!(
        provider.oauth_account_label().as_deref(),
        Some(personal.as_str())
    );
    assert_eq!(
        provider.credentials.read().await.access_token,
        "personal-access-rotated"
    );
    assert_eq!(fork.oauth_account_label().as_deref(), Some(work.as_str()));
    assert!(fork.set_oauth_account(Some("missing-account")).is_err());
    assert_eq!(fork.oauth_account_label().as_deref(), Some(work.as_str()));
    provider.invalidate_credentials().await;
    assert_eq!(
        provider.credentials.read().await.access_token,
        "personal-access-rotated"
    );
    provider.set_oauth_account(Some(&work)).unwrap();
    provider
        .set_credential_mode(OpenAICredentialMode::OAuth)
        .unwrap();
    jcode_base::auth::codex::remove_account(&work).unwrap();
    assert!(
        provider.complete(&[], &[], "test", None).await.is_err(),
        "removed pinned account must fail before websocket continuation"
    );
    assert!(
        openai_access_token(provider.refresh_account_label(), &provider.credentials)
            .await
            .is_err(),
        "removed pinned account must not use cached bearer"
    );
}
