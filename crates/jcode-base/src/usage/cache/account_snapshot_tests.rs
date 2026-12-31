use super::*;
use crate::usage::{MultiAccountProviderKind, OpenAIUsageWindow};

#[test]
fn persisted_routing_hydration_honors_resets_and_never_replaces_live_usage() {
    let _guard = crate::storage::lock_test_env();
    let dir = tempfile::tempdir().unwrap();
    struct Restore(Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => crate::env::set_var("JCODE_HOME", value),
                None => crate::env::remove_var("JCODE_HOME"),
            }
        }
    }
    let _restore = Restore(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", dir.path());
    for (label, reset) in [
        ("hydrate-future", "2999-01-01T00:00:00Z"),
        ("hydrate-reset", "2020-01-01T00:00:00Z"),
        ("hydrate-invalid", "invalid"),
        ("hydrate-live", "2999-01-01T00:00:00Z"),
    ] {
        super::super::disk_cache::store_success(
            &format!("label:{label}"),
            &UsageData {
                seven_day: 1.0,
                seven_day_resets_at: Some(reset.into()),
                ..Default::default()
            },
        );
    }
    let live = UsageData {
        seven_day: 0.2,
        fetched_at: Some(Instant::now()),
        ..Default::default()
    };
    store_anthropic_usage("label:hydrate-live".into(), live.clone());
    hydrate_persisted_account_usage();
    let mut cache = anthropic_usage_cache().lock().unwrap();
    assert!(anthropic_known_exhausted(&cache["label:hydrate-future"]));
    assert!(!cache.contains_key("label:hydrate-reset"));
    assert!(!cache.contains_key("label:hydrate-invalid"));
    assert_eq!(cache["label:hydrate-live"].seven_day, live.seven_day);
    for label in [
        "hydrate-future",
        "hydrate-reset",
        "hydrate-invalid",
        "hydrate-live",
    ] {
        cache.remove(&format!("label:{label}"));
    }
}

#[test]
fn stale_samples_stay_exhausted_until_their_window_resets() {
    let future = (chrono::Utc::now() + chrono::Duration::days(6)).to_rfc3339();
    let past = (chrono::Utc::now() - chrono::Duration::minutes(1)).to_rfc3339();
    let old = Instant::now()
        .checked_sub(std::time::Duration::from_secs(70 * 60))
        .unwrap();
    let window = |ratio: f32, reset: &str| OpenAIUsageWindow {
        name: "7d".into(),
        usage_ratio: ratio,
        resets_at: Some(reset.to_string()),
    };
    let openai = OpenAIUsageData {
        seven_day: Some(window(1.0, &future)),
        hard_limit_reached: true,
        fetched_at: Some(old),
        ..Default::default()
    };
    assert!(openai.is_stale());
    assert!(openai_known_exhausted(&openai));
    let rolled = OpenAIUsageData {
        seven_day: Some(window(1.0, &past)),
        ..openai.clone()
    };
    assert!(!openai_known_exhausted(&rolled));
    let soft = OpenAIUsageData {
        hard_limit_reached: false,
        ..openai.clone()
    };
    assert!(!openai_known_exhausted(&soft));
    let funded = OpenAIUsageData {
        credit_overage: true,
        ..openai.clone()
    };
    assert!(!openai_known_exhausted(&funded));
    assert_eq!(openai_exhaustion_reset(&funded), None);
    let headroom = OpenAIUsageData {
        seven_day: Some(window(0.4, &future)),
        ..openai
    };
    assert!(!openai_known_exhausted(&headroom));

    let anthropic = UsageData {
        five_hour: 1.0,
        five_hour_resets_at: Some((chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339()),
        seven_day: 0.2,
        fetched_at: Some(old),
        last_success_at: Some(old),
        ..Default::default()
    };
    assert!(anthropic_known_exhausted(&anthropic));
    let errored = UsageData {
        last_error: Some("HTTP 429".into()),
        ..anthropic.clone()
    };
    assert!(anthropic_known_exhausted(&errored));
    let reset = UsageData {
        five_hour_resets_at: Some(past),
        ..anthropic
    };
    assert!(!anthropic_known_exhausted(&reset));
    assert!(!anthropic_known_exhausted(&UsageData::default()));
}

#[test]
fn anthropic_keys_share_saved_identity_without_exposing_token_prefixes() {
    let token = "shared-prefix-20chars-account-a";
    let accounts = [("saved-a", token)];
    let key = |label| anthropic_usage_cache_key_with_accounts(token, label, accounts.into_iter());
    assert_eq!(key(Some("saved-a")), "label:saved-a");
    assert_eq!(key(None), key(Some("saved-a")));
    assert_eq!(key(Some("default")), key(None));
    let unknown = anthropic_usage_cache_key_with_accounts(token, None, std::iter::empty());
    let other = anthropic_usage_cache_key_with_accounts(
        "shared-prefix-20chars-account-b",
        None,
        std::iter::empty(),
    );
    assert_ne!(unknown, other);
    assert!(unknown.starts_with("token:sha256:"));
    assert!(!unknown.contains("shared-prefix"));
    assert_eq!(
        unknown,
        anthropic_usage_cache_key_with_accounts(token, Some("default"), std::iter::empty())
    );
}

#[test]
fn anthropic_snapshot_either_shared_window_exhausted_and_errors_unknown() {
    for (five_hour, seven_day, expected) in [
        (1.0, 0.2, true),
        (0.2, 1.0, true),
        (1.0, 1.0, true),
        (0.2, 0.3, false),
    ] {
        let mut usage = UsageData {
            five_hour,
            seven_day,
            fetched_at: Some(Instant::now()),
            ..Default::default()
        };
        let snapshot = anthropic_snapshot_from_usage("scope".into(), None, &usage);
        assert_eq!(snapshot.exhausted, expected);
        assert_eq!(snapshot.five_hour_ratio, Some(five_hour));
        assert_eq!(snapshot.seven_day_ratio, Some(seven_day));
        usage.last_error = Some("transport failed".into());
        let unknown = anthropic_snapshot_from_usage("scope".into(), None, &usage);
        assert!(!unknown.exhausted);
        assert!(unknown.five_hour_ratio.is_none());
        assert!(unknown.seven_day_ratio.is_none());
        assert!(unknown.error.is_some());
    }
}

#[test]
fn cached_account_snapshot_is_scoped_fresh_and_nonblocking() {
    let _shared = lock_usage_cache_tests();
    let label = "router-cache-only-test";
    let key = format!("label:{label}");
    let provider = MultiAccountProviderKind::Anthropic;
    let data = UsageData {
        five_hour: 0.42,
        fetched_at: Some(Instant::now()),
        ..Default::default()
    };
    store_anthropic_usage(key.clone(), data.clone());
    let snapshot = cached_account_usage_snapshot(provider, label).unwrap();
    assert_eq!(snapshot.five_hour_ratio, Some(0.42));
    assert_eq!(snapshot.label, label);
    assert!(cached_account_usage_snapshot(provider, "router-other-account").is_none());
    assert!(cached_account_usage_status_snapshot(provider, "router-other-account").is_none());
    assert!(cached_account_usage_status_snapshot(provider, " ").is_none());
    assert!(cached_account_usage_snapshot(MultiAccountProviderKind::OpenAI, label).is_none());
    {
        let _guard = anthropic_usage_cache().lock().unwrap();
        assert!(cached_account_usage_snapshot(provider, label).is_none());
        assert!(cached_account_usage_status_snapshot(provider, label).is_none());
    }
    store_anthropic_usage(
        key.clone(),
        UsageData {
            fetched_at: Some(
                Instant::now()
                    - super::super::ANTHROPIC_CACHE_DURATION
                    - std::time::Duration::from_secs(1),
            ),
            ..data.clone()
        },
    );
    assert!(cached_account_usage_snapshot(provider, label).is_none());
    assert!(cached_account_usage_status_snapshot(provider, label).is_none());
    store_anthropic_usage(
        key.clone(),
        UsageData {
            last_error: Some("unavailable".into()),
            last_success_at: Some(Instant::now()),
            five_hour_resets_at: Some(
                (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
            ),
            ..data
        },
    );
    assert!(cached_account_usage_snapshot(provider, label).is_none());
    let stale = cached_account_usage_status_snapshot(provider, label).unwrap();
    assert_eq!(stale.error.as_deref(), Some("unavailable"));
    assert_eq!(stale.five_hour_ratio, Some(0.42));
    assert!(!stale.exhausted);
    anthropic_usage_cache().lock().unwrap().remove(&key);
}

#[test]
fn pool_prefers_fresh_quota_within_priority_tier() {
    let _shared = lock_usage_cache_tests();
    use crate::auth::account_pool::AccountPool;
    let unknown = "claude:quota-order-unknown".to_string();
    let healthy = "claude:quota-order-healthy".to_string();
    let lower = "claude:quota-order-lower".to_string();
    let mut pool = AccountPool {
        members: vec![unknown.clone(), healthy.clone(), lower.clone()],
        ..Default::default()
    };
    pool.set_priority(&unknown, 0);
    pool.set_priority(&healthy, 0);
    pool.set_priority(&lower, 1);
    let key = "label:quota-order-healthy".to_string();
    let data = UsageData {
        five_hour: 0.2,
        fetched_at: Some(Instant::now()),
        ..Default::default()
    };
    store_anthropic_usage(key.clone(), data.clone());
    assert_eq!(
        pool.ordered_members(),
        vec![healthy.clone(), unknown.clone(), lower.clone()]
    );
    let accounts = pool
        .members
        .iter()
        .map(|key| (key.clone(), true))
        .collect::<Vec<_>>();
    assert_eq!(pool.partition(&accounts).0[0], healthy);
    assert_eq!(
        pool.rotation(
            "claude",
            Some("quota-order-lower"),
            &[
                "quota-order-unknown".into(),
                "quota-order-healthy".into(),
                "quota-order-lower".into()
            ]
        )[0],
        "quota-order-healthy"
    );
    pool.set_priority(&healthy, 1);
    assert_eq!(pool.ordered_members()[0], unknown);
    pool.set_priority(&healthy, 0);
    for data in [
        UsageData {
            last_error: Some("HTTP 429".into()),
            ..data.clone()
        },
        UsageData {
            fetched_at: Some(
                Instant::now()
                    - super::super::ANTHROPIC_CACHE_DURATION
                    - std::time::Duration::from_secs(1),
            ),
            ..data.clone()
        },
        UsageData {
            five_hour: 1.0,
            seven_day: 1.0,
            ..data.clone()
        },
    ] {
        store_anthropic_usage(key.clone(), data);
        assert_eq!(pool.ordered_members()[0], unknown);
    }
    pool.excluded.push(healthy.clone());
    assert!(!pool.ordered_members().contains(&healthy));
    anthropic_usage_cache().lock().unwrap().remove(&key);
}
