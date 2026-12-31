use super::*;

#[test]
fn usage_json_preserves_models_tristate() {
    for models in [Some(true), Some(false), None] {
        let provider = crate::usage::ProviderUsage {
            models,
            error: Some("unavailable".into()),
            ..Default::default()
        };
        let json = serde_json::to_value(usage_provider_report(&provider)).unwrap();
        assert_eq!(json.get("models").and_then(|value| value.as_bool()), models);
    }
}

#[test]
fn usage_sections_lead_with_the_account_icon() {
    let mut usage = crate::usage::ProviderUsage {
        provider_name: "Anthropic (claude-fox)".into(),
        ..Default::default()
    };
    assert_eq!(
        usage_title(&usage_provider_report(&usage)),
        "Anthropic (claude-fox)"
    );
    usage.account = Some(crate::usage::AccountIdentity {
        icon: Some("🦊".into()),
        ..Default::default()
    });
    assert_eq!(
        usage_title(&usage_provider_report(&usage)),
        "🦊 Anthropic (claude-fox)"
    );
}

#[test]
fn usage_json_keeps_local_spend_but_not_stale_quota_on_failure() {
    let spend = (
        "Local spend (this machine)".into(),
        "$1.23 + unknown cost (1 unpriced) today".into(),
    );
    let mut provider = crate::usage::ProviderUsage {
        limits: vec![crate::usage::UsageLimit {
            name: "Credits".into(),
            usage_percent: 42.0,
            resets_at: None,
        }],
        extra_info: vec![("Balance".into(), "$50.00".into()), spend.clone()],
        ..Default::default()
    };
    let report = usage_provider_report(&provider);
    assert_eq!(report.limits.len(), 1);
    assert_eq!(report.extra_info, provider.extra_info);
    provider.error = Some("Quota unavailable".into());
    let json = serde_json::to_value(usage_provider_report(&provider)).unwrap();
    assert_eq!(json["error"], "Quota unavailable");
    assert_eq!(json["limits"], serde_json::json!([]));
    assert_eq!(json["extra_info"], serde_json::json!([spend]));
    provider.extra_info.pop();
    assert!(usage_provider_report(&provider).extra_info.is_empty());
}

#[test]
fn usage_json_preserves_nullable_openai_credits_separately_from_banked_resets() {
    use crate::usage::{OpenAiCredits, ProviderUsage};
    let json =
        |provider: &ProviderUsage| serde_json::to_value(usage_provider_report(provider)).unwrap();
    let mut provider = ProviderUsage::default();
    assert!(json(&provider).get("openai_credits").is_none());
    for balance in [None, Some(0.0), Some(1234.5678)] {
        provider.openai_credits = Some(OpenAiCredits {
            workspace: true,
            balance,
            observed_at: "2026-09-01T10:11:12Z".into(),
            ..Default::default()
        });
        let report = json(&provider);
        assert_eq!(report["openai_credits"]["workspace"], true);
        assert_eq!(
            report["openai_credits"]["observed_at"],
            "2026-09-01T10:11:12Z"
        );
        assert_eq!(
            report["openai_credits"].get("balance"),
            Some(&serde_json::json!(balance))
        );
        assert!(report.get("banked_reset").is_none());
    }
    provider.error = Some("unavailable".into());
    assert!(json(&provider).get("openai_credits").is_none());
}

#[test]
fn usage_json_preserves_confirmed_zero_and_distinguishes_unknown_resets() {
    use crate::usage::{AnthropicLimitResetOffer, OpenAiResetCredits, ProviderUsage};
    let openai = |available_count, allowed| ProviderUsage {
        provider_name: "OpenAI - work".into(),
        openai_reset_credits: Some(OpenAiResetCredits {
            available_count,
            available_expirations: Vec::new(),
            account_label: Some("work".into()),
            ordinary_usage_allowed: allowed,
        }),
        ..Default::default()
    };
    let report = banked_reset_report(&openai(2, Some(false))).unwrap();
    assert_eq!(report.provider, "openai");
    assert_eq!(report.account_label.as_deref(), Some("work"));
    assert_eq!(report.available_count, 2);
    assert!(report.limit_reached);
    assert!(
        !banked_reset_report(&openai(2, Some(true)))
            .unwrap()
            .limit_reached
    );
    assert_eq!(
        banked_reset_report(&openai(0, Some(false)))
            .unwrap()
            .available_count,
        0
    );
    let mut failed = openai(2, Some(false));
    failed.error = Some("HTTP 500".into());
    assert!(banked_reset_report(&failed).is_none());

    let claude = |available| ProviderUsage {
        provider_name: "Anthropic (Claude)".into(),
        anthropic_limit_reset: Some(AnthropicLimitResetOffer {
            account_label: None,
            available,
            next_available_at: (!available).then(|| "2099-01-08T00:00:00Z".into()),
            resets_per_week: 1,
        }),
        ..Default::default()
    };
    let ready = banked_reset_report(&claude(true)).unwrap();
    assert_eq!((ready.provider, ready.available_count), ("claude", 1));
    assert!(!ready.limit_reached);
    let mut at_wall = claude(true);
    at_wall.limits.push(crate::usage::UsageLimit {
        name: "5-hour window".into(),
        usage_percent: 100.0,
        resets_at: None,
    });
    assert!(banked_reset_report(&at_wall).unwrap().limit_reached);
    at_wall.limits[0].name = "7-day window".into();
    assert!(!banked_reset_report(&at_wall).unwrap().limit_reached);
    let spent = banked_reset_report(&claude(false)).unwrap();
    assert_eq!(spent.available_count, 0);
    assert!(spent.next_available_at.is_some());
    let mut saved = claude(false);
    saved.anthropic_banked_resets = Some(crate::usage::AnthropicBankedResets {
        account_label: Some("claude-otter".into()),
        available_count: 2,
        usable_count: 1,
        expires_at: None,
        cached_source: Some("imported".into()),
        ..Default::default()
    });
    let saved = banked_reset_report(&saved).unwrap();
    assert_eq!((saved.available_count, saved.limit_reached), (2, false));
    let saved_json = serde_json::to_value(&saved).unwrap();
    assert_eq!(saved_json["usable_count"], 1);
    assert_eq!(
        saved.summary.as_deref(),
        Some("✦ 2 resets · 1 usable · imported")
    );
    assert!(banked_reset_text(&saved).contains("1 usable / 2"));
    assert_eq!(saved_json["cached_source"], "imported");
    assert!(banked_reset_text(&saved).contains("imported"));
    assert!(saved.next_available_at.is_none());
    let json = serde_json::to_value(usage_provider_report(&claude(true))).unwrap();
    assert_eq!(json["banked_reset"]["provider"], "claude");
    let plain = serde_json::to_value(usage_provider_report(&ProviderUsage::default())).unwrap();
    assert!(plain.get("banked_reset").is_none());
}

#[test]
fn provider_list_includes_novita_api_key_login() {
    let providers = list_cli_providers();
    let novita = providers
        .iter()
        .find(|provider| provider.id == "novita")
        .unwrap();
    assert_eq!(novita.display_name, "Novita AI");
    assert_eq!(novita.auth_kind.as_deref(), Some("API key"));
    assert_eq!(novita.detail.as_deref(), Some("Pay-as-you-go API key"));
    assert!(novita.aliases.iter().any(|alias| alias == "novita.ai"));
}

fn provider_status<'a>(
    report: &'a AuthStatusReport,
    provider_id: &str,
) -> &'a AuthStatusProviderReport {
    report
        .providers
        .iter()
        .find(|provider| provider.id == provider_id)
        .unwrap_or_else(|| panic!("missing auth status provider `{}`", provider_id))
}

fn provider_doctor<'a>(
    report: &'a AuthDoctorReport,
    provider_id: &str,
) -> &'a AuthDoctorProviderReport {
    report
        .providers
        .iter()
        .find(|provider| provider.id == provider_id)
        .unwrap_or_else(|| panic!("missing auth doctor provider `{}`", provider_id))
}

#[tokio::test]
async fn cli_auth_status_doctor_and_login_lifecycle_uses_fresh_sandbox() {
    let sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().expect("sandbox");
    let provider = crate::provider_catalog::CEREBRAS_LOGIN_PROVIDER;
    let profile = crate::provider_catalog::CEREBRAS_PROFILE;
    let resolved = crate::provider_catalog::resolve_openai_compatible_profile(profile);
    let env_file = sandbox.env_file_path(&resolved.env_file);

    assert!(
        !env_file.exists(),
        "fresh CLI sandbox should start without {}",
        env_file.display()
    );
    crate::auth::AuthStatus::invalidate_cache();

    let before_status = build_auth_status_report();
    let before_cerebras = provider_status(&before_status, provider.id);
    assert_eq!(before_cerebras.status, "not_configured");
    assert_eq!(before_cerebras.auth_kind, "API key");
    assert_eq!(before_cerebras.credential_source, "none");
    assert_eq!(before_cerebras.method, "not configured");

    let before_doctor = build_auth_doctor_report(Some(provider.id), false)
        .await
        .expect("doctor before login");
    assert_eq!(before_doctor.checked_provider.as_deref(), Some(provider.id));
    assert!(before_doctor.any_issue);
    let before_doctor_provider = provider_doctor(&before_doctor, provider.id);
    assert_eq!(before_doctor_provider.status, "not_configured");
    assert!(before_doctor_provider.needs_attention);
    assert!(before_doctor_provider.diagnostics.iter().any(|line| {
        line == &format!("{} is not configured for jcode yet.", provider.display_name)
    }));
    assert!(
        before_doctor_provider
            .recommended_actions
            .iter()
            .any(|line| { line == &format!("Connect it: jcode login --provider {}", provider.id) })
    );

    crate::cli::login::run_login(
        &crate::cli::provider_init::ProviderChoice::Cerebras,
        None,
        crate::cli::login::LoginOptions {
            no_validate: true,
            openai_compatible_api_key: Some("test-cerebras-cli-key".to_string()),
            ..Default::default()
        },
    )
    .await
    .expect("CLI login should save Cerebras key in sandbox");

    assert!(
        env_file.exists(),
        "CLI login should create provider env file"
    );
    assert_eq!(
        crate::provider_catalog::load_api_key_from_env_or_config(
            &resolved.api_key_env,
            &resolved.env_file,
        )
        .as_deref(),
        Some("test-cerebras-cli-key")
    );
    crate::env::remove_var(&resolved.api_key_env);
    crate::auth::AuthStatus::invalidate_cache();

    let after_status = build_auth_status_report();
    let after_cerebras = provider_status(&after_status, provider.id);
    assert!(after_status.any_available);
    assert_eq!(after_cerebras.status, "available");
    assert_eq!(after_cerebras.auth_kind, "API key");
    assert_eq!(after_cerebras.credential_source, "app config file");
    assert!(after_cerebras.method.contains(&resolved.api_key_env));
    assert!(
        after_cerebras.health.contains(&resolved.env_file),
        "status should show the sandbox env-file-backed source detail: {:?}",
        after_cerebras
    );

    let after_doctor = build_auth_doctor_report(Some(provider.id), false)
        .await
        .expect("doctor after login");
    assert_eq!(after_doctor.checked_provider.as_deref(), Some(provider.id));
    let after_doctor_provider = provider_doctor(&after_doctor, provider.id);
    assert_eq!(after_doctor_provider.status, "available");
    assert_eq!(after_doctor_provider.credential_source, "app config file");
    assert!(after_doctor_provider.needs_attention);
    assert!(
        after_doctor_provider
            .diagnostics
            .iter()
            .any(|line| { line == "No runtime validation has been recorded." })
    );
    assert!(
        after_doctor_provider
            .recommended_actions
            .iter()
            .any(|line| {
                line == &format!(
                    "Run runtime verification: jcode auth-test --provider {}",
                    provider.id
                )
            })
    );
    assert!(
        after_doctor_provider
            .recommended_actions
            .iter()
            .any(|line| { line == "Review current state: jcode auth status --json" })
    );
}
