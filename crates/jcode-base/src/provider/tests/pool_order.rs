use super::*;

#[test]
fn available_earlier_account_precedes_metered_route_after_work_exhaustion() {
    with_clean_provider_test_env(|| {
        enter_test_runtime().block_on(async {
            let provider = test_multi_provider_with_openai();
            let personal =
                auth::codex::upsert_account_from_tokens("personal", "a", "ra", None, None).unwrap();
            let work =
                auth::codex::upsert_account_from_tokens("work", "b", "rb", None, None).unwrap();
            bind_fixture_account(&provider, &Arc::new(Mutex::new(Vec::new())), &work, &[]);
            models::persist_openai_model_catalog_for_scope(
                &personal,
                &models::OpenAIModelCatalog {
                    available_models: vec!["gpt-5.4".into()],
                    ..Default::default()
                },
            );
            let mut pool = crate::auth::account_pool::AccountPool {
                members: vec![
                    format!("openai:{personal}"),
                    format!("openai:{work}"),
                    "openai-api".into(),
                ],
                ..Default::default()
            };
            for key in pool.members.clone() {
                pool.set_priority(&key, 0);
            }
            pool.save().unwrap();
            let prompt = provider
                .cross_provider_pool_prompt(
                    ActiveProvider::OpenAI,
                    ActiveProvider::OpenAI,
                    "OAuth usage exhausted".into(),
                    0,
                    0,
                )
                .expect("available pooled credential");
            assert_eq!(
                prompt.target_route,
                Some(format!("openai-oauth@{personal}:gpt-5.4"))
            );
        });
    });
}

#[test]
fn pool_order_can_choose_explicit_api_before_same_vendor_oauth() {
    with_clean_provider_test_env(|| {
        enter_test_runtime().block_on(async {
            let (provider, attempts, _cleanup) = account_routing_fixture(&[]);
            bind_fixture_account(
                &provider,
                &attempts,
                "openai-otter",
                &[("openai-otter", "429 quota exhausted")],
            );
            let mut pool = crate::auth::account_pool::AccountPool::load();
            pool.members.insert(1, "openai-api".into());
            // Explicit priority may opt a metered identity ahead of subscriptions.
            pool.set_priority("openai-api", 0);
            pool.save().unwrap();
            let error = provider
                .complete(&[], &[], "system", None)
                .await
                .err()
                .unwrap();
            let prompt = parse_failover_prompt_message(&error.to_string()).unwrap();
            let route = prompt.target_route.unwrap();
            assert!(
                route.starts_with("openai-api:"),
                "exact metered identity should follow configured order: {route}"
            );
            assert!(MultiProvider::is_failover_route_pool_approved(&route));
            assert_eq!(*attempts.lock().unwrap(), ["openai-otter"]);
            pool.members.retain(|key| key != "openai-api");
            pool.excluded.push("openai-api".into());
            pool.save().unwrap();
            assert!(!MultiProvider::is_failover_route_pool_approved(&route));
            let error = provider
                .complete(&[], &[], "system", None)
                .await
                .err()
                .unwrap();
            let prompt = parse_failover_prompt_message(&error.to_string()).unwrap();
            assert_eq!(
                prompt.target_route.as_deref(),
                Some("openai-oauth@openai-fox:gpt-5.4")
            );
            assert_eq!(*attempts.lock().unwrap(), ["openai-otter"]);
        });
    });
}
