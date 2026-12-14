use super::*;

#[test]
fn openrouter_rejected_key_is_reported_but_rate_limits_are_not_credentials() {
    use reqwest::StatusCode;
    let rejected =
        super::provider_fetch::openrouter_rejected_key([StatusCode::OK, StatusCode::UNAUTHORIZED])
            .expect("a 401 names the rejected key");
    assert!(rejected.contains("rejected"), "{rejected}");
    assert!(
        super::provider_fetch::openrouter_rejected_key([StatusCode::FORBIDDEN, StatusCode::OK])
            .is_some()
    );
    for status in [StatusCode::OK, StatusCode::TOO_MANY_REQUESTS] {
        assert!(
            super::provider_fetch::openrouter_rejected_key([status]).is_none(),
            "{status}"
        );
    }
}

#[test]
fn codex_response_headers_parse_both_windows_without_fabricating_missing_values() {
    let mut headers = reqwest::header::HeaderMap::new();
    for (key, value) in [
        ("x-codex-primary-used-percent", "37"),
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-primary-reset-at", "2000000000"),
        ("x-codex-secondary-used-percent", "94"),
        ("x-codex-secondary-window-minutes", "10080"),
        ("x-codex-secondary-reset-at", "2000100000"),
    ] {
        headers.insert(key, value.parse().unwrap());
    }
    let windows = super::openai_response::parse_headers(&headers);
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].name, "5-hour window");
    assert_eq!(windows[0].usage_percent, 37.0);
    assert_eq!(windows[1].name, "7-day window");
    assert_eq!(windows[1].usage_percent, 94.0);
    headers.remove("x-codex-primary-used-percent");
    assert_eq!(super::openai_response::parse_headers(&headers).len(), 1);
    headers.insert("x-codex-secondary-used-percent", "NaN".parse().unwrap());
    assert!(super::openai_response::parse_headers(&headers).is_empty());
}

#[test]
fn codex_cache_key_never_contains_token_prefix() {
    let token = "fixture-secret-token-never-log";
    let key = openai_usage_cache_key(token, None);
    assert!(key.starts_with("token:sha256:"));
    assert!(!key.contains("fixture-secret"));
}

#[test]
fn codex_response_headers_reach_account_cache() {
    let _shared = super::cache::lock_usage_cache_tests();
    let label = "fixture-codex-response-cache";
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("x-codex-primary-used-percent", "42".parse().unwrap());
    headers.insert("x-codex-primary-window-minutes", "300".parse().unwrap());
    record_openai_response_limits(
        "fixture",
        Some(label),
        &headers,
        openai_response_generation(),
    );
    let snapshot = cached_account_usage_snapshot(MultiAccountProviderKind::OpenAI, label).unwrap();
    assert_eq!(snapshot.five_hour_ratio, Some(0.42));
    assert_eq!(snapshot.seven_day_ratio, None);
}

#[test]
fn test_usage_data_default() {
    let data = UsageData::default();
    assert!(data.is_stale());
    assert_eq!(data.five_hour_percent(), "0%");
    assert_eq!(data.seven_day_percent(), "0%");
}

#[test]
fn test_usage_percent_format() {
    let data = UsageData {
        five_hour: 0.42,
        seven_day: 0.156,
        ..Default::default()
    };
    assert_eq!(data.five_hour_percent(), "42%");
    assert_eq!(data.seven_day_percent(), "16%");
}

#[test]
fn test_humanize_key() {
    assert_eq!(humanize_key("five_hour"), "Five Hour");
    assert_eq!(humanize_key("seven_day_opus"), "Seven Day Opus");
    assert_eq!(humanize_key("plan"), "Plan");
}

#[test]
fn test_get_sync_without_runtime_does_not_panic() {
    let result = std::panic::catch_unwind(get_sync);
    assert!(
        result.is_ok(),
        "get_sync should not require a Tokio runtime"
    );
}

#[test]
fn test_get_openai_usage_sync_without_runtime_does_not_panic() {
    let result = std::panic::catch_unwind(get_openai_usage_sync);
    assert!(
        result.is_ok(),
        "get_openai_usage_sync should not require a Tokio runtime"
    );
}

#[test]
fn test_usage_data_becomes_stale_when_reset_time_has_passed() {
    let data = UsageData {
        five_hour: 0.42,
        five_hour_resets_at: Some("2020-01-01T00:00:00Z".to_string()),
        fetched_at: Some(Instant::now()),
        ..Default::default()
    };

    assert!(
        data.is_stale(),
        "usage data should refresh once a reset window has passed"
    );
}

#[test]
fn test_anthropic_error_backoff_survives_expired_last_good_windows() {
    for (error, ttl) in [
        (
            "Usage API error (429 Too Many Requests)",
            RATE_LIMIT_BACKOFF,
        ),
        ("Usage probe timed out", ERROR_BACKOFF),
    ] {
        let mut data = UsageData {
            five_hour: 0.7,
            five_hour_resets_at: Some("2020-01-01T00:00:00Z".into()),
            model_scoped: vec![ModelScopedUsageWindow {
                model_name: "Fable".into(),
                utilization: 0.9,
                resets_at: Some("2020-01-01T00:00:00Z".into()),
            }],
            fetched_at: Some(Instant::now()),
            last_error: Some(error.into()),
            ..Default::default()
        };
        assert!(
            !data.is_stale(),
            "expired last-good data must not bypass error backoff"
        );
        let display = data.display_snapshot();
        assert_eq!(display.five_hour, 0.0);
        assert!(display.last_error.is_some());
        data.fetched_at = Some(Instant::now() - ttl - Duration::from_secs(1));
        assert!(data.is_stale(), "expired error backoff must allow retry");
        data.fetched_at = None;
        assert!(data.is_stale());
    }
}

#[test]
fn test_openai_usage_data_becomes_stale_when_reset_time_has_passed() {
    let data = OpenAIUsageData {
        five_hour: Some(OpenAIUsageWindow {
            name: "5-hour".to_string(),
            usage_ratio: 0.42,
            resets_at: Some("2020-01-01T00:00:00Z".to_string()),
        }),
        fetched_at: Some(Instant::now()),
        ..Default::default()
    };

    assert!(
        data.is_stale(),
        "OpenAI usage data should refresh once a reset window has passed"
    );
}

#[test]
fn test_usage_data_display_snapshot_clears_passed_reset_window() {
    let data = UsageData {
        five_hour: 0.73,
        five_hour_resets_at: Some("2020-01-01T00:00:00Z".to_string()),
        seven_day: 0.41,
        seven_day_resets_at: Some("3020-01-01T00:00:00Z".to_string()),
        fetched_at: Some(Instant::now()),
        ..Default::default()
    };

    let snapshot = data.display_snapshot();
    assert_eq!(snapshot.five_hour, 0.0);
    assert!(snapshot.five_hour_resets_at.is_none());
    assert_eq!(snapshot.seven_day, 0.41);
    assert_eq!(
        snapshot.seven_day_resets_at.as_deref(),
        Some("3020-01-01T00:00:00Z")
    );
}

#[test]
fn test_openai_usage_data_display_snapshot_clears_passed_reset_window() {
    let data = OpenAIUsageData {
        five_hour: Some(OpenAIUsageWindow {
            name: "5-hour".to_string(),
            usage_ratio: 0.88,
            resets_at: Some("2020-01-01T00:00:00Z".to_string()),
        }),
        seven_day: Some(OpenAIUsageWindow {
            name: "7-day".to_string(),
            usage_ratio: 0.31,
            resets_at: Some("3020-01-01T00:00:00Z".to_string()),
        }),
        hard_limit_reached: true,
        fetched_at: Some(Instant::now()),
        ..Default::default()
    };

    let snapshot = data.display_snapshot();
    assert_eq!(
        snapshot.five_hour.as_ref().map(|w| w.usage_ratio),
        Some(0.0)
    );
    assert_eq!(
        snapshot
            .five_hour
            .as_ref()
            .and_then(|w| w.resets_at.as_deref()),
        None
    );
    assert_eq!(
        snapshot.seven_day.as_ref().map(|w| w.usage_ratio),
        Some(0.31)
    );
    assert!(!snapshot.hard_limit_reached);
}

#[test]
fn test_provider_usage_cache_is_not_fresh_after_reset_boundary() {
    let report = ProviderUsage {
        provider_name: "OpenAI".to_string(),
        limits: vec![UsageLimit {
            name: "5-hour window".to_string(),
            usage_percent: 100.0,
            resets_at: Some("2020-01-01T00:00:00Z".to_string()),
        }],
        ..Default::default()
    };

    assert!(!provider_usage_cache_is_fresh(
        Instant::now(),
        Instant::now(),
        &report,
    ));
}

#[test]
fn test_mask_email_censors_local_part() {
    assert_eq!(mask_email("jeremyh1@uw.edu"), "j***1@uw.edu");
    assert_eq!(mask_email("ab@example.com"), "a*@example.com");
}

#[test]
fn usage_bars_fill_with_what_is_used_and_say_which_way_the_number_reads() {
    // Info-widget convention: the bar always fills with usage; the word follows
    // `display.usage_display`, `left` by default.
    let bar = format_usage_bar(10.0, 10, false);
    assert!(bar.starts_with("█░░░░░░░░░ "), "{bar}");
    assert!(bar.ends_with("90% left"), "{bar}");
    let bar = format_usage_bar(10.0, 10, true);
    assert!(bar.starts_with("█░░░░░░░░░ "), "{bar}");
    assert!(bar.ends_with("10% used"), "{bar}");
    assert_eq!(usage_reading(100.0, false), "0% left");
    assert_eq!(
        usage_reading(89.6, false),
        "10% left",
        "rounded on the used side"
    );
    assert_eq!(usage_reading(150.0, true), "100% used");
}

#[test]
fn account_summary_words_each_window_in_the_configured_direction() {
    let snapshot = AccountUsageSnapshot {
        additional_windows: Vec::new(),
        label: "primary".into(),
        email: None,
        exhausted: false,
        primary_label: Some("5h".into()),
        five_hour_ratio: Some(0.10),
        secondary_label: None,
        seven_day_ratio: None,
        resets_at: None,
        error: None,
    };
    assert_eq!(snapshot.summary_with(false), "5h 90% left");
    assert_eq!(snapshot.summary_with(true), "5h 10% used");
}

#[test]
fn test_format_reset_time_past() {
    assert_eq!(format_reset_time("2020-01-01T00:00:00Z"), "now");
}

#[test]
fn test_format_reset_time_under_one_minute_rounds_up() {
    let timestamp = (chrono::Utc::now() + chrono::TimeDelta::seconds(30)).to_rfc3339();
    assert_eq!(format_reset_time(&timestamp), "1m");
}

#[test]
fn test_format_reset_time_uses_days_for_long_windows() {
    let timestamp =
        (chrono::Utc::now() + chrono::TimeDelta::hours(109) + chrono::TimeDelta::minutes(5))
            .to_rfc3339();
    assert_eq!(format_reset_time(&timestamp), "4d 13h");
}

#[test]
fn test_classify_openai_limits_recognizes_five_weekly_and_spark() {
    let limits = vec![
        UsageLimit {
            name: "Codex 5h".to_string(),
            usage_percent: 25.0,
            resets_at: Some("2026-01-01T00:00:00Z".to_string()),
        },
        UsageLimit {
            name: "Codex 1w".to_string(),
            usage_percent: 50.0,
            resets_at: Some("2026-01-07T00:00:00Z".to_string()),
        },
        UsageLimit {
            name: "Codex Spark".to_string(),
            usage_percent: 75.0,
            resets_at: Some("2026-01-02T00:00:00Z".to_string()),
        },
    ];

    let classified = openai_helpers::classify_openai_limits(&limits);

    assert_eq!(
        classified.five_hour.as_ref().map(|w| w.usage_ratio),
        Some(0.25)
    );
    assert_eq!(
        classified.seven_day.as_ref().map(|w| w.usage_ratio),
        Some(0.5)
    );
    assert_eq!(classified.spark.as_ref().map(|w| w.usage_ratio), Some(0.75));
}

#[test]
fn test_classify_openai_limits_does_not_duplicate_weekly_window() {
    let limits = vec![
        UsageLimit {
            name: "Codex weekly".to_string(),
            usage_percent: 25.0,
            resets_at: Some("2026-01-07T00:00:00Z".to_string()),
        },
        UsageLimit {
            name: "Codex 7-day window".to_string(),
            usage_percent: 50.0,
            resets_at: Some("2026-01-14T00:00:00Z".to_string()),
        },
    ];

    let classified = openai_helpers::classify_openai_limits(&limits);

    assert_eq!(
        classified
            .seven_day
            .as_ref()
            .map(|window| window.name.as_str()),
        Some("Codex weekly")
    );
    assert_eq!(
        classified
            .five_hour
            .as_ref()
            .map(|window| window.name.as_str()),
        Some("Codex 7-day window")
    );
}

#[test]
fn test_parse_usage_percent_supports_used_limit_shape() {
    let mut obj = serde_json::Map::new();
    obj.insert("used".to_string(), serde_json::json!(20));
    obj.insert("limit".to_string(), serde_json::json!(80));

    let percent = openai_helpers::parse_usage_percent_from_obj(&obj);
    assert_eq!(percent, Some(25.0));
}

#[test]
fn test_parse_usage_percent_supports_remaining_limit_shape() {
    let mut obj = serde_json::Map::new();
    obj.insert("remaining".to_string(), serde_json::json!(60));
    obj.insert("limit".to_string(), serde_json::json!(80));

    let percent = openai_helpers::parse_usage_percent_from_obj(&obj);
    assert_eq!(percent, Some(25.0));
}

#[test]
fn test_parse_usage_percent_preserves_low_percent_values() {
    let mut obj = serde_json::Map::new();
    obj.insert("used_percent".to_string(), serde_json::json!(0.06));

    let percent = openai_helpers::parse_usage_percent_from_obj(&obj);
    assert_eq!(percent, Some(0.06));
}

#[test]
fn test_parse_openai_wham_windows_preserve_low_percent_values() {
    let json = serde_json::json!({
        "rate_limit": {
            "allowed": true,
            "primary_window": {
                "used_percent": 0.06,
                "reset_at": 1_766_000_000
            },
            "secondary_window": {
                "used_percent": 0.25,
                "reset_at": 1_766_086_400
            }
        }
    });

    let parsed = openai_helpers::parse_openai_usage_payload(&json);

    assert_eq!(parsed.limits[0].usage_percent, 0.06);
    assert_eq!(parsed.limits[1].usage_percent, 0.25);
}

/// A Business seat paid by credits reports no rate-limit windows at all. It is
/// not exhausted: nothing may park the login, fail it over, or hide its models
/// because a window is missing.
#[test]
fn credits_only_workspace_seat_is_not_exhausted() {
    let json: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/chatgpt_business_spend_control.json")).unwrap();
    let parsed = openai_helpers::parse_openai_usage_payload(&json);
    assert!(parsed.limits.is_empty(), "no windows are reported");
    let mut usage = openai_helpers::classify_openai_limits(&parsed.limits);
    usage.hard_limit_reached = parsed.hard_limit_reached;
    usage.credit_overage = parsed.credit_overage;
    assert!(usage.five_hour.is_none() && usage.seven_day.is_none());
    assert!(!usage.hard_limit_reached);
    assert!(!usage.exhausted());
}

#[test]
fn test_classify_openai_limits_treats_usage_limit_values_as_percent() {
    let limits = vec![UsageLimit {
        name: "5-hour window".to_string(),
        usage_percent: 0.06,
        resets_at: None,
    }];

    let classified = openai_helpers::classify_openai_limits(&limits);

    let ratio = classified
        .five_hour
        .as_ref()
        .map(|window| window.usage_ratio)
        .expect("expected 5-hour window");
    assert!((ratio - 0.0006).abs() < f32::EPSILON);
}

#[test]
fn test_usage_data_from_provider_report_treats_usage_limit_values_as_percent() {
    let report = ProviderUsage {
        provider_name: "Anthropic".to_string(),
        limits: vec![UsageLimit {
            name: "5-hour window".to_string(),
            usage_percent: 0.06,
            resets_at: None,
        }],
        ..Default::default()
    };

    let usage = usage_data_from_provider_report(&report);

    assert!((usage.five_hour - 0.0006).abs() < f32::EPSILON);
}

#[test]
fn test_provider_usage_percent_helpers_clamp_invalid_low_values() {
    assert_eq!(
        provider_fetch::usage_percent_from_used_limit(25.0, 100.0),
        25.0
    );
    assert_eq!(
        provider_fetch::usage_percent_from_used_limit(-5.0, 100.0),
        0.0
    );
    assert_eq!(provider_fetch::usage_percent_from_used_limit(5.0, 0.0), 0.0);
    assert_eq!(
        provider_fetch::usage_percent_from_remaining_limit(75.0, 100.0),
        25.0
    );
    assert_eq!(
        provider_fetch::usage_percent_from_remaining_limit(125.0, 100.0),
        0.0
    );
}

#[test]
fn anthropic_banked_status_is_explicitly_unknown_when_unavailable() {
    let mut report = ProviderUsage::default();
    provider_fetch::set_anthropic_banked_status(&mut report, None);
    assert_eq!(
        report.extra_info,
        vec![("Banked resets".into(), "Unknown".into())]
    );
    assert!(report.anthropic_banked_resets.is_none());
}

#[test]
fn test_active_anthropic_usage_report_prefers_marked_account() {
    let results = vec![
        ProviderUsage {
            provider_name: "Anthropic - work".to_string(),
            ..Default::default()
        },
        ProviderUsage {
            provider_name: "Anthropic - personal ✦".to_string(),
            ..Default::default()
        },
    ];

    let active = active_anthropic_usage_report(&results)
        .expect("expected active anthropic report to be selected");
    assert_eq!(active.provider_name, "Anthropic - personal ✦");
}

#[test]
fn test_usage_data_from_provider_report_maps_limits_and_extra_usage() {
    let report = ProviderUsage {
        provider_name: "Anthropic (Claude)".to_string(),
        limits: vec![
            UsageLimit {
                name: "5-hour window".to_string(),
                usage_percent: 25.0,
                resets_at: Some("2026-01-01T00:00:00Z".to_string()),
            },
            UsageLimit {
                name: "7-day window".to_string(),
                usage_percent: 50.0,
                resets_at: Some("2026-01-07T00:00:00Z".to_string()),
            },
            UsageLimit {
                name: "7-day Opus window".to_string(),
                usage_percent: 75.0,
                resets_at: Some("2026-01-08T00:00:00Z".to_string()),
            },
        ],
        extra_info: vec![(
            "Extra usage (long context)".to_string(),
            "enabled".to_string(),
        )],
        hard_limit_reached: false,
        openai_credit_overage: false,
        openai_reset_credits: None,
        anthropic_limit_reset: None,
        anthropic_banked_resets: None,
        error: None,
        oauth_source_key: None,
        last_used_unix_secs: None,
        ..Default::default()
    };

    let usage = usage_data_from_provider_report(&report);

    assert_eq!(usage.five_hour, 0.25);
    assert_eq!(usage.seven_day, 0.5);
    assert_eq!(usage.seven_day_opus, Some(0.75));
    assert!(usage.extra_usage_enabled);
    assert_eq!(
        usage.five_hour_resets_at.as_deref(),
        Some("2026-01-01T00:00:00Z")
    );
}

#[test]
fn test_openai_usage_data_from_provider_report_preserves_error() {
    let report = ProviderUsage {
        provider_name: "OpenAI (ChatGPT)".to_string(),
        error: Some("API error (401 Unauthorized)".to_string()),
        ..Default::default()
    };

    let usage = openai_usage_data_from_provider_report(&report);

    assert_eq!(
        usage.last_error.as_deref(),
        Some("API error (401 Unauthorized)")
    );
    assert!(usage.five_hour.is_none());
    assert!(usage.seven_day.is_none());
}

#[test]
fn test_openai_usage_data_from_provider_report_preserves_hard_limit_flag() {
    let report = ProviderUsage {
        provider_name: "OpenAI (ChatGPT)".to_string(),
        hard_limit_reached: true,
        limits: vec![UsageLimit {
            name: "5-hour window".to_string(),
            usage_percent: 100.0,
            resets_at: None,
        }],
        ..Default::default()
    };

    let usage = openai_usage_data_from_provider_report(&report);

    assert!(usage.hard_limit_reached);
}

#[test]
fn test_openai_snapshot_treats_hard_limit_flag_as_exhausted() {
    let usage = OpenAIUsageData {
        hard_limit_reached: true,
        five_hour: Some(OpenAIUsageWindow {
            name: "5-hour window".to_string(),
            usage_ratio: 1.0,
            resets_at: Some("2026-01-01T00:00:00Z".to_string()),
        }),
        ..Default::default()
    };

    let snapshot = openai_snapshot_from_usage(
        "work".to_string(),
        Some("work@example.com".to_string()),
        &usage,
    );

    assert!(snapshot.exhausted);
    assert_eq!(snapshot.five_hour_ratio, Some(1.0));
    assert_eq!(snapshot.seven_day_ratio, None);
}

#[test]
fn test_parse_openai_hard_limit_reached_detects_rate_limit_denials() {
    let json = serde_json::json!({
        "plan_type": "free",
        "rate_limit": {
            "allowed": false,
            "primary_window": {
                "used_percent": 100.0,
                "reset_at": 1_766_000_000
            }
        },
        "limit_reached": true
    });

    assert!(openai_helpers::parse_openai_hard_limit_reached(&json));
}

#[test]
fn test_parse_openai_hard_limit_reached_ignores_unrelated_allowed_flags() {
    let json = serde_json::json!({
        "plan_type": "free",
        "features": {
            "voice_mode": {
                "allowed": false
            }
        },
        "rate_limit": {
            "allowed": true
        }
    });

    assert!(!openai_helpers::parse_openai_hard_limit_reached(&json));
}

#[test]
fn test_parse_openai_usage_payload_prefers_wham_windows_and_additional_limits() {
    let json = serde_json::json!({
        "plan_type": "pro",
        "rate_limit": {
            "allowed": true,
            "primary_window": {
                "used_percent": 25.0,
                "reset_at": 1_766_000_000
            },
            "secondary_window": {
                "used_percent": 50.0,
                "reset_at": 1_766_086_400
            }
        },
        "additional_rate_limits": [{
            "limit_name": "Codex Spark",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 75.0,
                    "reset_at": 1_766_000_000
                }
            }
        }]
    });

    let parsed = openai_helpers::parse_openai_usage_payload(&json);

    assert_eq!(
        parsed.extra_info.first(),
        Some(&("Plan".to_string(), "pro".to_string()))
    );
    assert!(!parsed.hard_limit_reached);
    assert_eq!(parsed.limits.len(), 3);
    assert_eq!(parsed.limits[0].name, "5-hour window");
    assert_eq!(parsed.limits[0].usage_percent, 25.0);
    assert_eq!(parsed.limits[1].name, "7-day window");
    assert_eq!(parsed.limits[1].usage_percent, 50.0);
    assert_eq!(parsed.limits[2].name, "Codex Spark (5h)");
    assert_eq!(parsed.limits[2].usage_percent, 75.0);
}

#[test]
fn test_parse_openai_usage_payload_labels_monthly_primary_window() {
    let json = serde_json::json!({
        "plan_type": "team",
        "rate_limit": {
            "allowed": false,
            "limit_reached": true,
            "primary_window": {
                "used_percent": 100.0,
                "limit_window_seconds": 2_628_000,
                "reset_at": 1_786_512_910
            },
            "secondary_window": null
        }
    });

    let parsed = openai_helpers::parse_openai_usage_payload(&json);
    assert_eq!(parsed.limits.len(), 1);
    assert_eq!(parsed.limits[0].name, "Monthly window");

    let usage = openai_usage_data_from_provider_report(&ProviderUsage {
        provider_name: "OpenAI (ChatGPT)".to_string(),
        limits: parsed.limits,
        hard_limit_reached: parsed.hard_limit_reached,
        ..Default::default()
    });
    assert!(usage.exhausted());
}

#[test]
fn test_parse_openai_usage_payload_falls_back_to_nested_rate_limits() {
    let json = serde_json::json!({
        "plan": "team",
        "codex": {
            "rate_limits": [
                {
                    "name": "Codex 5h",
                    "used": 20,
                    "limit": 80,
                    "resets_at": "2026-01-01T00:00:00Z"
                },
                {
                    "name": "Codex 1w",
                    "remaining": 60,
                    "limit": 80,
                    "resets_at": "2026-01-07T00:00:00Z"
                }
            ]
        }
    });

    let parsed = openai_helpers::parse_openai_usage_payload(&json);

    assert_eq!(
        parsed.extra_info.first(),
        Some(&("Plan".to_string(), "team".to_string()))
    );
    assert_eq!(parsed.limits.len(), 2);
    assert_eq!(parsed.limits[0].name, "Codex 5h");
    assert_eq!(parsed.limits[0].usage_percent, 25.0);
    assert_eq!(parsed.limits[1].name, "Codex 1w");
    assert_eq!(parsed.limits[1].usage_percent, 25.0);
}

#[test]
fn test_account_usage_probe_prefers_best_available_alternative() {
    let probe = AccountUsageProbe {
        provider: MultiAccountProviderKind::OpenAI,
        current_label: "work".to_string(),
        accounts: vec![
            AccountUsageSnapshot {
                additional_windows: Vec::new(),
                label: "work".to_string(),
                email: Some("work@example.com".to_string()),
                exhausted: true,
                primary_label: None,
                five_hour_ratio: Some(1.0),
                secondary_label: None,
                seven_day_ratio: Some(1.0),
                resets_at: Some("2026-01-01T00:00:00Z".to_string()),
                error: None,
            },
            AccountUsageSnapshot {
                additional_windows: Vec::new(),
                label: "backup".to_string(),
                email: Some("backup@example.com".to_string()),
                exhausted: false,
                primary_label: None,
                five_hour_ratio: Some(0.45),
                secondary_label: None,
                seven_day_ratio: Some(0.10),
                resets_at: Some("2026-01-01T01:00:00Z".to_string()),
                error: None,
            },
            AccountUsageSnapshot {
                additional_windows: Vec::new(),
                label: "secondary".to_string(),
                email: Some("secondary@example.com".to_string()),
                exhausted: false,
                primary_label: None,
                five_hour_ratio: Some(0.70),
                secondary_label: None,
                seven_day_ratio: Some(0.20),
                resets_at: Some("2026-01-01T02:00:00Z".to_string()),
                error: None,
            },
        ],
    };

    let best = probe
        .best_available_alternative()
        .expect("expected alternative account");
    assert_eq!(best.label, "backup");

    let guidance = probe.switch_guidance().expect("expected switch guidance");
    assert!(guidance.contains("`backup`"));
    assert!(guidance.contains("/account openai switch backup"));
}

#[test]
fn test_account_usage_probe_detects_all_accounts_exhausted() {
    let probe = AccountUsageProbe {
        provider: MultiAccountProviderKind::Anthropic,
        current_label: "primary".to_string(),
        accounts: vec![
            AccountUsageSnapshot {
                additional_windows: Vec::new(),
                label: "primary".to_string(),
                email: None,
                exhausted: true,
                primary_label: None,
                five_hour_ratio: Some(1.0),
                secondary_label: None,
                seven_day_ratio: Some(1.0),
                resets_at: None,
                error: None,
            },
            AccountUsageSnapshot {
                additional_windows: Vec::new(),
                label: "backup".to_string(),
                email: None,
                exhausted: true,
                primary_label: None,
                five_hour_ratio: Some(1.0),
                secondary_label: None,
                seven_day_ratio: Some(1.0),
                resets_at: None,
                error: None,
            },
        ],
    };

    assert!(probe.current_exhausted());
    assert!(probe.all_accounts_exhausted());
    assert!(probe.best_available_alternative().is_none());
    assert!(probe.switch_guidance().is_none());
}

#[test]
fn test_reports_sort_most_recently_used_first() {
    let report = |name: &str, last_used: Option<u64>| ProviderUsage {
        provider_name: name.to_string(),
        last_used_unix_secs: last_used,
        ..Default::default()
    };

    let mut results = vec![
        report("Never Used B", None),
        report("Old", Some(100)),
        report("Never Used A", None),
        report("Recent", Some(2_000_000)),
    ];
    sort_reports_most_recent_first(&mut results);

    let names: Vec<&str> = results.iter().map(|r| r.provider_name.as_str()).collect();
    assert_eq!(names, ["Recent", "Old", "Never Used A", "Never Used B"]);
}

#[test]
fn test_activity_sweeper_skips_sources_with_dedicated_reports() {
    // Dual-auth surfaces are always reported by their own fetchers.
    assert!(activity_source_has_dedicated_report(
        "claude:oauth:claude-1"
    ));
    assert!(activity_source_has_dedicated_report("claude:api-key"));
    assert!(activity_source_has_dedicated_report(
        "openai:oauth:openai-1"
    ));
    assert!(activity_source_has_dedicated_report("openai:api-key"));
    // Unknown/uncovered sources fall through to the sweeper.
    assert!(!activity_source_has_dedicated_report("bedrock"));
    // The Jcode subscription has its own report once signed in.
    assert_eq!(
        activity_source_has_dedicated_report("jcode"),
        crate::subscription_catalog::configured_api_key().is_some()
    );
    assert!(!activity_source_has_dedicated_report(
        "some-custom-endpoint"
    ));
}

#[test]
fn attach_activity_refreshes_openai_oauth_totals_even_on_error() {
    let label = "test-usage-summary-no-account";
    let mut report = ProviderUsage {
        provider_name: "OpenAI".into(),
        error: Some("quota request unavailable".into()),
        extra_info: vec![("Plan".into(), "Plus".into())],
        ..Default::default()
    };
    let expected = crate::provider_activity_oauth::openai_oauth_usage_summary(label);
    assert!(!expected.is_empty());
    for (key, _) in &expected {
        report
            .extra_info
            .push((key.clone(), "stale cached value".into()));
    }
    for _ in 0..2 {
        attach_activity(&mut report, &format!("openai:oauth:{label}"));
        for row in &expected {
            assert!(report.extra_info.contains(row));
            assert_eq!(
                report
                    .extra_info
                    .iter()
                    .filter(|(key, _)| key == &row.0)
                    .count(),
                1
            );
        }
        assert!(report.oauth_source_key.as_deref().unwrap().ends_with(label));
        // The fork keeps the account label visible beside the masked email.
        assert!(
            report
                .extra_info
                .contains(&("Account label".into(), label.into()))
        );
        assert!(report.extra_info.contains(&("Plan".into(), "Plus".into())));
        assert!(report.error.is_some());
    }
    let mut api_report = ProviderUsage::default();
    attach_activity(&mut api_report, "openai:api:test-key");
    assert!(
        !api_report
            .extra_info
            .iter()
            .any(|(key, _)| key == "Account label")
    );
}

#[test]
fn attach_activity_refreshes_anthropic_oauth_totals_even_on_error() {
    let label = "test-anthropic-summary-no-account";
    let expected = crate::provider_activity_oauth::anthropic_oauth_usage_summary(label);
    let mut report = ProviderUsage {
        error: Some("quota unavailable".into()),
        extra_info: vec![
            ("Plan".into(), "Max".into()),
            ("Today".into(), "stale".into()),
        ],
        ..Default::default()
    };
    for _ in 0..2 {
        attach_activity(&mut report, &format!("claude:oauth:{label}"));
        for row in &expected {
            assert!(report.extra_info.contains(row));
            assert_eq!(
                report
                    .extra_info
                    .iter()
                    .filter(|(key, _)| key == &row.0)
                    .count(),
                1
            );
        }
        assert!(report.oauth_source_key.as_deref().unwrap().ends_with(label));
        // The fork keeps the account label visible beside the masked email.
        assert!(
            report
                .extra_info
                .contains(&("Account label".into(), label.into()))
        );
        assert!(report.error.is_some());
        assert!(report.extra_info.contains(&("Plan".into(), "Max".into())));
    }
    let mut api = ProviderUsage::default();
    attach_activity(&mut api, "claude:api-key");
    assert!(!api.extra_info.iter().any(|(key, _)| key == "Today"));
}

fn jcode_me(memory_used: u64, upgrade: bool) -> crate::subscription_api::SubscriptionMe {
    serde_json::from_value(serde_json::json!({
        "account_id": "a", "email": "e@example.com", "tier": "plus", "status": "active",
        "jev_usage": {
            "memory": {"used": memory_used, "limit": 1000},
            "browser": {"used": 10, "limit": 2000},
            "resets_at": "2026-09-27T00:00:00.000Z",
            "upgrade_tier": if upgrade { serde_json::json!("pro") } else { serde_json::Value::Null },
            "upgrade_url": if upgrade { serde_json::json!("https://gateway.example/upgrade") } else { serde_json::Value::Null }
        }
    }))
    .unwrap()
}

#[test]
fn jcode_usage_exposes_advertised_model_capability() {
    for models in [true, false] {
        let mut me = jcode_me(100, true);
        me.capabilities.models = models;
        let report = jcode_usage_report(&me);
        assert_eq!(report.models, Some(models));
        assert!(report.error.is_none());
        assert!(!report.limits.is_empty(), "account features remain visible");
    }
    // Older gateways omit models, which their existing /me contract defines as false.
    assert_eq!(jcode_usage_report(&jcode_me(100, true)).models, Some(false));
    assert_eq!(ProviderUsage::default().models, None);
}

#[test]
fn jcode_usage_shows_monthly_inference_spending_and_remaining() {
    let mut me = jcode_me(100, true);
    me.usage.used_usd = 12.5;
    me.usage.budget_usd = 50.0;
    me.usage.resets_at = Some("2026-11-01T00:00:00Z".into());
    let report = jcode_usage_report(&me);
    assert_eq!(report.limits.len(), 3);
    let inference = &report.limits[0];
    assert_eq!(inference.name, "Inference spending limit (monthly)");
    assert_eq!(inference.usage_percent, 25.0);
    assert_eq!(inference.resets_at, me.usage.resets_at);
    assert!(
        report
            .extra_info
            .contains(&("Inference spending limit remaining".into(), "$37.50".into()))
    );
    assert!(
        report
            .extra_info
            .contains(&("Inference spending".into(), "$12.50 / $50.00".into()))
    );
    assert_eq!(report.limits[1].name, "Memory recall (daily)");
    assert!(!report.hard_limit_reached);
    assert!(report.extra_info.iter().all(|(key, _)| key != "Upgrade"));
}

#[test]
fn jcode_usage_monthly_limit_exhaustion_clamps_remaining() {
    for used in [50.0, 60.0] {
        let mut me = jcode_me(100, false);
        me.usage.used_usd = used;
        me.usage.budget_usd = 50.0;
        let report = jcode_usage_report(&me);
        assert!(report.hard_limit_reached);
        assert_eq!(report.limits[0].usage_percent, (used * 2.0) as f32);
        assert!(
            report
                .extra_info
                .contains(&("Inference spending limit remaining".into(), "$0.00".into()))
        );
    }
}

#[test]
fn jcode_usage_unknown_monthly_budget_is_not_exhausted() {
    for budget in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        let mut me = jcode_me(100, false);
        me.usage.used_usd = 10.0;
        me.usage.budget_usd = budget;
        let report = jcode_usage_report(&me);
        assert_eq!(report.limits.len(), 2);
        assert!(!report.hard_limit_reached);
        assert!(
            report
                .extra_info
                .iter()
                .all(|(key, _)| key != "Inference spending limit remaining")
        );
        me.jev_usage.as_mut().unwrap().memory.used = 1000;
        assert!(jcode_usage_report(&me).hard_limit_reached);
    }
}

#[test]
fn jcode_usage_replaces_subscription_placeholder() {
    let mut reports = vec![ProviderUsage {
        provider_name: crate::subscription_catalog::JCODE_PROVIDER_DISPLAY_NAME.to_string(),
        ..Default::default()
    }];
    let report = jcode_usage_report(&jcode_me(100, true));
    let expected_limits = report.limits.len();

    upsert_provider_usage(&mut reports, report);

    assert_eq!(reports.len(), 1, "subscription must render only one card");
    assert_eq!(reports[0].limits.len(), expected_limits);
    assert!(reports[0].extra_info.iter().any(|(key, _)| key == "Plan"));
}

#[test]
fn jcode_usage_shows_daily_allowances_without_upsell_when_low() {
    let report = jcode_usage_report(&jcode_me(100, true));
    assert_eq!(
        report.provider_name,
        crate::subscription_catalog::JCODE_PROVIDER_DISPLAY_NAME
    );
    assert_eq!(report.limits.len(), 2);
    assert_eq!(report.limits[0].name, "Memory recall (daily)");
    assert!((report.limits[0].usage_percent - 10.0).abs() < 0.01);
    assert!(!report.hard_limit_reached);
    assert!(report.extra_info.iter().all(|(key, _)| key != "Upgrade"));
}

#[test]
fn jcode_usage_suggests_upgrade_near_and_at_the_limit() {
    let near = jcode_usage_report(&jcode_me(850, true));
    let hint = near
        .extra_info
        .iter()
        .find(|(key, _)| key == "Upgrade")
        .unwrap();
    assert!(hint.1.contains("https://gateway.example/upgrade"));
    assert!(!near.hard_limit_reached);
    let full = jcode_usage_report(&jcode_me(1000, true));
    assert!(full.hard_limit_reached);
    // The top plan has nowhere to upgrade, so no hint is shown.
    let top = jcode_usage_report(&jcode_me(1000, false));
    assert!(top.extra_info.iter().all(|(key, _)| key != "Upgrade"));
}

#[test]
fn jcode_usage_tolerates_older_gateways_without_jev_usage() {
    let me: crate::subscription_api::SubscriptionMe = serde_json::from_value(serde_json::json!({
        "account_id": "a", "email": "e", "tier": "pro", "status": "active"
    }))
    .unwrap();
    let report = jcode_usage_report(&me);
    assert!(report.limits.is_empty());
    assert_eq!(report.extra_info[0].0, "Plan");
}

#[test]
fn kimi_usage_limits_shape_parses_windowed_quotas() {
    let json = serde_json::json!({
        "limits": [
            {"window": {"duration": 5, "timeUnit": "HOUR"},
             "detail": {"limit": 100.0, "used": 8.0, "percentage": 8.0, "resetTime": "2026-10-04T10:00:00Z"}},
            {"window": {"duration": 7, "timeUnit": "DAY"},
             "detail": {"limit": 100.0, "remaining": 28.0, "resetTime": "2026-10-08T00:00:00Z"}},
            {"window": {"duration": 30, "timeUnit": "DAY"},
             "detail": {"limit": 100.0, "used": 45.0, "resetTime": "2026-11-01T00:00:00Z"}}
        ]
    });
    let limits = api_keys::parse_kimi_usage_limits(&json);
    assert_eq!(limits.len(), 3);
    // Windows rank 5-hour < Weekly < Monthly regardless of response order.
    assert_eq!(limits[0].name, "5-hour");
    assert!((limits[0].usage_percent - 8.0).abs() < f32::EPSILON);
    assert_eq!(limits[0].resets_at.as_deref(), Some("2026-10-04T10:00:00Z"));
    assert_eq!(limits[1].name, "Weekly");
    // Remaining-derived usage: 100 - 28 = 72%.
    assert!((limits[1].usage_percent - 72.0).abs() < 0.01);
    assert_eq!(limits[2].name, "Monthly");
    assert!((limits[2].usage_percent - 45.0).abs() < f32::EPSILON);
}

#[test]
fn kimi_usage_legacy_usages_map_shape() {
    let json = serde_json::json!({
        "usages": {
            "limit_5h": {"used_ratio": 0.08, "reset_time": "2026-10-04T10:00:00Z"},
            "limit_7d": {"used_ratio": 0.92, "reset_time": "2026-10-08T00:00:00Z"},
            "limit_30d": {"used_ratio": 0.10}
        }
    });
    let limits = api_keys::parse_kimi_usage_limits(&json);
    assert_eq!(limits.len(), 3);
    assert_eq!(limits[0].name, "5-hour");
    assert!((limits[0].usage_percent - 8.0).abs() < 0.01);
    assert_eq!(limits[1].name, "Weekly");
    assert!((limits[1].usage_percent - 92.0).abs() < 0.01);
    assert_eq!(limits[1].resets_at.as_deref(), Some("2026-10-08T00:00:00Z"));
    assert_eq!(limits[2].name, "Monthly");
    assert_eq!(limits[2].resets_at, None);
}

#[test]
fn kimi_usage_summary_row_falls_back_to_weekly_label() {
    let json = serde_json::json!({
        "usage": {"limit": 100.0, "used": 72.0, "resetTime": "2026-10-08T00:00:00Z"}
    });
    let limits = api_keys::parse_kimi_usage_limits(&json);
    assert_eq!(limits.len(), 1);
    assert_eq!(limits[0].name, "Weekly");
    assert!((limits[0].usage_percent - 72.0).abs() < 0.01);
}

#[test]
fn cursor_plan_usage_report_builds_named_limits() {
    let json = serde_json::json!({
        "membershipType": "pro",
        "billingCycleEnd": "1792835722000",
        "planUsage": {
            "totalPercentUsed": 27.0,
            "autoPercentUsed": 29.0,
            "apiPercentUsed": 150.0
        }
    });
    let report = provider_fetch::cursor_plan_usage_report(&json);
    assert_eq!(report.provider_name, "Cursor Pro");
    assert_eq!(report.limits.len(), 3);
    assert_eq!(report.limits[0].name, "Included");
    assert!((report.limits[0].usage_percent - 27.0).abs() < f32::EPSILON);
    assert_eq!(report.limits[2].name, "API");
    // Out-of-range percentages are clamped.
    assert!((report.limits[2].usage_percent - 100.0).abs() < f32::EPSILON);
    let reset = report.limits[0]
        .resets_at
        .as_deref()
        .expect("billing cycle end present");
    let dt = chrono::DateTime::parse_from_rfc3339(reset).expect("rfc3339 reset");
    assert_eq!(dt.timestamp(), 1792835722);
}

#[tokio::test]
async fn a_cursor_login_without_usage_does_not_ask_for_an_api_key() {
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::TempDir::new().unwrap();
    let previous_home = jcode_env::var_os("JCODE_HOME");
    let previous_key = jcode_env::var_os("CURSOR_API_KEY");
    crate::env::set_var("JCODE_HOME", home.path());
    crate::env::remove_var("CURSOR_API_KEY");
    let tokens = crate::auth::cursor::CursorDirectTokens {
        access_token: "access".into(),
        refresh_token: None,
        source: crate::auth::cursor::login::CURSOR_LOGIN_SOURCE,
    };
    crate::auth::cursor::login::save_login_for_tests(None, &tokens, None).unwrap();

    let report = provider_fetch::cursor_key_status_report().await;

    for (name, value) in [
        ("JCODE_HOME", previous_home),
        ("CURSOR_API_KEY", previous_key),
    ] {
        match value {
            Some(value) => crate::env::set_var(name, value),
            None => crate::env::remove_var(name),
        }
    }
    let error = report.error.expect("no usage was read");
    assert!(error.contains("Sign in again"), "{error}");
    assert!(!error.contains("API key"), "{error}");
}

#[test]
fn cursor_plan_usage_report_prefers_team_spend_limit() {
    let json = serde_json::json!({
        "membershipType": "pro",
        "spendLimitUsage": {"limitType": "team"},
        "planUsage": {"totalPercentUsed": 40.0}
    });
    let report = provider_fetch::cursor_plan_usage_report(&json);
    assert_eq!(report.provider_name, "Cursor Team");
    assert_eq!(report.limits.len(), 1);
}

#[test]
fn cursor_cycle_only_period_takes_its_meters_from_the_web_summary() {
    let period: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/cursor_period_usage_cycle_only.json")).unwrap();
    let mut summary: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/cursor_usage_summary_team.json")).unwrap();
    assert!(
        provider_fetch::cursor_plan_usage_report(&period)
            .limits
            .is_empty()
    );

    let merged = credits::cursor_period_from_summary(&period, &summary).expect("summary meters");
    let report = provider_fetch::cursor_plan_usage_report(&merged);
    assert_eq!(report.provider_name, "Cursor Team");
    assert_eq!(report.limits.len(), 1);
    assert_eq!(report.limits[0].name, "Included");
    assert!((report.limits[0].usage_percent - 400.0 / 700.0).abs() < 1e-4);
    assert_eq!(
        report.limits[0].resets_at.as_deref(),
        Some("2026-12-01T00:00:00.000Z")
    );
    let spend = report.credits.expect("credits");
    assert_eq!((spend.used, spend.limit), (Some(4.0), Some(700.0)));
    assert_eq!(spend.balance, Some(696.0));
    // Zero team on-demand spend is a known zero against its cap.
    assert_eq!(
        spend.on_demand,
        Some(jcode_usage_types::SpendCap {
            used: Some(0.0),
            limit: Some(25000.0)
        })
    );

    // Zero personal spend reads as 0%, not as missing meters.
    summary["individualUsage"]["overall"]["used"] = serde_json::json!(0);
    let zero = credits::cursor_period_from_summary(&period, &summary).expect("summary meters");
    let report = provider_fetch::cursor_plan_usage_report(&zero);
    assert_eq!(report.limits.len(), 1);
    assert_eq!(report.limits[0].usage_percent, 0.0);

    // A summary with no enabled meters adds nothing.
    let none = serde_json::json!({"individualUsage": {"overall": {"enabled": false}}});
    assert!(credits::cursor_period_from_summary(&period, &none).is_none());
}

#[test]
fn reset_timestamp_from_json_value_handles_all_encodings() {
    // protobuf int64 JSON-encodes as a decimal string of milliseconds.
    let millis = serde_json::json!("1792835722000");
    assert_eq!(
        chrono::DateTime::parse_from_rfc3339(&reset_timestamp_from_json_value(&millis).unwrap())
            .unwrap()
            .timestamp(),
        1792835722
    );
    let seconds = serde_json::json!(1792835722u64);
    assert_eq!(
        chrono::DateTime::parse_from_rfc3339(&reset_timestamp_from_json_value(&seconds).unwrap())
            .unwrap()
            .timestamp(),
        1792835722
    );
    let iso = serde_json::json!("2026-10-24T10:15:22Z");
    assert_eq!(
        reset_timestamp_from_json_value(&iso).as_deref(),
        Some("2026-10-24T10:15:22Z")
    );
    assert_eq!(reset_timestamp_from_json_value(&serde_json::json!(0)), None);
}

#[test]
fn zai_coding_plan_limits_parse_token_and_time_windows() {
    let json = serde_json::json!({
        "data": {
            "limits": [
                {"type": "TOKENS_LIMIT", "unit": 6, "percentage": 72.0, "nextResetTime": "2026-10-08T00:00:00Z"},
                {"type": "TOKENS_LIMIT", "unit": 5, "percentage": 4.8, "nextResetTime": "2026-10-04T10:00:00Z"},
                {"type": "TIME_LIMIT", "currentValue": 3.0, "usage": 20.0, "nextResetTime": "2026-11-01T00:00:00Z"}
            ]
        }
    });
    let limits = api_keys::parse_zai_coding_plan_limits(&json);
    assert_eq!(limits.len(), 3);
    // 5-hour ranks before Weekly before MCP monthly.
    assert_eq!(limits[0].name, "5-hour");
    assert!((limits[0].usage_percent - 4.8).abs() < 0.01);
    assert_eq!(limits[0].resets_at.as_deref(), Some("2026-10-04T10:00:00Z"));
    assert_eq!(limits[1].name, "Weekly");
    assert!((limits[1].usage_percent - 72.0).abs() < f32::EPSILON);
    assert_eq!(limits[2].name, "MCP monthly");
    // TIME_LIMIT without percentage falls back to currentValue/usage.
    assert!((limits[2].usage_percent - 15.0).abs() < 0.01);
}

#[test]
fn zai_coding_plan_limits_tolerate_unwrapped_payload() {
    let json = serde_json::json!({
        "limits": [
            {"type": "TOKENS_LIMIT", "unit": 6, "percentage": 10.0}
        ]
    });
    let limits = api_keys::parse_zai_coding_plan_limits(&json);
    assert_eq!(limits.len(), 1);
    assert_eq!(limits[0].name, "Weekly");
    assert_eq!(limits[0].resets_at, None);
    // Unknown rows and empty payloads yield no limits (caller falls back).
    let empty =
        api_keys::parse_zai_coding_plan_limits(&serde_json::json!({"data": {"limits": []}}));
    assert!(empty.is_empty());
}

#[test]
fn kimi_usage_explicit_weekly_window_beats_summary() {
    let json = serde_json::json!({
        "usage": {"limit": 100.0, "used": 12.0, "resetTime": "2026-10-08T00:00:00Z"},
        "limits": [
            {"window": {"duration": 7, "timeUnit": "DAY"},
             "detail": {"limit": 100.0, "used": 72.0, "resetTime": "2026-10-09T00:00:00Z"}}
        ]
    });
    let limits = api_keys::parse_kimi_usage_limits(&json);
    assert_eq!(limits.len(), 1);
    assert_eq!(limits[0].name, "Weekly");
    assert!((limits[0].usage_percent - 72.0).abs() < 0.01);
    assert_eq!(limits[0].resets_at.as_deref(), Some("2026-10-09T00:00:00Z"));
}

#[test]
fn cursor_plan_usage_report_keeps_membership_without_usage_fields() {
    // Native logins can receive membership info without planUsage fields;
    // the plan label is still reported instead of falling back to the
    // API-key probe.
    let json = serde_json::json!({"membershipType": "pro"});
    let report = provider_fetch::cursor_plan_usage_report(&json);
    assert_eq!(report.provider_name, "Cursor Pro");
    assert!(report.limits.is_empty());
    assert!(report.error.is_none());
}

#[test]
fn zai_quota_url_follows_profile_region() {
    assert_eq!(
        api_keys::zai_quota_url("https://api.z.ai/api/coding/paas/v4"),
        "https://api.z.ai/api/monitor/usage/quota/limit"
    );
    assert_eq!(
        api_keys::zai_quota_url("https://open.bigmodel.cn/api/coding/paas/v4"),
        "https://open.bigmodel.cn/api/monitor/usage/quota/limit"
    );
    // Custom proxies and unparsable bases default to the international host.
    assert_eq!(
        api_keys::zai_quota_url("https://proxy.example.com/v1"),
        "https://api.z.ai/api/monitor/usage/quota/limit"
    );
    assert_eq!(
        api_keys::zai_quota_url("not a url"),
        "https://api.z.ai/api/monitor/usage/quota/limit"
    );
}

#[test]
fn test_openai_transport_error_retries_sooner_than_api_errors() {
    let at = Instant::now() - Duration::from_secs(60);
    let transport = OpenAIUsageData {
        fetched_at: Some(at),
        last_error: Some(format!("{TRANSPORT_ERROR_PREFIX}error sending request")),
        ..Default::default()
    };
    assert!(transport.is_transport_error());
    assert!(transport.is_stale());

    let api = OpenAIUsageData {
        fetched_at: Some(at),
        last_error: Some("API error (500): oops".into()),
        ..Default::default()
    };
    assert!(!api.is_transport_error());
    assert!(!api.is_stale());
}

#[test]
fn test_openai_transport_failure_keeps_recent_last_good_only() {
    let _shared = super::cache::lock_usage_cache_tests();
    let key = "label:transport-last-good-test".to_string();
    let window = OpenAIUsageWindow {
        name: "5-hour window".into(),
        usage_ratio: 0.2,
        resets_at: None,
    };
    store_openai_usage(
        key.clone(),
        OpenAIUsageData {
            five_hour: Some(window.clone()),
            fetched_at: Some(Instant::now()),
            ..Default::default()
        },
    );
    assert!(recent_good_openai_usage(&key).is_some());

    store_openai_usage(
        key.clone(),
        OpenAIUsageData {
            five_hour: Some(window),
            fetched_at: Some(Instant::now() - TRANSPORT_LAST_GOOD_MAX_AGE - Duration::from_secs(1)),
            ..Default::default()
        },
    );
    assert!(recent_good_openai_usage(&key).is_none());

    store_openai_usage(
        key.clone(),
        OpenAIUsageData {
            fetched_at: Some(Instant::now()),
            last_error: Some("API error (500)".into()),
            ..Default::default()
        },
    );
    assert!(recent_good_openai_usage(&key).is_none());
}

#[test]
fn cached_anthropic_usage_for_label_returns_stale_entries_without_probing() {
    let _shared = super::cache::lock_usage_cache_tests();
    let label = "cached-label-accessor-test";
    assert!(super::cached_anthropic_usage_for_label(label).is_none());
    super::anthropic_usage_cache().lock().unwrap().insert(
        format!("label:{label}"),
        UsageData {
            seven_day: 0.3,
            seven_day_resets_at: Some("2099-01-01T00:00:00Z".into()),
            last_error: Some("Usage API error (429)".into()),
            ..Default::default()
        },
    );
    let data = super::cached_anthropic_usage_for_label(&format!(" {label} ")).unwrap();
    assert_eq!(
        data.seven_day_resets_at.as_deref(),
        Some("2099-01-01T00:00:00Z")
    );
    assert!(data.last_error.is_some());
    super::anthropic_usage_cache()
        .lock()
        .unwrap()
        .remove(&format!("label:{label}"));
}

#[path = "model_scoped_tests.rs"]
mod model_scoped;

#[path = "tests_additional_tests.rs"]
mod additional_test_usage_data_default;

/// A Pro account whose weekly plan window is spent keeps serving requests from
/// its paid credit balance (the Codex CLI keeps using it). The live
/// 2026-11-19 payload: `limit_reached` with `credits.has_credits`. Treating it as
/// exhausted parked a working account and failed every worker on it.
fn credit_funded_payload(credits: serde_json::Value, spend_reached: bool) -> serde_json::Value {
    serde_json::json!({
        "plan_type": "pro",
        "rate_limit": {
            "allowed": false,
            "limit_reached": true,
            "primary_window": {
                "used_percent": 100,
                "limit_window_seconds": 604_800,
                "reset_after_seconds": 286_358,
                "reset_at": 1_795_350_757
            },
            "secondary_window": null
        },
        "credits": credits,
        "spend_control": { "reached": spend_reached, "individual_limit": null },
        "rate_limit_reset_credits": { "available_count": 2, "applicable_available_count": 2 }
    })
}

fn usage_from_payload(json: &serde_json::Value) -> OpenAIUsageData {
    let parsed = openai_helpers::parse_openai_usage_payload(json);
    openai_usage_data_from_provider_report(&ProviderUsage {
        provider_name: "OpenAI (ChatGPT)".to_string(),
        limits: parsed.limits,
        hard_limit_reached: parsed.hard_limit_reached,
        openai_credit_overage: parsed.credit_overage,
        ..Default::default()
    })
}

#[test]
fn test_openai_credit_balance_keeps_a_spent_plan_usable() {
    let funded = credit_funded_payload(
        serde_json::json!({
            "has_credits": true,
            "unlimited": false,
            "overage_limit_reached": false,
            "balance": "53549.1587925000"
        }),
        false,
    );
    let usage = usage_from_payload(&funded);
    assert!(
        !usage.exhausted(),
        "credits fund overage past the spent plan window"
    );
    // The plan verdict itself is still shown truthfully.
    assert!(usage.hard_limit_reached);

    for (credits, spend_reached) in [
        (
            serde_json::json!({ "has_credits": false, "unlimited": false }),
            false,
        ),
        (
            serde_json::json!({ "has_credits": true, "overage_limit_reached": true }),
            false,
        ),
        (serde_json::json!({ "has_credits": true }), true),
        (serde_json::Value::Null, false),
    ] {
        let usage = usage_from_payload(&credit_funded_payload(credits.clone(), spend_reached));
        assert!(
            usage.exhausted(),
            "no usable credits ({credits}, spend_reached={spend_reached}) must stay exhausted"
        );
    }
}

#[test]
fn masked_email_collisions_do_not_merge_usage() {
    let mut results = Vec::new();
    let provider_name = format!("OpenAI - {}", mask_email("alice@example.org"));
    assert_eq!(
        mask_email("alice@example.org"),
        mask_email("anne@example.org")
    );
    for key in ["openai:oauth:openai-fox", "openai:oauth:openai-otter"] {
        upsert_provider_usage(
            &mut results,
            ProviderUsage {
                provider_name: provider_name.clone(),
                oauth_source_key: Some(key.into()),
                ..Default::default()
            },
        );
    }
    assert_eq!(results.len(), 2);
}
