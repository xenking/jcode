//! ChatGPT credit balance -> routing pool, from the recorded `/wham/usage`
//! body of a Pro login (account and user ids and email replaced). That login
//! had spent its weekly window and kept serving from a credit balance.

use super::routing_readings::{openai_balances, openai_readings};
use super::*;
use jcode_routing_policy::config::Unit;
use jcode_routing_policy::{
    AccountId, AccountState, Decision, Intents, Policy, Reading, Request, Snapshot, Window, decide,
};

const RECORDED: &str = include_str!("fixtures/chatgpt_real_pro_credit_pool.json");
/// `reset_at` minus `reset_after_seconds` of the recorded weekly window.
const CAPTURED_AT: i64 = 1_795_697_316;
const WEEK_RESET: i64 = 1_795_845_505;

fn usage_from(mutate: impl FnOnce(&mut serde_json::Value)) -> OpenAIUsageData {
    let mut json: serde_json::Value = serde_json::from_str(RECORDED).unwrap();
    mutate(&mut json);
    let parsed = openai_helpers::parse_openai_usage_payload(&json);
    openai_usage_data_from_provider_report(&ProviderUsage {
        provider_name: "OpenAI (ChatGPT)".into(),
        limits: parsed.limits,
        hard_limit_reached: parsed.hard_limit_reached,
        openai_credit_overage: parsed.credit_overage,
        credits: parsed.credits,
        ..Default::default()
    })
}

#[test]
fn the_recorded_credit_balance_is_a_pool_without_a_reset_or_a_capacity() {
    let data = usage_from(|_| {});
    let balances = openai_balances(&data);
    assert_eq!(balances.len(), 1, "{balances:?}");
    assert_eq!(balances[0].unit, Unit::Credits);
    assert!((balances[0].remaining - 45_042.753_851_5).abs() < 1e-6);
    // The response states no date for the balance: none is invented.
    assert_eq!(balances[0].resets_at, None);
    assert!(balances[0].pays_past_limits);
    // The weekly window stays a window; no credits capacity is invented.
    let readings = openai_readings(&data, CAPTURED_AT);
    assert_eq!(readings.len(), 1, "{readings:?}");
    assert_eq!(
        (readings[0].window, readings[0].used, readings[0].resets_at),
        (Window::days(7), 100.0, Some(WEEK_RESET))
    );
}

#[test]
fn a_capped_seat_is_no_prepaid_balance_pool() {
    let mut json: serde_json::Value = serde_json::from_str(RECORDED).unwrap();
    json["credits"]["balance"] = serde_json::json!("0");
    json["spend_control"]["individual_limit"] = serde_json::json!({
        "limit": "50000", "used": "1968.35", "reset_at": 1_796_083_200
    });
    let parsed = openai_helpers::parse_openai_usage_payload(&json);
    let data = openai_usage_data_from_provider_report(&ProviderUsage {
        provider_name: "OpenAI (ChatGPT)".into(),
        limits: parsed.limits,
        hard_limit_reached: parsed.hard_limit_reached,
        openai_credit_overage: parsed.credit_overage,
        credits: parsed.credits,
        ..Default::default()
    });
    assert_eq!(
        data.credits.as_ref().unwrap().balance,
        Some(48031.65),
        "the capped seat reports the monthly cap remaining"
    );
    assert!(
        openai_balances(&data).is_empty(),
        "a monthly cap remaining resets monthly and is not a prepaid balance pool"
    );
    let readings = openai_readings(&data, CAPTURED_AT);
    let month = readings
        .iter()
        .find(|reading| reading.window == Window::CALENDAR_MONTH)
        .expect("the cap is a calendar-month credits reading");
    assert_eq!(month.unit, Unit::Credits);
    assert!((month.used - 1968.35).abs() < 1e-6);
    assert_eq!(month.limit, Some(50000.0));
}

#[test]
fn payloads_that_state_no_balance_are_no_pool() {
    let no_figure = usage_from(|json| json["credits"]["balance"] = serde_json::Value::Null);
    assert!(openai_balances(&no_figure).is_empty());
    let empty = usage_from(|json| json["credits"]["balance"] = "0.0000000000".into());
    assert!(openai_balances(&empty).is_empty());
    let unlimited = usage_from(|json| json["credits"]["unlimited"] = true.into());
    assert!(openai_balances(&unlimited).is_empty());
    let mut failed = usage_from(|_| {});
    failed.last_error = Some("Failed to fetch".into());
    assert!(openai_balances(&failed).is_empty());
    // An old sample cannot say how much is left now.
    let mut aged = usage_from(|_| {});
    aged.fetched_at = Some(Instant::now() - Duration::from_secs(3_600));
    assert!(openai_balances(&aged).is_empty());
}

#[test]
fn a_funded_account_with_a_spent_week_serves_after_accounts_with_plan_room() {
    let policy = {
        let routing = jcode_routing_policy::config::RoutingConfig {
            accounts: ["openai:funded", "openai:other"]
                .map(|id| jcode_routing_policy::config::AccountConfig {
                    id: id.into(),
                    ..Default::default()
                })
                .into(),
            ..Default::default()
        };
        Policy::from_config(&routing, &Default::default()).unwrap()
    };
    let data = usage_from(|_| {});
    let week = |used| Reading {
        window: Window::days(7),
        unit: Unit::Percent,
        used,
        limit: None,
        resets_at: Some(WEEK_RESET),
        model_class: None,
    };
    let snapshot = |funded: Vec<jcode_routing_policy::Balance>, other: Option<f64>| {
        let mut snapshot = Snapshot::default();
        let mut state = |id: &str, readings| {
            snapshot.accounts.insert(
                AccountId::parse(id).unwrap(),
                AccountState {
                    readings,
                    ..Default::default()
                },
            );
        };
        state("openai:funded", openai_readings(&data, CAPTURED_AT));
        if let Some(used) = other {
            state("openai:other", vec![week(used)]);
        }
        snapshot
            .balances
            .insert(AccountId::parse("openai:funded").unwrap(), funded);
        snapshot
    };
    let decide = |snapshot: &Snapshot| {
        decide(
            &policy,
            snapshot,
            &Intents::default(),
            Request {
                model: "gpt-6",
                ..Default::default()
            },
            CAPTURED_AT,
        )
    };
    let funded = openai_balances(&data);
    let account = |decision: Decision| match decision {
        Decision::Use { account, .. } => account.to_string(),
        other => panic!("expected a pick, got {other:?}"),
    };
    // Another account with room goes first, though the funded one is listed first.
    assert_eq!(
        account(decide(&snapshot(funded.clone(), Some(20.0)))),
        "openai:other"
    );
    // Everything else spent: the balance keeps serving past the spent week.
    assert_eq!(
        account(decide(&snapshot(funded, Some(100.0)))),
        "openai:funded"
    );
    // Without a balance behind it the spent week parks the account.
    assert!(!matches!(
        decide(&snapshot(Vec::new(), Some(100.0))),
        Decision::Use { .. }
    ));
}

/// A one-account policy whose account serves every model.
fn otter_policy(paid: jcode_routing_policy::config::PaidMode) -> Policy {
    let routing = jcode_routing_policy::config::RoutingConfig {
        paid,
        accounts: ["openai:otter"]
            .map(|id| jcode_routing_policy::config::AccountConfig {
                id: id.into(),
                ..Default::default()
            })
            .into(),
        ..Default::default()
    };
    Policy::from_config(&routing, &Default::default()).unwrap()
}

/// The owner's 7 Dec case: a fresh session on a weekly window at the soft
/// ceiling, with `mutate` shaping the credit report.
fn decision_at_the_ceiling(
    paid: jcode_routing_policy::config::PaidMode,
    mutate: impl FnOnce(&mut serde_json::Value),
) -> Decision {
    let data = usage_from(|json| {
        json["rate_limit"]["allowed"] = true.into();
        json["rate_limit"]["limit_reached"] = false.into();
        json["rate_limit"]["primary_window"]["used_percent"] = 95.into();
        mutate(json);
    });
    let account = AccountId::parse("openai:otter").unwrap();
    let mut snapshot = Snapshot::default();
    snapshot.accounts.insert(
        account.clone(),
        AccountState {
            readings: openai_readings(&data, CAPTURED_AT),
            ..Default::default()
        },
    );
    snapshot.balances.insert(account, openai_balances(&data));
    decide(
        &otter_policy(paid),
        &snapshot,
        &Intents::default(),
        Request {
            model: "gpt-6",
            ..Default::default()
        },
        CAPTURED_AT,
    )
}

#[test]
fn a_funded_account_at_the_soft_ceiling_runs_on_its_credit_balance() {
    match decision_at_the_ceiling(jcode_routing_policy::config::PaidMode::Auto, |_| {}) {
        Decision::Use {
            account, warnings, ..
        } => {
            assert_eq!(account.to_string(), "openai:otter");
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains("running on its credit balance")),
                "{warnings:?}"
            );
        }
        other => panic!("a funded account must serve past the soft ceiling, got {other:?}"),
    }
}

#[test]
fn a_window_at_the_soft_ceiling_without_usable_credits_is_gated() {
    for mutate in [
        |json: &mut serde_json::Value| {
            json["credits"]["has_credits"] = false.into();
            json["credits"]["unlimited"] = false.into();
            json["credits"]["balance"] = "0".into();
        },
        |json: &mut serde_json::Value| json["credits"]["overage_limit_reached"] = true.into(),
        |json: &mut serde_json::Value| json["spend_control"]["reached"] = true.into(),
    ] {
        let decision =
            decision_at_the_ceiling(jcode_routing_policy::config::PaidMode::Auto, mutate);
        assert!(
            matches!(decision, Decision::Gate { .. }),
            "expected a gate, got {decision:?}"
        );
    }
}

#[test]
fn a_funded_account_at_the_soft_ceiling_still_respects_paid_off() {
    let decision = decision_at_the_ceiling(jcode_routing_policy::config::PaidMode::Off, |_| {});
    assert!(
        matches!(decision, Decision::Gate { .. }),
        "paid off must not spend credits, got {decision:?}"
    );
}
