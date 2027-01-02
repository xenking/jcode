use super::*;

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
        capacity_state(two_readings(90.0, NOW + 100 * 3_600), vec![]),
    );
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
    assert_eq!(choose(25.0, Some("claude:low")), "claude:low");
    assert_eq!(choose(31.0, Some("claude:low")), "claude:high");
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
