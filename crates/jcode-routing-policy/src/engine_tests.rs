use std::collections::BTreeMap;

use crate::config::{
    AccountConfig, AccountKind, BudgetAction, BudgetConfig, MeterSource, OnLimit, PaidMode,
    PriorityConfig, RoutingConfig, Unit,
};
use crate::{
    AccountId, AccountState, Availability, CacheContext, Decision, GateOption, Intents, PaidIntent,
    Policy, Reading, Request, Role, Seam, Snapshot, Timed, Window, decide,
};

const NOW: i64 = 1_800_000_000;

fn id(raw: &str) -> AccountId {
    AccountId::parse(raw).expect("valid id")
}

fn account(raw: &str, kind: AccountKind, priority: u32) -> AccountConfig {
    AccountConfig {
        id: raw.into(),
        kind: Some(kind),
        priority: Some(PriorityConfig::Flat(priority)),
        ..AccountConfig::default()
    }
}

fn policy(accounts: Vec<AccountConfig>, budgets: Vec<BudgetConfig>) -> Policy {
    let routing = RoutingConfig {
        accounts,
        budgets,
        ..RoutingConfig::default()
    };
    Policy::from_config(&routing, &BTreeMap::new()).expect("valid policy")
}

fn pct(window: Window, used: f64) -> Reading {
    Reading {
        window,
        unit: Unit::Percent,
        used,
        limit: None,
        resets_at: Some(NOW + 3_600),
        model_class: None,
    }
}

fn snapshot(entries: Vec<(&str, Vec<Reading>)>) -> Snapshot {
    Snapshot {
        accounts: entries
            .into_iter()
            .map(|(raw, readings)| {
                (
                    id(raw),
                    AccountState {
                        readings,
                        availability: Availability::Ready,
                        grants: Vec::new(),
                        ..AccountState::default()
                    },
                )
            })
            .collect(),
        ..Snapshot::default()
    }
}

fn interactive(model: &str) -> Request<'_> {
    Request {
        model,
        model_class: None,
        role: Role::Interactive,
        current: None,
        ..Request::default()
    }
}

#[test]
fn routing_gate_does_not_offer_a_model_at_its_own_hard_wall() {
    let target = id("claude:team");
    let policy = policy(
        vec![account(target.as_str(), AccountKind::Subscription, 1)],
        vec![],
    );
    let mut fable = pct(Window::days(7), 100.0);
    fable.model_class = Some("fable".into());
    let mut meters = snapshot(vec![(
        target.as_str(),
        vec![pct(Window::days(7), 50.0), fable],
    )]);
    meters.balances.insert(
        target.clone(),
        vec![crate::Balance {
            unit: Unit::Usd,
            remaining: 100.0,
            resets_at: None,
            pays_past_limits: true,
        }],
    );
    let offered = |model, class| {
        crate::gate_switch(
            &policy,
            &meters,
            &Intents::default(),
            Request {
                model_class: Some(class),
                ..interactive(model)
            },
            &target,
            NOW,
        )
    };

    assert!(offered("claude-fable-5", "fable").is_none());
    assert!(offered("claude-fable-5-2", "fable").is_none());
    assert!(offered("claude-sonnet-5", "sonnet").is_some());
}

#[test]
fn exact_pin_admission_refuses_quota_overage_budgets_and_disabled_paid_spending() {
    let target = id("claude:team");
    let paid = id("claude");
    let mut fixture = policy(
        vec![
            account(target.as_str(), AccountKind::Subscription, 1),
            account(paid.as_str(), AccountKind::Metered, 2),
        ],
        vec![],
    );
    let mut readings = snapshot(vec![(target.as_str(), vec![pct(Window::days(7), 100.0)])]);
    readings.balances.insert(
        target.clone(),
        vec![crate::Balance {
            unit: Unit::Usd,
            remaining: 25.0,
            resets_at: None,
            pays_past_limits: true,
        }],
    );
    let check = |policy: &Policy, meters: &Snapshot, which: &AccountId| {
        crate::admit_exact_pin(
            policy,
            meters,
            &Intents::default(),
            interactive("claude-test"),
            which,
            NOW,
        )
    };
    assert!(
        check(&fixture, &readings, &target)
            .unwrap_err()
            .contains("would spend credits")
    );
    readings.balances.clear();
    assert!(check(&fixture, &readings, &target).is_err());

    let mut healthy = Snapshot::default();
    assert!(check(&fixture, &healthy, &target).is_ok());
    fixture.budgets.push(crate::Budget {
        name: "test-cap".into(),
        scope: crate::Scope::Account(target.clone()),
        meter: MeterSource::Ledger,
        window: Window::days(1),
        unit: Unit::Usd,
        warn: None,
        limit: 1.0,
        action: BudgetAction::Block,
    });
    healthy.ledger.insert("test-cap".into(), 2.0);
    assert!(
        check(&fixture, &healthy, &target)
            .unwrap_err()
            .contains("test-cap")
    );
    fixture.paid = PaidMode::Off;
    assert!(
        check(&fixture, &healthy, &paid)
            .unwrap_err()
            .contains("Paid spending is disabled")
    );
}

fn used(decision: &Decision) -> &str {
    match decision {
        Decision::Use { account, .. } => account.as_str(),
        other => panic!("expected Use, got {other:?}"),
    }
}

#[test]
fn class_priority_routes_families_to_different_accounts() {
    let mut team = account("claude:team", AccountKind::Subscription, 0);
    team.priority = Some(PriorityConfig::ByClass(
        [("fable".into(), 1), ("default".into(), 2)].into(),
    ));
    let mut max = account("claude:max", AccountKind::Subscription, 0);
    max.priority = Some(PriorityConfig::ByClass(
        [("fable".into(), 2), ("default".into(), 1)].into(),
    ));
    let policy = policy(vec![team, max], vec![]);
    let snap = Snapshot::default();

    let fable = Request {
        model_class: Some("fable"),
        ..interactive("claude-fable-5-2")
    };
    let sonnet = Request {
        model_class: Some("sonnet"),
        ..interactive("claude-sonnet-5-5")
    };
    assert_eq!(
        used(&decide(&policy, &snap, &Intents::default(), fable, NOW)),
        "claude:team"
    );
    assert_eq!(
        used(&decide(&policy, &snap, &Intents::default(), sonnet, NOW)),
        "claude:max"
    );
}

#[test]
fn model_globs_exclude_accounts_that_cannot_serve() {
    let mut ent = account("claude:ent", AccountKind::Subscription, 1);
    ent.models = vec!["claude-opus-*".into(), "claude-sonnet-*".into()];
    let policy = policy(
        vec![ent, account("claude:team", AccountKind::Subscription, 2)],
        vec![],
    );
    let snap = Snapshot::default();
    let decision = decide(
        &policy,
        &snap,
        &Intents::default(),
        interactive("claude-fable-5-2"),
        NOW,
    );
    assert_eq!(used(&decision), "claude:team");
    let decision = decide(
        &policy,
        &snap,
        &Intents::default(),
        interactive("claude-opus-5-5"),
        NOW,
    );
    assert_eq!(used(&decision), "claude:ent");
}

#[test]
fn provider_wall_moves_to_a_ready_sibling_even_when_the_budget_only_audits() {
    let a = id("claude:a");
    let policy = policy(
        vec![
            account(a.as_str(), AccountKind::Subscription, 0),
            account("claude:b", AccountKind::Subscription, 1),
        ],
        vec![BudgetConfig {
            name: "weekly-audit".into(),
            account: Some(a.to_string()),
            window: "1w".into(),
            unit: Unit::Percent,
            meter: MeterSource::Provider,
            limit: 95.0,
            action: BudgetAction::Audit,
            ..BudgetConfig::default()
        }],
    );
    let snap = snapshot(vec![
        (a.as_str(), vec![pct(Window::days(7), 99.0)]),
        ("claude:b", vec![pct(Window::days(7), 20.0)]),
    ]);
    let request = Request {
        current: Some(&a),
        cache: CacheContext {
            seam: Seam::Warm,
            ..CacheContext::default()
        },
        ..interactive("model-a")
    };
    assert_eq!(
        used(&decide(&policy, &snap, &Intents::default(), request, NOW)),
        "claude:b"
    );
}

#[test]
fn spent_subscription_window_moves_to_next_priority() {
    let policy = policy(
        vec![
            account("claude:a", AccountKind::Subscription, 1),
            account("claude:b", AccountKind::Subscription, 2),
        ],
        vec![],
    );
    let snap = snapshot(vec![
        (
            "claude:a",
            vec![pct(Window::hours(5), 96.0), pct(Window::days(7), 40.0)],
        ),
        ("claude:b", vec![pct(Window::hours(5), 10.0)]),
    ]);
    let decision = decide(&policy, &snap, &Intents::default(), interactive("m"), NOW);
    assert_eq!(used(&decision), "claude:b");
}

#[test]
fn subagents_leave_earlier_than_the_interactive_session() {
    let policy = policy(
        vec![
            account("claude:a", AccountKind::Subscription, 1),
            account("claude:b", AccountKind::Subscription, 2),
        ],
        vec![],
    );
    let snap = snapshot(vec![("claude:a", vec![pct(Window::days(7), 91.0)])]);
    let main = decide(&policy, &snap, &Intents::default(), interactive("m"), NOW);
    assert_eq!(used(&main), "claude:a");
    let sub = Request {
        role: Role::Subagent,
        ..interactive("m")
    };
    assert_eq!(
        used(&decide(&policy, &snap, &Intents::default(), sub, NOW)),
        "claude:b"
    );
}

#[test]
fn unreadable_meters_never_disqualify() {
    let policy = policy(
        vec![account("claude:a", AccountKind::Subscription, 1)],
        vec![],
    );
    let decision = decide(
        &policy,
        &Snapshot::default(),
        &Intents::default(),
        interactive("m"),
        NOW,
    );
    assert_eq!(used(&decision), "claude:a");
}

#[test]
fn model_scoped_window_only_counts_for_its_class() {
    let policy = policy(
        vec![
            account("claude:a", AccountKind::Subscription, 1),
            account("claude:b", AccountKind::Subscription, 2),
        ],
        vec![],
    );
    let mut fable_bar = pct(Window::days(7), 99.0);
    fable_bar.model_class = Some("fable".into());
    let snap = snapshot(vec![(
        "claude:a",
        vec![fable_bar, pct(Window::days(7), 50.0)],
    )]);
    let sonnet = Request {
        model_class: Some("sonnet"),
        ..interactive("claude-sonnet-5-5")
    };
    let fable = Request {
        model_class: Some("fable"),
        ..interactive("claude-fable-5-2")
    };
    assert_eq!(
        used(&decide(&policy, &snap, &Intents::default(), sonnet, NOW)),
        "claude:a"
    );
    assert_eq!(
        used(&decide(&policy, &snap, &Intents::default(), fable, NOW)),
        "claude:b"
    );
}

#[test]
fn paid_accounts_follow_the_paid_intent() {
    let mut routing_policy = policy(
        vec![
            account("claude:sub", AccountKind::Subscription, 1),
            account("claude:credits", AccountKind::Credits, 2),
        ],
        vec![],
    );
    let snap = snapshot(vec![("claude:sub", vec![pct(Window::hours(5), 100.0)])]);

    assert_eq!(
        used(&decide(
            &routing_policy,
            &snap,
            &Intents::default(),
            interactive("m"),
            NOW
        )),
        "claude:credits",
        "paid = auto falls back to credits"
    );

    routing_policy.paid = PaidMode::Off;
    let gated = decide(
        &routing_policy,
        &snap,
        &Intents::default(),
        interactive("m"),
        NOW,
    );
    let Decision::Gate { options, .. } = gated else {
        panic!("paid off must ask, got {gated:?}");
    };
    assert!(options.iter().any(
        |o| matches!(o, GateOption::Switch { account, .. } if account.as_str() == "claude:credits")
    ));

    let allow = Intents {
        paid: PaidIntent::AllowUntil(NOW + 60),
        ..Intents::default()
    };
    assert_eq!(
        used(&decide(
            &routing_policy,
            &snap,
            &allow,
            interactive("m"),
            NOW
        )),
        "claude:credits"
    );
    let expired = Intents {
        paid: PaidIntent::AllowUntil(NOW - 1),
        ..Intents::default()
    };
    assert!(matches!(
        decide(&routing_policy, &snap, &expired, interactive("m"), NOW),
        Decision::Gate { .. }
    ));
}

#[test]
fn everything_spent_asks_interactive_and_blocks_headless() {
    let policy = policy(
        vec![account("claude:a", AccountKind::Subscription, 1)],
        vec![],
    );
    let snap = snapshot(vec![("claude:a", vec![pct(Window::hours(5), 99.0)])]);
    let current = id("claude:a");
    let request = Request {
        current: Some(&current),
        ..interactive("m")
    };
    match decide(&policy, &snap, &Intents::default(), request, NOW) {
        Decision::Gate {
            options, reason, ..
        } => {
            assert!(reason.contains("claude:a 5h 99%"), "{reason}");
            assert!(options.contains(&GateOption::WaitUntil {
                resets_at: NOW + 3_600
            }));
            assert!(options.contains(&GateOption::Ack {
                account: current.clone()
            }));
        }
        other => panic!("expected Gate, got {other:?}"),
    }
    let headless = Request {
        role: Role::Headless,
        ..request
    };
    assert!(matches!(
        decide(&policy, &snap, &Intents::default(), headless, NOW),
        Decision::Block { .. }
    ));
}

#[test]
fn evicted_api_keys_supply_no_same_model_recovery_options() {
    let a = id("opencode-go:a");
    let b = id("opencode-go:b");
    let policy = policy(
        vec![
            account(a.as_str(), AccountKind::Subscription, 1),
            account(b.as_str(), AccountKind::Subscription, 2),
        ],
        vec![],
    );
    let mut snap = Snapshot::default();
    for account in [&a, &b] {
        snap.accounts
            .entry(account.clone())
            .or_default()
            .availability = Availability::Evicted { until: NOW + 1_800 };
    }
    let request = Request {
        current: Some(&b),
        ..interactive("deepseek-v4.1-flash")
    };

    assert_eq!(
        decide(&policy, &snap, &Intents::default(), request, NOW),
        Decision::Gate {
            account: Some(b),
            reason: "every account is unavailable".into(),
            options: Vec::new(),
            limit_reading: None,
        },
    );
}

#[test]
fn on_limit_ask_holds_the_session_even_with_a_fallback() {
    let mut a = account("claude:a", AccountKind::Subscription, 1);
    a.on_limit = OnLimit::Ask;
    let policy = policy(
        vec![a, account("claude:b", AccountKind::Subscription, 2)],
        vec![],
    );
    let snap = snapshot(vec![("claude:a", vec![pct(Window::hours(5), 97.0)])]);
    let current = id("claude:a");
    let request = Request {
        current: Some(&current),
        ..interactive("m")
    };
    let decision = decide(&policy, &snap, &Intents::default(), request, NOW);
    let Decision::Gate { options, .. } = decision else {
        panic!("expected Gate, got {decision:?}");
    };
    assert!(
        matches!(&options[0], GateOption::Switch { account, .. } if account.as_str() == "claude:b")
    );

    // The default `switch` moves without asking.
    let policy = self::policy(
        vec![
            account("claude:a", AccountKind::Subscription, 1),
            account("claude:b", AccountKind::Subscription, 2),
        ],
        vec![],
    );
    assert_eq!(
        used(&decide(&policy, &snap, &Intents::default(), request, NOW)),
        "claude:b"
    );
}

#[test]
fn ledger_budget_blocks_and_ack_cannot_override_block() {
    let budget = BudgetConfig {
        name: "hf-month".into(),
        provider: Some("huggingface".into()),
        meter: MeterSource::Ledger,
        window: "calendar-month".into(),
        unit: Unit::Usd,
        warn: Some(90.0),
        limit: 100.0,
        action: BudgetAction::Block,
        ..BudgetConfig::default()
    };
    let policy = policy(
        vec![account("huggingface", AccountKind::Metered, 1)],
        vec![budget],
    );
    let mut snap = Snapshot::default();

    snap.ledger.insert("hf-month".into(), 95.0);
    match decide(
        &policy,
        &snap,
        &Intents::default(),
        interactive("deepseek-ai/x"),
        NOW,
    ) {
        Decision::Use { warnings, .. } => assert!(warnings[0].contains("$95.00 of $100.00")),
        other => panic!("expected Use with warning, got {other:?}"),
    }

    snap.ledger.insert("hf-month".into(), 100.5);
    let acked = Intents {
        ack: Some(Timed {
            account: id("huggingface"),
            until: NOW + 600,
        }),
        ..Intents::default()
    };
    assert!(matches!(
        decide(&policy, &snap, &acked, interactive("deepseek-ai/x"), NOW),
        Decision::Block { .. }
    ));
}

#[test]
fn ack_clears_an_ask_budget_until_it_expires() {
    let budget = BudgetConfig {
        name: "credits".into(),
        account: Some("openai:codex".into()),
        window: "calendar-month".into(),
        unit: Unit::Credits,
        limit: 1_000.0,
        action: BudgetAction::Ask,
        ..BudgetConfig::default()
    };
    let policy = policy(
        vec![account("openai:codex", AccountKind::Credits, 1)],
        vec![budget],
    );
    let snap = snapshot(vec![(
        "openai:codex",
        vec![Reading {
            window: Window::CALENDAR_MONTH,
            unit: Unit::Credits,
            used: 1_200.0,
            limit: Some(5_000.0),
            resets_at: None,
            model_class: None,
        }],
    )]);
    let current = id("openai:codex");
    let request = Request {
        current: Some(&current),
        ..interactive("gpt-6.2-sol")
    };
    assert!(matches!(
        decide(&policy, &snap, &Intents::default(), request, NOW),
        Decision::Gate { .. }
    ));
    let ack = |until| Intents {
        ack: Some(Timed {
            account: current.clone(),
            until,
        }),
        ..Intents::default()
    };
    match decide(&policy, &snap, &ack(NOW + 600), request, NOW) {
        Decision::Use { warnings, .. } => assert!(warnings[0].contains("acknowledged")),
        other => panic!("expected Use, got {other:?}"),
    }
    assert!(matches!(
        decide(&policy, &snap, &ack(NOW - 1), request, NOW),
        Decision::Gate { .. }
    ));
}

#[test]
fn pin_wins_over_priority_and_blocks_when_unavailable() {
    let mut pinned = account("claude:b", AccountKind::Subscription, 2);
    pinned.models = vec!["m".into()];
    let policy = policy(
        vec![account("claude:a", AccountKind::Subscription, 1), pinned],
        vec![],
    );
    let pin = Intents {
        pin: Some(id("claude:b")),
        ..Intents::default()
    };
    let mut snap = Snapshot::default();
    assert_eq!(
        used(&decide(&policy, &snap, &pin, interactive("m"), NOW)),
        "claude:b"
    );
    assert!(matches!(
        decide(&policy, &snap, &pin, interactive("unserved-by-pin"), NOW),
        Decision::Block { .. }
    ));

    snap.accounts.insert(
        id("claude:b"),
        AccountState {
            readings: vec![],
            availability: Availability::EgressDown,
            grants: Vec::new(),
            ..AccountState::default()
        },
    );
    assert!(matches!(
        decide(&policy, &snap, &pin, interactive("m"), NOW),
        Decision::Block { .. }
    ));
}

#[test]
fn hold_applies_to_interactive_sessions_until_it_expires() {
    let policy = policy(
        vec![
            account("claude:a", AccountKind::Subscription, 1),
            account("claude:b", AccountKind::Subscription, 2),
        ],
        vec![],
    );
    let hold = |until| Intents {
        hold: Some(Timed {
            account: id("claude:b"),
            until,
        }),
        ..Intents::default()
    };
    let snap = Snapshot::default();
    assert_eq!(
        used(&decide(
            &policy,
            &snap,
            &hold(NOW + 60),
            interactive("m"),
            NOW
        )),
        "claude:b"
    );
    assert_eq!(
        used(&decide(
            &policy,
            &snap,
            &hold(NOW - 1),
            interactive("m"),
            NOW
        )),
        "claude:a"
    );
    let sub = Request {
        role: Role::Subagent,
        ..interactive("m")
    };
    assert_eq!(
        used(&decide(&policy, &snap, &hold(NOW + 60), sub, NOW)),
        "claude:a"
    );
}

#[test]
fn same_priority_prefers_lighter_load_and_equal_price_keeps_current() {
    let policy = policy(
        vec![
            account("opencode-go:a", AccountKind::Subscription, 1),
            account("opencode-go:b", AccountKind::Subscription, 1),
        ],
        vec![],
    );
    let snap = snapshot(vec![
        ("opencode-go:a", vec![pct(Window::hours(5), 60.0)]),
        ("opencode-go:b", vec![pct(Window::hours(5), 20.0)]),
    ]);
    assert_eq!(
        used(&decide(
            &policy,
            &snap,
            &Intents::default(),
            interactive("m"),
            NOW
        )),
        "opencode-go:b"
    );
    // Equal load, equal price: the account the session runs on keeps it.
    let even = snapshot(vec![
        ("opencode-go:a", vec![pct(Window::hours(5), 40.0)]),
        ("opencode-go:b", vec![pct(Window::hours(5), 40.0)]),
    ]);
    let current = id("opencode-go:b");
    let sticky = Request {
        current: Some(&current),
        ..interactive("m")
    };
    assert_eq!(
        used(&decide(&policy, &even, &Intents::default(), sticky, NOW)),
        "opencode-go:b"
    );
}

#[test]
fn eviction_expires_and_egress_down_skips() {
    let policy = policy(
        vec![
            account("claude:a", AccountKind::Subscription, 1),
            account("claude:b", AccountKind::Subscription, 2),
        ],
        vec![],
    );
    let mut snap = Snapshot::default();
    snap.accounts.insert(
        id("claude:a"),
        AccountState {
            readings: vec![],
            availability: Availability::Evicted { until: NOW + 30 },
            grants: Vec::new(),
            ..AccountState::default()
        },
    );
    assert_eq!(
        used(&decide(
            &policy,
            &snap,
            &Intents::default(),
            interactive("m"),
            NOW
        )),
        "claude:b"
    );
    assert_eq!(
        used(&decide(
            &policy,
            &snap,
            &Intents::default(),
            interactive("m"),
            NOW + 31
        )),
        "claude:a"
    );
}

#[test]
fn explicit_percent_budget_replaces_the_default_ceiling() {
    let budget = BudgetConfig {
        name: "weekly-to-99".into(),
        account: Some("claude:a".into()),
        window: "7d".into(),
        unit: Unit::Percent,
        limit: 99.0,
        action: BudgetAction::Switch,
        ..BudgetConfig::default()
    };
    let policy = policy(
        vec![
            account("claude:a", AccountKind::Subscription, 1),
            account("claude:b", AccountKind::Subscription, 2),
        ],
        vec![budget],
    );
    let snap = snapshot(vec![("claude:a", vec![pct(Window::days(7), 97.0)])]);
    assert_eq!(
        used(&decide(
            &policy,
            &snap,
            &Intents::default(),
            interactive("m"),
            NOW
        )),
        "claude:a"
    );
}

#[test]
fn no_account_serves_the_model() {
    let mut only = account("claude:a", AccountKind::Subscription, 1);
    only.models = vec!["claude-*".into()];
    let policy = policy(vec![only], vec![]);
    assert!(matches!(
        decide(
            &policy,
            &Snapshot::default(),
            &Intents::default(),
            interactive("gpt-6.2-sol"),
            NOW
        ),
        Decision::Block { .. }
    ));
}

fn pct_at(window: Window, used: f64, resets_at: i64) -> Reading {
    Reading {
        window,
        unit: Unit::Percent,
        used,
        limit: None,
        resets_at: Some(resets_at),
        model_class: None,
    }
}

/// A monthly credit grant with `month` of its period elapsed.
fn month_credits(used: f64, limit: f64, month: f64) -> Reading {
    Reading {
        window: Window::CALENDAR_MONTH,
        unit: Unit::Credits,
        used,
        limit: Some(limit),
        resets_at: Some(NOW + ((1.0 - month) * 30.0 * 86_400.0) as i64),
        model_class: None,
    }
}

fn ready(account: AccountId, readings: Vec<Reading>) -> (AccountId, AccountState) {
    (
        account,
        AccountState {
            readings,
            availability: Availability::Ready,
            grants: Vec::new(),
            ..AccountState::default()
        },
    )
}

// Rule 4: without demand history priority decides and no account is
// use-or-lose, however near its reset its spare room is.
#[test]
fn without_forecast_history_priority_decides_and_nothing_is_use_or_lose() {
    let policy = policy(
        vec![
            with_multiplier(account("claude:low", AccountKind::Subscription, 5), 1.0),
            with_multiplier(account("claude:high", AccountKind::Subscription, 1), 1.0),
        ],
        vec![],
    );
    let state = || {
        states_snapshot(
            vec![
                (
                    "claude:low",
                    capacity_state(two_readings(60.0, NOW + 36_000), vec![]),
                ),
                (
                    "claude:high",
                    capacity_state(two_readings(10.0, NOW + 120 * 3_600), vec![]),
                ),
            ],
            1.0,
        )
    };
    let mut absent = state();
    for account in absent.accounts.values_mut() {
        account.forecast_units_per_sec = None;
    }
    assert_eq!(
        used(&decide(
            &policy,
            &absent,
            &Intents::default(),
            interactive("m"),
            NOW
        )),
        "claude:high",
        "no history: priority only"
    );
    // Once a forecast exists, low's 40 units outlast the 10h demand it can
    // absorb, so the use-or-lose account goes first.
    assert_eq!(
        used(&decide(
            &policy,
            &state(),
            &Intents::default(),
            interactive("m"),
            NOW
        )),
        "claude:low"
    );
}

#[test]
fn credits_behind_their_pace_line_are_preferred() {
    let policy = policy(
        vec![
            account("openai:behind", AccountKind::Credits, 1),
            account("openai:ahead", AccountKind::Credits, 1),
        ],
        vec![],
    );
    let mut snap = Snapshot::default();
    snap.accounts.insert(
        id("openai:behind"),
        ready(
            id("openai:behind"),
            vec![month_credits(400.0, 1_000.0, 0.5)],
        )
        .1,
    );
    snap.accounts.insert(
        id("openai:ahead"),
        ready(id("openai:ahead"), vec![month_credits(700.0, 1_000.0, 0.5)]).1,
    );
    assert_eq!(
        used(&decide(
            &policy,
            &snap,
            &Intents::default(),
            interactive("gpt-6.2-sol"),
            NOW
        )),
        "openai:behind"
    );
}

// The incident: a 38k-token warm session on an account that still serves.
fn warm_pair(a: AccountState) -> (Policy, Snapshot, AccountId) {
    let policy = policy(
        vec![
            account("claude:a", AccountKind::Subscription, 1),
            account("claude:b", AccountKind::Subscription, 2),
        ],
        vec![],
    );
    let mut snap = Snapshot::default();
    snap.accounts.insert(id("claude:a"), a);
    snap.accounts.insert(
        id("claude:b"),
        ready(id("claude:b"), vec![pct(Window::hours(5), 10.0)]).1,
    );
    (policy, snap, id("claude:a"))
}

fn warm_request(current: &AccountId, seam: Seam) -> Request<'_> {
    Request {
        current: Some(current),
        cache: CacheContext {
            seam,
            context_tokens: 38_000.0,
            ..CacheContext::default()
        },
        ..interactive("m")
    }
}

fn state_at(used: f64, availability: Availability) -> AccountState {
    AccountState {
        readings: vec![pct(Window::hours(5), used)],
        availability,
        grants: Vec::new(),
        ..AccountState::default()
    }
}

fn moved_to(decision: &Decision) -> Option<&str> {
    match decision {
        Decision::Use {
            account,
            pending: None,
            ..
        }
        | Decision::CompactThenMove { account, .. } => Some(account.as_str()),
        _ => None,
    }
}

#[test]
fn warm_session_stays_on_an_account_past_the_soft_ceiling() {
    // 96% is over the 95% ceiling but under the provider's wall: it still serves.
    let (policy, snap, current) = warm_pair(state_at(96.0, Availability::Ready));
    let request = warm_request(&current, Seam::Warm);
    let decision = decide(&policy, &snap, &Intents::default(), request, NOW);
    let Decision::Use {
        account, pending, ..
    } = &decision
    else {
        panic!("a warm session on a serving account must stay, got {decision:?}");
    };
    assert_eq!(account.as_str(), "claude:a", "{decision:?}");
    assert_eq!(pending.as_ref().map(AccountId::as_str), Some("claude:b"));
}

#[test]
fn warm_session_moves_when_its_account_is_hard_blocked() {
    for blocked in [
        state_at(99.0, Availability::Ready),
        state_at(10.0, Availability::Evicted { until: NOW + 600 }),
        state_at(10.0, Availability::EgressDown),
    ] {
        let (policy, snap, current) = warm_pair(blocked);
        let request = warm_request(&current, Seam::Warm);
        let decision = decide(&policy, &snap, &Intents::default(), request, NOW);
        assert_eq!(moved_to(&decision), Some("claude:b"), "{decision:?}");
    }
}

#[test]
fn cold_session_moves_off_the_soft_ceiling() {
    let (policy, snap, current) = warm_pair(state_at(96.0, Availability::Ready));
    let request = warm_request(&current, Seam::Cold);
    let decision = decide(&policy, &snap, &Intents::default(), request, NOW);
    assert_eq!(moved_to(&decision), Some("claude:b"), "{decision:?}");
}

fn reason_of(decision: &Decision) -> &str {
    match decision {
        Decision::Use { reason, .. } | Decision::CompactThenMove { reason, .. } => reason,
        other => panic!("expected a move, got {other:?}"),
    }
}

#[test]
fn a_forced_move_names_why_the_account_could_not_serve() {
    let cases = [
        (
            state_at(99.0, Availability::Ready),
            vec!["claude:a", "5h", "99%"],
        ),
        (
            state_at(10.0, Availability::Evicted { until: NOW + 600 }),
            vec!["claude:a", "evicted"],
        ),
        (
            state_at(10.0, Availability::EgressDown),
            vec!["claude:a", "proxy"],
        ),
    ];
    for (blocked, needles) in cases {
        let (policy, snap, current) = warm_pair(blocked);
        let request = warm_request(&current, Seam::Warm);
        let decision = decide(&policy, &snap, &Intents::default(), request, NOW);
        for needle in needles {
            assert!(
                reason_of(&decision).contains(needle),
                "`{needle}` missing from: {}",
                reason_of(&decision)
            );
        }
    }
}

// The popover incident: another account is use-or-lose, so its room would be
// lost at the reset. That drains first for a session with nothing to lose,
// never for one with a warm cache.
fn pace_pair() -> (Policy, Snapshot, AccountId) {
    let policy = policy(
        vec![
            account("claude:otter", AccountKind::Subscription, 1),
            account("claude:fox", AccountKind::Subscription, 2),
        ],
        vec![],
    );
    let mut snap = Snapshot::default();
    snap.accounts.insert(
        id("claude:otter"),
        // 10 units of room against 100h of demand: it will all be used, so
        // there is nothing to lose by waiting.
        capacity_state(two_readings(90.0, NOW + 100 * 3_600), vec![]),
    );
    // 40 units of room with its weekly reset in 10h: use-or-lose.
    snap.accounts.insert(
        id("claude:fox"),
        capacity_state(two_readings(60.0, NOW + 10 * 3_600), vec![]),
    );
    for account in snap.accounts.values_mut() {
        account.forecast_units_per_sec = hourly(1.0);
    }
    (policy, snap, id("claude:otter"))
}

#[test]
fn a_warm_session_is_never_moved_for_use_or_lose() {
    let (policy, snap, current) = pace_pair();
    let decision = decide(
        &policy,
        &snap,
        &Intents::default(),
        warm_request(&current, Seam::Warm),
        NOW,
    );
    let Decision::Use {
        account, pending, ..
    } = &decision
    else {
        panic!("expected a stay, got {decision:?}");
    };
    assert_eq!(account.as_str(), "claude:otter");
    assert_eq!(pending.as_ref().map(AccountId::as_str), Some("claude:fox"));
    // The same account is taken once the cache is cold.
    let cold = decide(
        &policy,
        &snap,
        &Intents::default(),
        warm_request(&current, Seam::Cold),
        NOW,
    );
    assert_eq!(moved_to(&cold), Some("claude:fox"));
}

#[test]
fn a_new_session_starts_on_the_use_or_lose_account_without_leaving_anything() {
    let (policy, snap, current) = pace_pair();
    let decision = decide(
        &policy,
        &snap,
        &Intents::default(),
        warm_request(&current, Seam::Start),
        NOW,
    );
    assert_eq!(used(&decision), "claude:fox");
    assert!(
        !reason_of(&decision).contains("claude:otter"),
        "a new session has no account to leave: {}",
        reason_of(&decision)
    );
}

// ---- Use-or-lose on absolute capacity -------------------------------------

fn hourly(rate: f64) -> Option<f64> {
    Some(rate / 3_600.0)
}

fn with_multiplier(mut raw: AccountConfig, multiplier: f64) -> AccountConfig {
    raw.multiplier = Some(multiplier);
    raw
}

fn two_readings(week_used: f64, week_resets_at: i64) -> Vec<Reading> {
    vec![
        pct_at(Window::hours(5), 0.0, NOW + 5 * 3_600),
        pct_at(Window::days(7), week_used, week_resets_at),
    ]
}

fn weekly_grant_for(window: Window, expires_at: i64) -> crate::Grant {
    crate::Grant {
        expires_at,
        windows: vec![window],
        model_class: None,
    }
}

fn states_snapshot(entries: Vec<(&str, AccountState)>, forecast_hourly: f64) -> Snapshot {
    let mut snap = Snapshot::default();
    for (raw, mut state) in entries {
        state.forecast_units_per_sec = hourly(forecast_hourly);
        snap.accounts.insert(id(raw), state);
    }
    snap
}

fn capacity_state(readings: Vec<Reading>, grants: Vec<crate::Grant>) -> AccountState {
    AccountState {
        readings,
        availability: Availability::Ready,
        grants,
        ..AccountState::default()
    }
}

// U2: the team grant expires in 60h but the team can absorb all 115 units
// before then; the personal Max's 2000 units would outlast its 150h reset.
#[test]
fn u2_room_a_light_account_can_absorb_does_not_beat_an_urgent_large_plan() {
    let policy = policy(
        vec![
            with_multiplier(account("claude:team5x", AccountKind::Subscription, 0), 5.0),
            with_multiplier(account("claude:own20x", AccountKind::Subscription, 1), 20.0),
        ],
        vec![],
    );
    let snap = states_snapshot(
        vec![
            (
                "claude:team5x",
                capacity_state(
                    two_readings(77.0, NOW + 120 * 3_600),
                    vec![weekly_grant_for(Window::days(7), NOW + 60 * 3_600)],
                ),
            ),
            (
                "claude:own20x",
                capacity_state(two_readings(0.0, NOW + 150 * 3_600), vec![]),
            ),
        ],
        2.8,
    );
    let decision = decide(&policy, &snap, &Intents::default(), interactive("m"), NOW);
    assert_eq!(used(&decision), "claude:own20x", "{decision:?}");
    assert!(
        reason_of(&decision).contains("units would be lost"),
        "{}",
        reason_of(&decision)
    );
}

// U3: personal Max has 60% of a 20x week left and resets in 8h. Its 1200
// units are use-or-lose even though the higher-priority team seat is behind
// its weekly pace line.
#[test]
fn u3_low_priority_large_room_resetting_soon_is_use_or_lose() {
    let policy = policy(
        vec![
            with_multiplier(account("claude:team5x", AccountKind::Subscription, 0), 5.0),
            with_multiplier(account("claude:own20x", AccountKind::Subscription, 1), 20.0),
        ],
        vec![],
    );
    let snap = states_snapshot(
        vec![
            (
                "claude:team5x",
                capacity_state(two_readings(0.0, NOW + 150 * 3_600), vec![]),
            ),
            (
                "claude:own20x",
                capacity_state(two_readings(40.0, NOW + 8 * 3_600), vec![]),
            ),
        ],
        4.8,
    );
    let decision = decide(&policy, &snap, &Intents::default(), interactive("m"), NOW);
    assert_eq!(used(&decision), "claude:own20x", "{decision:?}");
    let reason = reason_of(&decision);
    assert!(
        reason.contains("1200 units") && reason.contains("reset in 8h"),
        "{reason}"
    );
}

// U6: a heavy week with a grant expiring in 38h on the low-priority personal
// Max: its 800 units would be lost before its reset.
#[test]
fn u6_heavy_week_grant_on_low_priority_drains_first() {
    let policy = policy(
        vec![
            with_multiplier(account("claude:team5x", AccountKind::Subscription, 0), 5.0),
            with_multiplier(account("claude:own20x", AccountKind::Subscription, 1), 20.0),
        ],
        vec![],
    );
    let snap = states_snapshot(
        vec![
            (
                "claude:team5x",
                capacity_state(two_readings(0.0, NOW + 90 * 3_600), vec![]),
            ),
            (
                "claude:own20x",
                capacity_state(
                    two_readings(60.0, NOW + 130 * 3_600),
                    vec![weekly_grant_for(Window::days(7), NOW + 38 * 3_600)],
                ),
            ),
        ],
        10.2667,
    );
    let decision = decide(&policy, &snap, &Intents::default(), interactive("m"), NOW);
    assert_eq!(used(&decision), "claude:own20x", "{decision:?}");
    let reason = reason_of(&decision);
    assert!(
        reason.contains("grant on claude:own20x expires in 38h"),
        "{reason}"
    );
}

// U8: both accounts are use-or-lose; the team grant expires in 62h, sooner
// than the higher-priority personal Max resets in 90h.
#[test]
fn u8_earlier_grant_deadline_beats_higher_priority_plan() {
    let policy = policy(
        vec![
            with_multiplier(account("claude:own20x", AccountKind::Subscription, 0), 20.0),
            with_multiplier(account("claude:team5x", AccountKind::Subscription, 1), 5.0),
        ],
        vec![],
    );
    let snap = states_snapshot(
        vec![
            (
                "claude:own20x",
                capacity_state(two_readings(0.0, NOW + 90 * 3_600), vec![]),
            ),
            (
                "claude:team5x",
                capacity_state(
                    two_readings(20.0, NOW + 120 * 3_600),
                    vec![weekly_grant_for(Window::days(7), NOW + 62 * 3_600)],
                ),
            ),
        ],
        5.6,
    );
    let decision = decide(&policy, &snap, &Intents::default(), interactive("m"), NOW);
    assert_eq!(used(&decision), "claude:team5x", "{decision:?}");
    assert!(
        reason_of(&decision).contains("grant on claude:team5x expires in 62h"),
        "{}",
        reason_of(&decision)
    );
}

// Hysteresis: the current account stays use-or-lose until its room falls
// below 0.7 of what it can absorb, so spending it does not bounce the session
// straight back to the higher-priority account.
#[test]
fn current_use_or_lose_account_stays_through_hysteresis_without_flapping() {
    let policy = policy(
        vec![
            with_multiplier(account("claude:high", AccountKind::Subscription, 1), 1.0),
            with_multiplier(account("claude:low", AccountKind::Subscription, 2), 1.0),
        ],
        vec![],
    );
    let choose = |low_used: f64, current: Option<&str>| {
        let snap = states_snapshot(
            vec![
                (
                    "claude:high",
                    capacity_state(two_readings(0.0, NOW + 100 * 3_600), vec![]),
                ),
                (
                    "claude:low",
                    capacity_state(two_readings(low_used, NOW + 10 * 3_600), vec![]),
                ),
            ],
            10.0,
        );
        let current = current.map(id);
        let request = Request {
            current: current.as_ref(),
            ..interactive("m")
        };
        used(&decide(&policy, &snap, &Intents::default(), request, NOW)).to_string()
    };
    // low: 75 units of room, absorb 100 -> 0.7 x absorb = 70, so as current it
    // remains use-or-lose and its 10h deadline wins.
    assert_eq!(choose(25.0, Some("claude:low")), "claude:low");
    // At 69 units of room it is below 0.7 x absorb and the priority account wins.
    assert_eq!(choose(31.0, Some("claude:low")), "claude:high");
    // Without being current, 75 units of room is not enough to be urgent.
    assert_eq!(choose(25.0, None), "claude:high");
}

// Measurement refines the plan default: the same 6% window room is 120 units
// at a measured $20/percent and only 6 units at the $1-per-percent default.
#[test]
fn measured_scale_refines_the_plan_prior() {
    let policy = policy(
        vec![
            with_multiplier(account("claude:other", AccountKind::Subscription, 1), 1.0),
            with_multiplier(account("claude:own", AccountKind::Subscription, 2), 1.0),
        ],
        vec![],
    );
    let own = capacity_state(two_readings(94.0, NOW + 8 * 3_600), vec![]);
    let mut snap = states_snapshot(
        vec![
            (
                "claude:other",
                capacity_state(two_readings(0.0, NOW + 150 * 3_600), vec![]),
            ),
            ("claude:own", own),
        ],
        5.0,
    );
    // 6% x 1x = 6 units < 40 absorbed in 8h: not urgent, priority wins.
    assert_eq!(
        used(&decide(
            &policy,
            &snap,
            &Intents::default(),
            interactive("m"),
            NOW
        )),
        "claude:other"
    );
    let own = snap.accounts.get_mut(&id("claude:own")).unwrap();
    own.measured_scale = Some(20.0);
    own.effective_scale = Some(20.0);
    own.scale_source = crate::ScaleSource::Measured;
    // 6% x 20x = 120 units >= 40 absorbed in 8h: use-or-lose wins.
    assert_eq!(
        used(&decide(
            &policy,
            &snap,
            &Intents::default(),
            interactive("m"),
            NOW
        )),
        "claude:own"
    );
}

#[test]
fn account_capacity_reports_room_deadline_and_use_or_lose() {
    let policy = policy(
        vec![with_multiplier(
            account("claude:own20x", AccountKind::Subscription, 1),
            20.0,
        )],
        vec![],
    );
    let snap = states_snapshot(
        vec![(
            "claude:own20x",
            capacity_state(
                two_readings(40.0, NOW + 8 * 3_600),
                vec![weekly_grant_for(Window::days(7), NOW + 2 * 3_600)],
            ),
        )],
        4.8,
    );
    let account = policy.account(&id("claude:own20x")).unwrap();
    let capacity = crate::account_capacity(&snap, account, None, None, NOW);
    assert_eq!(capacity.multiplier, 20.0);
    assert_eq!(capacity.measured_scale, None);
    assert_eq!(capacity.effective_scale, 20.0);
    assert_eq!(capacity.scale_source, crate::ScaleSource::PlanDefault);
    assert_eq!(capacity.scale_source.describe(), "plan default");
    assert_eq!(capacity.room_units, Some(1200.0));
    assert_eq!(capacity.deadline, Some(NOW + 2 * 3_600));
    assert_eq!(capacity.deadline_kind, Some(crate::DeadlineKind::Grant));
    assert!(capacity.use_or_lose);
}

#[test]
fn measured_and_derived_scales_compare_in_the_same_currency() {
    let policy = policy(
        vec![
            with_multiplier(account("claude:team5x", AccountKind::Subscription, 1), 5.0),
            with_multiplier(account("claude:own20x", AccountKind::Subscription, 2), 20.0),
        ],
        vec![],
    );
    let mut own = capacity_state(two_readings(40.0, NOW + 8 * 3_600), vec![]);
    own.measured_scale = Some(3.0);
    own.effective_scale = Some(3.0);
    own.scale_source = crate::ScaleSource::Measured;
    let mut team = capacity_state(two_readings(70.0, NOW + 8 * 3_600), vec![]);
    team.effective_scale = Some(0.75);
    team.scale_source = crate::ScaleSource::DerivedFrom(vec![id("claude:own20x")]);
    let snap = states_snapshot(vec![("claude:team5x", team), ("claude:own20x", own)], 10.0);
    let decision = decide(&policy, &snap, &Intents::default(), interactive("m"), NOW);
    assert_eq!(used(&decision), "claude:own20x", "{decision:?}");
    let own_capacity = crate::account_capacity(
        &snap,
        policy.account(&id("claude:own20x")).unwrap(),
        None,
        None,
        NOW,
    );
    assert_eq!(own_capacity.scale_source.describe(), "measured");
    let team_capacity = crate::account_capacity(
        &snap,
        policy.account(&id("claude:team5x")).unwrap(),
        None,
        None,
        NOW,
    );
    assert_eq!(
        team_capacity.scale_source.describe(),
        "derived from claude:own20x"
    );
}
