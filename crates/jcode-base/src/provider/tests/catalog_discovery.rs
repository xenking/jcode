//! Catalog refresh fanout and read-only discovery regression tests.
use super::*;
use crate::provider_catalog::OPENAI_COMPAT_PROFILE;

fn assert_openai_compatible_route_available(provider: &MultiProvider, model: &str) {
    let routes = provider.model_routes();
    assert!(
        routes.iter().any(|route| {
            route.provider == "OpenAI-compatible"
                && matches!(
                    route.api_method.as_str(),
                    "openai-compatible" | "openai-compatible:openai-compatible"
                )
                && route.model == model
                && route.available
        }),
        "configured OpenAI-compatible model should be immediately visible after API-key setup; routes: {routes:?}"
    );
}

#[test]
fn openai_compatible_api_key_setup_makes_configured_model_route_available() {
    with_clean_provider_test_env(|| {
        save_test_openai_compatible_login_config("glm-test-login-flow");

        assert!(crate::auth::openai_compatible_profile_is_configured(
            OPENAI_COMPAT_PROFILE
        ));

        let provider = MultiProvider::new();
        assert_openai_compatible_route_available(&provider, "glm-test-login-flow");

        provider
            .set_model_on_openai_compatible_profile(
                crate::provider_catalog::OPENAI_COMPAT_PROFILE,
                "glm-test-login-flow",
            )
            .expect("configured OpenAI-compatible model should select without requiring another provider login");

        assert_eq!(provider.model(), "glm-test-login-flow");
    });
}

#[test]
fn openai_compatible_api_key_setup_survives_process_restart_without_relogin() {
    with_clean_provider_test_env(|| {
        save_test_openai_compatible_login_config("restart-visible-model");

        clear_openai_compatible_runtime_env();

        let resolved = crate::provider_catalog::resolve_openai_compatible_profile(
            crate::provider_catalog::OPENAI_COMPAT_PROFILE,
        );
        assert_eq!(
            resolved.api_base,
            "https://example-openai-compatible.test/v1"
        );
        assert_eq!(
            resolved.default_model.as_deref(),
            Some("restart-visible-model")
        );
        assert!(crate::auth::openai_compatible_profile_is_configured(
            OPENAI_COMPAT_PROFILE
        ));

        let provider = MultiProvider::new();
        assert_openai_compatible_route_available(&provider, "restart-visible-model");
        provider
            .set_model_on_openai_compatible_profile(
                crate::provider_catalog::OPENAI_COMPAT_PROFILE,
                "restart-visible-model",
            )
            .expect("saved credentials should be selectable after a fresh process restart");
        assert_eq!(provider.model(), "restart-visible-model");
    });
}

#[test]
fn catalog_refresh_reaches_every_runtime_slot_and_compatible_profile() {
    #[derive(Clone, Default)]
    struct CatalogProbe {
        prefetches: Arc<std::sync::atomic::AtomicUsize>,
        forced: Arc<std::sync::atomic::AtomicUsize>,
        fail: Arc<std::sync::atomic::AtomicBool>,
        discovered: Arc<std::sync::atomic::AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl Provider for CatalogProbe {
        async fn complete(
            &self,
            _: &[Message],
            _: &[ToolDefinition],
            _: &str,
            _: Option<&str>,
        ) -> Result<EventStream> {
            unreachable!("catalog refresh must not complete a prompt")
        }
        fn name(&self) -> &str {
            "catalog-probe"
        }
        fn model(&self) -> String {
            "static-fallback".into()
        }
        fn fork(&self) -> Arc<dyn Provider> {
            Arc::new(self.clone())
        }
        fn available_models_display(&self) -> Vec<String> {
            let discovered = self.discovered.load(std::sync::atomic::Ordering::SeqCst);
            vec![format!("{}-{discovered}", self.model())]
        }
        async fn prefetch_models(&self) -> Result<()> {
            self.prefetches
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        async fn refresh_model_catalog(&self) -> Result<ModelCatalogRefreshSummary> {
            self.forced
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("probe catalog unavailable");
            }
            self.discovered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ModelCatalogRefreshSummary::default())
        }
    }

    with_clean_provider_test_env(|| {
        let runtime = enter_test_runtime();
        let _enter = runtime.enter();
        let provider = test_multi_provider_with_openai();
        let slots = [
            ("anthropic", &provider.anthropic),
            ("openai", &provider.openai),
            ("openrouter", &provider.openrouter),
            ("copilot", &provider.copilot_api),
            ("antigravity", &provider.antigravity),
            ("gemini", &provider.gemini),
            ("cursor", &provider.cursor),
        ];
        let mut probes = Vec::new();
        for (name, slot) in slots {
            let probe = Arc::new(CatalogProbe::default());
            *slot.write().unwrap() = Some(probe.clone());
            probes.push((name, probe));
        }
        for id in [GROK_BUILD_PROFILE_ID, "custom-endpoint"] {
            let probe = Arc::new(CatalogProbe::default());
            ProviderRegistry::new(&provider).install_compatible_profile(id, probe.clone());
            probes.push((id, probe));
        }
        runtime.block_on(provider.prefetch_models()).unwrap();
        runtime.block_on(provider.refresh_model_catalog()).unwrap();
        for (name, probe) in &probes {
            assert_eq!(
                probe.prefetches.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "startup must prefetch {name} exactly once"
            );
            assert_eq!(
                probe.forced.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "manual refresh must honor {name}'s force-refresh override"
            );
        }
        // A compatible endpoint is not the real OpenRouter runtime. An
        // optional OpenRouter failure must not fail the active profile refresh.
        *provider.active.write().unwrap() = ActiveProvider::OpenRouter;
        ProviderRegistry::new(&provider).set_active_compatible_profile(GROK_BUILD_PROFILE_ID);
        assert_eq!(
            provider.fork_model_switch_request(ActiveProvider::OpenRouter, "grok-99.10"),
            "grok-build:grok-99.10"
        );
        let fork = provider.fork();
        assert_eq!(fork.model(), "static-fallback");
        let real_openrouter = &probes
            .iter()
            .find(|(name, _)| *name == "openrouter")
            .unwrap()
            .1;
        real_openrouter
            .fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
        runtime.block_on(provider.refresh_model_catalog()).unwrap();
        let active = &probes
            .iter()
            .find(|(name, _)| *name == GROK_BUILD_PROFILE_ID)
            .unwrap()
            .1;
        active.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        let error = runtime.block_on(fork.refresh_model_catalog()).unwrap_err();
        assert!(
            error.to_string().contains(GROK_BUILD_PROFILE_ID),
            "fork must keep the subscription, not remap it to the real OpenRouter key"
        );
        let generation_before = catalog_generation();
        let error = runtime
            .block_on(provider.refresh_model_catalog())
            .unwrap_err();
        assert!(error.to_string().contains(GROK_BUILD_PROFILE_ID));
        assert!(
            catalog_generation() > generation_before,
            "partial success must invalidate route memos even when the active catalog fails"
        );

        // Every upstream failing changes nothing, so this instance's route
        // memo must survive. Invalidating it on each failed attempt made every
        // subscribed client rebuild routes in a loop while upstreams flapped.
        for (_, probe) in &probes {
            probe.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        provider.model_routes();
        assert!(provider.routes_memo.lock().unwrap().is_some());
        assert!(runtime.block_on(provider.refresh_catalogs(true)).is_err());
        assert!(runtime.block_on(provider.refresh_catalogs(false)).is_ok());
        assert!(
            provider.routes_memo.lock().unwrap().is_some(),
            "a refresh that changed no catalog must not invalidate route memos"
        );
    });
}

/// Rendering the route catalog must never schedule network work.
///
/// Regression guard for the "spawning a session refetches every provider
/// catalog" bug: route building used to schedule a background `/models` fetch
/// for each stale or missing profile cache, so every session attach and picker
/// open fanned out dozens of HTTP requests. Refresh cadence now belongs solely
/// to the background catalog scheduler.
#[test]
fn building_direct_profile_routes_does_not_schedule_catalog_refreshes() {
    with_clean_provider_test_env(|| {
        let runtime = enter_test_runtime();
        runtime.block_on(async {
            crate::provider_catalog::save_env_value_to_env_file(
                "OPENROUTER_API_KEY",
                "openrouter.env",
                Some("sk-test-openrouter"),
            )
            .expect("save openrouter key");

            jcode_provider_openrouter_runtime::reset_profile_catalog_refresh_tracker_for_tests();

            for profile in crate::provider_catalog::openai_compatible_profiles()
                .iter()
                .copied()
            {
                let _ = super::direct_openai_compatible_profile_routes(profile);
            }

            // If route building had scheduled refreshes, the profile tracker
            // would have recorded attempts, and this direct call for the
            // standard OpenRouter namespace would be throttled/in-flight.
            assert!(
                openrouter::maybe_schedule_standard_openrouter_catalog_refresh(
                    "unit test post-render scheduling"
                ),
                "route building must leave the refresh tracker untouched"
            );
        });
    });
}

/// The scheduler's staleness predicate must treat a missing or mismatched
/// cache as needing a refresh, so the sweeper actually populates cold caches.
#[test]
fn profile_catalog_cache_needs_refresh_for_missing_cache() {
    with_clean_provider_test_env(|| {
        let profile = crate::provider_catalog::openai_compatible_profiles()
            .first()
            .copied()
            .expect("at least one OpenAI-compatible profile is defined");
        assert!(
            crate::provider::catalog_scheduler::profile_catalog_cache_needs_refresh(profile),
            "a missing catalog cache must be reported as needing a refresh"
        );
    });
}

#[test]
fn api_key_binding_reaches_only_the_active_compatible_profile() {
    #[derive(Clone, Default)]
    struct KeyProbe {
        label: Arc<std::sync::Mutex<Option<Option<String>>>>,
    }
    #[async_trait::async_trait]
    impl Provider for KeyProbe {
        async fn complete(
            &self,
            _: &[Message],
            _: &[ToolDefinition],
            _: &str,
            _: Option<&str>,
        ) -> Result<EventStream> {
            unreachable!("binding a key must not complete a prompt")
        }
        fn name(&self) -> &str {
            "key-probe"
        }
        fn model(&self) -> String {
            "m".into()
        }
        fn fork(&self) -> Arc<dyn Provider> {
            Arc::new(self.clone())
        }
        fn set_api_key_account(&self, label: Option<&str>) -> Result<()> {
            *self.label.lock().unwrap() = Some(label.map(str::to_string));
            Ok(())
        }
        fn serving_api_key_account(&self) -> Option<String> {
            self.label
                .lock()
                .unwrap()
                .clone()
                .flatten()
                .map(|label| format!("probe:{label}"))
        }
    }

    with_clean_provider_test_env(|| {
        let provider = test_multi_provider_with_openai();
        let probe = Arc::new(KeyProbe::default());
        ProviderRegistry::new(&provider).install_compatible_profile("probe", probe.clone());
        ProviderRegistry::new(&provider).set_active_compatible_profile("probe");

        *provider.active.write().unwrap() = ActiveProvider::OpenAI;
        assert!(provider.set_api_key_account(Some("second")).is_err());
        assert_eq!(provider.serving_api_key_account(), None);
        assert_eq!(*probe.label.lock().unwrap(), None);

        *provider.active.write().unwrap() = ActiveProvider::OpenRouter;
        provider.set_api_key_account(Some("second")).unwrap();
        assert_eq!(
            provider.serving_api_key_account().as_deref(),
            Some("probe:second")
        );
        assert_eq!(*probe.label.lock().unwrap(), Some(Some("second".into())));
    });
}

/// A session that switches to a labelled-key provider with `/model` stores no
/// route, so routing identifies its account through the provider handle.
#[test]
fn the_active_compatible_profile_names_its_route_through_the_handle() {
    #[derive(Clone)]
    struct RouteProbe;
    #[async_trait::async_trait]
    impl Provider for RouteProbe {
        async fn complete(
            &self,
            _: &[Message],
            _: &[ToolDefinition],
            _: &str,
            _: Option<&str>,
        ) -> Result<EventStream> {
            unreachable!("naming a route must not complete a prompt")
        }
        fn name(&self) -> &str {
            "route-probe"
        }
        fn model(&self) -> String {
            "m".into()
        }
        fn fork(&self) -> Arc<dyn Provider> {
            Arc::new(self.clone())
        }
        fn direct_openai_compatible_route_parts(&self) -> Option<(String, String, String)> {
            Some((
                "Probe".into(),
                "openai-compatible:probe".into(),
                "https://probe.test/v1".into(),
            ))
        }
    }

    with_clean_provider_test_env(|| {
        let provider = test_multi_provider_with_openai();
        ProviderRegistry::new(&provider).install_compatible_profile("probe", Arc::new(RouteProbe));
        ProviderRegistry::new(&provider).set_active_compatible_profile("probe");

        *provider.active.write().unwrap() = ActiveProvider::OpenAI;
        assert_eq!(provider.direct_openai_compatible_route_parts(), None);

        *provider.active.write().unwrap() = ActiveProvider::OpenRouter;
        assert_eq!(
            provider
                .direct_openai_compatible_route_parts()
                .map(|(_, api_method, _)| api_method)
                .as_deref(),
            Some("openai-compatible:probe")
        );
    });
}
