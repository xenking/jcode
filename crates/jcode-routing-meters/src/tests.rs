use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use chrono::{FixedOffset, TimeZone, Utc};
use jcode_routing_policy::config::{EgressConfig, RoutingConfig, Unit};
use jcode_routing_policy::{
    AccountId, Decision, Intents, Policy, Reading, Request, Role, Scope, Snapshot, Window, decide,
};

use crate::*;

const NOW: i64 = 1_800_000_000;

fn id(raw: &str) -> AccountId {
    AccountId::parse(raw).expect("valid id")
}

fn policy(src: &str) -> Policy {
    #[derive(serde::Deserialize)]
    struct Root {
        #[serde(default)]
        routing: RoutingConfig,
        #[serde(default)]
        egress: BTreeMap<String, EgressConfig>,
    }
    let root: Root = toml::from_str(src).expect("toml parses");
    Policy::from_config(&root.routing, &root.egress).expect("valid policy")
}

fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> i64 {
    Utc.with_ymd_and_hms(y, m, d, h, min, 0)
        .unwrap()
        .timestamp()
}

fn row(at: i64, account: &str, model: &str, usd: f64, tokens: u64) -> SpendRow {
    SpendRow {
        at,
        account: id(account),
        model: model.into(),
        usd,
        tokens,
    }
}

fn ledger() -> (tempfile::TempDir, Ledger) {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::at(dir.path().join("spend-ledger-v1.sqlite3"));
    (dir, ledger)
}

#[test]
fn window_labels_state_their_own_length() {
    assert_eq!(window_from_label("Rolling window"), Some(Window::hours(5)));
    assert_eq!(window_from_label("Weekly window"), Some(Window::days(7)));
    assert_eq!(
        window_from_label("Monthly window"),
        Some(Window::CALENDAR_MONTH)
    );
    assert_eq!(window_from_label("5-hour window"), Some(Window::hours(5)));
    assert_eq!(window_from_label("7-day window"), Some(Window::days(7)));
    assert_eq!(window_from_label("Fable 7d"), Some(Window::days(7)));
    assert_eq!(
        window_from_label("GPT-5.3-Codex-Spark (5h)"),
        Some(Window::hours(5))
    );
    assert_eq!(window_from_label("Included"), None);
    assert_eq!(window_from_label("unknown"), None);
}

#[test]
fn model_classes_use_known_families_then_slugs() {
    assert_eq!(model_class("Fable").as_deref(), Some("fable"));
    assert_eq!(model_class("Sonnet 4.5").as_deref(), Some("sonnet"));
    assert_eq!(model_class("claude-opus-4-1").as_deref(), Some("opus"));
    assert_eq!(
        model_class("Future Zenith 界").as_deref(),
        Some("future-zenith")
    );
    assert_eq!(model_class("界"), None);
}

#[test]
fn calendar_month_starts_at_local_midnight() {
    let east = FixedOffset::east_opt(11 * 3600).unwrap();
    let west = FixedOffset::west_opt(8 * 3600).unwrap();
    // 2026-12-01 00:30 in UTC+11 is still 2026-11-30 in UTC.
    let now = utc(2026, 11, 30, 13, 30);
    assert_eq!(
        window_start(Window::CALENDAR_MONTH, now, &east),
        Some(utc(2026, 11, 30, 13, 0))
    );
    assert_eq!(
        window_start(Window::CALENDAR_MONTH, now, &west),
        Some(utc(2026, 11, 1, 8, 0))
    );
    assert_eq!(
        window_start(Window::days(7), now, &Utc),
        Some(now - 7 * 86_400)
    );
}

#[test]
fn anchored_month_starts_and_resets_on_its_day() {
    let fifteenth = Window::Month { day: 15 };
    // Before the 15th the period began on the 15th of last month.
    let early = utc(2026, 1, 10, 12, 0);
    assert_eq!(
        window_start(fifteenth, early, &Utc),
        Some(utc(2025, 12, 15, 0, 0))
    );
    assert_eq!(
        window_reset(fifteenth, early, &Utc),
        Some(utc(2026, 1, 15, 0, 0))
    );
    // On the 15th itself a new period has begun.
    let on = utc(2026, 12, 15, 0, 0);
    assert_eq!(window_start(fifteenth, on, &Utc), Some(on));
    assert_eq!(
        window_reset(fifteenth, on, &Utc),
        Some(utc(2027, 1, 15, 0, 0))
    );
    assert_eq!(
        window_reset(Window::CALENDAR_MONTH, early, &Utc),
        Some(utc(2026, 2, 1, 0, 0))
    );
    // A rolling span loses nothing at one moment.
    assert_eq!(window_reset(Window::days(7), early, &Utc), None);
}

#[test]
fn ledger_sums_per_scope_and_span_window() {
    let (_dir, ledger) = ledger();
    for r in [
        row(NOW - 100, "huggingface", "meta/llama", 1.5, 1_000),
        row(NOW - 50, "huggingface", "qwen/qwen3", 2.0, 2_000),
        row(NOW - 40, "opencode-go:second", "glm-5", 4.0, 4_000),
        row(NOW - 40, "opencode-go", "glm-5", 8.0, 8_000),
        // Older than a 1h span.
        row(NOW - 7_200, "huggingface", "meta/llama", 100.0, 100_000),
        // Not yet happened.
        row(NOW + 10, "huggingface", "meta/llama", 100.0, 100_000),
    ] {
        ledger.record(&r).unwrap();
    }
    let hour = NOW - 3_600;
    let sum = |scope: Scope, unit| ledger.sum(&scope, unit, hour, NOW).unwrap();
    assert_eq!(sum(Scope::Account(id("huggingface")), Unit::Usd), 3.5);
    assert_eq!(
        sum(Scope::Account(id("huggingface")), Unit::Tokens),
        3_000.0
    );
    // Exact account: the labelled key and the bare credential are different accounts.
    assert_eq!(
        sum(Scope::Account(id("opencode-go:second")), Unit::Usd),
        4.0
    );
    assert_eq!(sum(Scope::Account(id("opencode-go")), Unit::Usd), 8.0);
    assert_eq!(sum(Scope::Provider("opencode-go".into()), Unit::Usd), 12.0);
    let glob = jcode_routing_policy::ModelGlob::parse("qwen/*").unwrap();
    assert_eq!(sum(Scope::Model(glob), Unit::Usd), 2.0);
    assert_eq!(
        ledger.sum(&Scope::Provider("x".into()), Unit::Percent, 0, NOW),
        None
    );
}

#[test]
fn ledger_month_total_follows_the_local_month_boundary() {
    let (_dir, ledger) = ledger();
    // 23:30 on Nov 30 and 00:10 on Dec 1, in UTC+11.
    ledger
        .record(&row(utc(2026, 11, 30, 12, 30), "huggingface", "m", 5.0, 5))
        .unwrap();
    ledger
        .record(&row(utc(2026, 11, 30, 13, 10), "huggingface", "m", 7.0, 7))
        .unwrap();
    let now = utc(2026, 11, 30, 13, 30);
    let scope = Scope::Account(id("huggingface"));
    let east = FixedOffset::east_opt(11 * 3600).unwrap();
    let from = window_start(Window::CALENDAR_MONTH, now, &east).unwrap();
    assert_eq!(ledger.sum(&scope, Unit::Usd, from, now), Some(7.0));
    let from = window_start(Window::CALENDAR_MONTH, now, &Utc).unwrap();
    assert_eq!(ledger.sum(&scope, Unit::Usd, from, now), Some(12.0));
}

#[test]
fn rows_without_spend_are_not_recorded() {
    let (_dir, ledger) = ledger();
    ledger
        .record(&row(NOW, "huggingface", "m", 0.0, 0))
        .unwrap();
    ledger
        .record(&row(NOW, "huggingface", "m", f64::NAN, 0))
        .unwrap();
    assert_eq!(
        ledger.sum(&Scope::Account(id("huggingface")), Unit::Tokens, 0, NOW + 1),
        Some(0.0)
    );
    ledger
        .record(&row(NOW, "huggingface", "m", f64::NAN, 3))
        .unwrap();
    assert_eq!(
        ledger.sum(&Scope::Account(id("huggingface")), Unit::Tokens, 0, NOW + 1),
        Some(3.0)
    );
    assert_eq!(
        ledger.sum(&Scope::Account(id("huggingface")), Unit::Usd, 0, NOW + 1),
        Some(0.0)
    );
}

fn reading(window: Window, used: f64, resets_at: Option<i64>) -> Reading {
    Reading {
        window,
        unit: Unit::Percent,
        used,
        limit: None,
        resets_at,
        model_class: None,
    }
}

#[test]
fn published_readings_expire_and_drop_rolled_over_windows() {
    let store = Published::new(600);
    let acct = id("opencode-go");
    store.publish(
        acct.clone(),
        NOW,
        vec![
            reading(Window::hours(5), 20.0, Some(NOW + 100)),
            reading(Window::days(7), 9.0, Some(NOW + 100_000)),
        ],
    );
    assert_eq!(store.get(&acct, NOW + 10).unwrap().len(), 2);
    // The five-hour window rolled over, so its old number is unknown now.
    let later = store.get(&acct, NOW + 200).unwrap();
    assert_eq!(later.len(), 1);
    assert_eq!(later[0].window, Window::days(7));
    // Too old to trust at all.
    assert!(store.get(&acct, NOW + 601).is_none());
    // A failed (empty) fetch removes the entry.
    store.publish(acct.clone(), NOW + 700, vec![]);
    assert!(store.get(&acct, NOW + 701).is_none());
    assert!(store.get(&id("other"), NOW).is_none());
}

struct Fixed(BTreeMap<AccountId, Vec<Reading>>);

impl Meters for Fixed {
    fn readings(&self, account: &AccountId, _now: i64) -> Option<Vec<Reading>> {
        self.0.get(account).cloned()
    }
}

const HF_POLICY: &str = r#"
    [[routing.accounts]]
    id = "claude:team"
    priority = 1

    [[routing.accounts]]
    id = "huggingface"
    kind = "metered"
    priority = 2

    [[routing.budgets]]
    name = "hf-month"
    provider = "huggingface"
    meter = "ledger"
    window = "calendar-month"
    unit = "usd"
    warn = 8
    limit = 10
    action = "ask"
"#;

#[test]
fn unreadable_meters_and_ledger_leave_no_entry() {
    let policy = policy(HF_POLICY);
    let dir = tempfile::tempdir().unwrap();
    // A directory where the database file should be cannot be opened.
    let blocked = Ledger::at(dir.path());
    let snapshot = build(
        &policy,
        NOW,
        &Fixed(BTreeMap::new()),
        Some(&blocked),
        None,
        &Utc,
    );
    assert!(snapshot.accounts.is_empty());
    assert!(snapshot.ledger.is_empty());
    // Without a ledger store at all the budget is equally unknown.
    let snapshot = build(&policy, NOW, &Fixed(BTreeMap::new()), None, None, &Utc);
    assert_eq!(snapshot, Snapshot::default());
}

#[test]
fn snapshot_cache_reuses_within_ttl_and_follows_the_policy() {
    let cache = SnapshotCache::new(Duration::from_secs(10));
    let a = policy(HF_POLICY);
    let b = policy(&HF_POLICY.replace("limit = 10", "limit = 11"));
    let t0 = Instant::now();
    let builds = std::cell::Cell::new(0);
    let get = |at: Instant, p: &Policy| {
        cache.get_at(at, p, || {
            builds.set(builds.get() + 1);
            Snapshot::default()
        })
    };
    get(t0, &a);
    get(t0 + Duration::from_secs(9), &a);
    assert_eq!(builds.get(), 1);
    get(t0 + Duration::from_secs(11), &a);
    assert_eq!(builds.get(), 2);
    get(t0 + Duration::from_secs(12), &b);
    assert_eq!(builds.get(), 3);
}

#[test]
fn slow_snapshot_build_does_not_hold_up_other_decisions() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    let cache = SnapshotCache::new(Duration::from_secs(10));
    let a = policy(HF_POLICY);
    let b = policy(&HF_POLICY.replace("limit = 10", "limit = 11"));
    let t0 = Instant::now();
    let expired = t0 + Duration::from_secs(11);
    let builds = AtomicUsize::new(0);
    let build = || {
        builds.fetch_add(1, Ordering::SeqCst);
        Snapshot::default()
    };
    cache.get_at(t0, &a, build);
    let (started_tx, started) = mpsc::channel();
    std::thread::scope(|scope| {
        // The history read behind a rebuild can take seconds under I/O load.
        // A failed assertion drops `release`, so the slow build still ends.
        let (release, release_rx) = mpsc::channel::<()>();
        let (cache, a, build) = (&cache, &a, &build);
        let slow = scope.spawn(move || {
            cache.get_at(expired, a, || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                build()
            })
        });
        started.recv().unwrap();
        let (done_tx, done) = mpsc::channel();
        for p in [a, &b] {
            let done_tx = done_tx.clone();
            scope.spawn(move || done_tx.send(cache.get_at(expired, p, build)).unwrap());
        }
        // Same policy: the expired snapshot. Other policy: its own build.
        for _ in 0..2 {
            done.recv_timeout(Duration::from_secs(5))
                .expect("a routing decision queued behind another snapshot build");
        }
        release.send(()).unwrap();
        slow.join().unwrap();
    });
    assert_eq!(builds.load(Ordering::SeqCst), 3);
    cache.get_at(expired + Duration::from_secs(1), &a, build);
    cache.get_at(expired + Duration::from_secs(1), &b, build);
    assert_eq!(builds.load(Ordering::SeqCst), 3);
}

#[test]
fn build_started_before_invalidation_does_not_replace_a_newer_snapshot() {
    use std::sync::mpsc;

    let marked = |value: f64| Snapshot {
        ledger: BTreeMap::from([("marker".to_string(), value)]),
        ..Snapshot::default()
    };
    let cache = SnapshotCache::new(Duration::from_secs(10));
    let a = policy(HF_POLICY);
    let t0 = Instant::now();
    std::thread::scope(|scope| {
        let (started_tx, started) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let (cache, a) = (&cache, &a);
        let old = scope.spawn(move || {
            cache.get_at(t0, a, || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                marked(1.0)
            })
        });
        started.recv().unwrap();
        // Spend was recorded: everything built before this point is stale.
        cache.invalidate();
        assert_eq!(cache.get_at(t0, a, || marked(2.0)), marked(2.0));
        release.send(()).unwrap();
        old.join().unwrap();
    });
    assert_eq!(cache.get_at(t0, &a, || marked(3.0)), marked(2.0));
}

#[test]
fn earlier_cold_build_finishing_last_does_not_replace_a_later_one() {
    use std::sync::mpsc;

    let marked = |value: f64| Snapshot {
        ledger: BTreeMap::from([("marker".to_string(), value)]),
        ..Snapshot::default()
    };
    let cache = SnapshotCache::new(Duration::from_secs(10));
    let a = policy(HF_POLICY);
    let t0 = Instant::now();
    std::thread::scope(|scope| {
        let (started_tx, started) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let (cache, a) = (&cache, &a);
        // No snapshot to fall back on yet, so both callers build.
        let first = scope.spawn(move || {
            cache.get_at(t0, a, || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                marked(1.0)
            })
        });
        started.recv().unwrap();
        assert_eq!(cache.get_at(t0, a, || marked(2.0)), marked(2.0));
        release.send(()).unwrap();
        first.join().unwrap();
    });
    assert_eq!(cache.get_at(t0, &a, || marked(3.0)), marked(2.0));
}

#[test]
fn panicking_build_lets_the_next_caller_rebuild() {
    let cache = SnapshotCache::new(Duration::from_secs(10));
    let a = policy(HF_POLICY);
    let t0 = Instant::now();
    cache.get_at(t0, &a, Snapshot::default);
    let expired = t0 + Duration::from_secs(11);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cache.get_at(expired, &a, || panic!("history read failed"))
    }));
    assert!(panicked.is_err());
    let rebuilt = std::cell::Cell::new(false);
    cache.get_at(expired, &a, || {
        rebuilt.set(true);
        Snapshot::default()
    });
    assert!(rebuilt.get());
}

#[test]
fn ledger_crossing_a_budget_flips_the_verdict_from_use_to_gate_and_block() {
    // Only the metered account, so the verdict is about its budget alone.
    let only_hf = HF_POLICY.replace(
        "id = \"claude:team\"",
        "id = \"claude:unused\"\n    models = [\"claude-*\"]",
    );
    let policy = policy(&only_hf);
    let (_dir, ledger) = ledger();
    let hf = id("huggingface");
    let now = utc(2026, 11, 15, 12, 0);
    let verdict = |ledger: &Ledger, role| {
        let snapshot = build(
            &policy,
            now,
            &Fixed(BTreeMap::new()),
            Some(ledger),
            None,
            &Utc,
        );
        decide(
            &policy,
            &snapshot,
            &Intents::default(),
            Request {
                model: "meta/llama",
                model_class: None,
                role,
                current: Some(&hf),
                ..Request::default()
            },
            now,
        )
    };
    ledger
        .record(&row(now - 100, "huggingface", "meta/llama", 5.0, 1))
        .unwrap();
    assert!(
        matches!(verdict(&ledger, Role::Interactive), Decision::Use { warnings, .. } if warnings.is_empty())
    );
    ledger
        .record(&row(now - 90, "huggingface", "meta/llama", 4.0, 1))
        .unwrap();
    // $9 of $10: still usable, with a warning.
    assert!(
        matches!(verdict(&ledger, Role::Interactive), Decision::Use { warnings, .. } if warnings.len() == 1)
    );
    ledger
        .record(&row(now - 80, "huggingface", "meta/llama", 1.0, 1))
        .unwrap();
    assert!(matches!(
        verdict(&ledger, Role::Interactive),
        Decision::Gate { .. }
    ));
    assert!(matches!(
        verdict(&ledger, Role::Headless),
        Decision::Block { .. }
    ));
    // Last month's spend does not count toward this month's budget.
    let (_dir2, old) = ledger_with_old_spend(now);
    assert!(matches!(
        verdict(&old, Role::Interactive),
        Decision::Use { .. }
    ));
}

fn ledger_with_old_spend(now: i64) -> (tempfile::TempDir, Ledger) {
    let (dir, ledger) = ledger();
    ledger
        .record(&row(
            now - 20 * 86_400,
            "huggingface",
            "meta/llama",
            50.0,
            1,
        ))
        .unwrap();
    (dir, ledger)
}

#[test]
fn readings_reach_the_engine_through_the_snapshot() {
    let policy = policy(HF_POLICY);
    let team = id("claude:team");
    let meters = Fixed(BTreeMap::from([(
        team.clone(),
        vec![reading(Window::days(7), 99.0, Some(NOW + 3_600))],
    )]));
    let snapshot = build(&policy, NOW, &meters, None, None, &Utc);
    assert_eq!(snapshot.accounts[&team].readings.len(), 1);
    let decision = decide(
        &policy,
        &snapshot,
        &Intents::default(),
        Request {
            model: "claude-x",
            model_class: None,
            role: Role::Interactive,
            current: Some(&team),
            ..Request::default()
        },
        NOW,
    );
    // The spent subscription hands over to the next account.
    assert!(matches!(decision, Decision::Use { account, .. } if account == id("huggingface")));
}

struct Funded;

impl Meters for Funded {
    fn readings(&self, _account: &AccountId, _now: i64) -> Option<Vec<Reading>> {
        None
    }
    fn balances(&self, account: &AccountId, _now: i64) -> Vec<jcode_routing_policy::Balance> {
        (account.as_str() == "claude:team")
            .then_some(jcode_routing_policy::Balance {
                unit: Unit::Credits,
                remaining: 12.5,
                resets_at: None,
                pays_past_limits: false,
            })
            .into_iter()
            .collect()
    }
}

#[test]
fn a_balance_reaches_the_snapshot_without_any_window_reading() {
    let policy = policy(HF_POLICY);
    let snapshot = build(&policy, NOW, &Funded, None, None, &Utc);
    assert_eq!(snapshot.balances.len(), 1);
    assert_eq!(snapshot.balances[&id("claude:team")][0].remaining, 12.5);
    assert!(snapshot.accounts.is_empty());
}

fn request_history(path: &std::path::Path) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TABLE requests (
           request_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, at TEXT NOT NULL,
           provider TEXT NOT NULL, model TEXT NOT NULL, api_method TEXT NOT NULL,
           cached_input INTEGER NOT NULL DEFAULT 0, uncached_input INTEGER NOT NULL DEFAULT 0,
           output INTEGER NOT NULL DEFAULT 0, miss_reason TEXT, missed_tokens INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE request_stats (
           request_id TEXT PRIMARY KEY, cache_write INTEGER,
           cost_micros INTEGER, estimated_cost INTEGER NOT NULL DEFAULT 0);",
    )
    .unwrap();
    db
}

fn add_request(
    db: &rusqlite::Connection,
    id: &str,
    at: i64,
    provider: &str,
    api_method: &str,
    cost_micros: Option<i64>,
) {
    let stamp = chrono::DateTime::<Utc>::from_timestamp(at, 0)
        .unwrap()
        .to_rfc3339();
    db.execute(
        "INSERT INTO requests(request_id, session_id, at, provider, model, api_method)
         VALUES (?1, 's', ?2, ?3, 'm', ?4)",
        rusqlite::params![id, stamp, provider, api_method],
    )
    .unwrap();
    db.execute(
        "INSERT INTO request_stats(request_id, cost_micros, estimated_cost)
         VALUES (?1, ?2, ?3)",
        rusqlite::params![id, cost_micros, i64::from(cost_micros.is_some())],
    )
    .unwrap();
}

#[test]
fn request_history_forecasts_owner_demand_and_calibrates_multiplier() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("request-usage-v1.sqlite3");
    let db = request_history(&path);
    // History predates the weekly window so calibration can price it.
    add_request(
        &db,
        "old",
        NOW - 5 * 86_400,
        "claude",
        "claude-oauth@team",
        Some(0),
    );
    // Inside the trailing week: both team and own count for the owner's demand.
    add_request(
        &db,
        "team-1",
        NOW - 3_600,
        "claude",
        "claude-oauth@team",
        Some(400_000_000),
    );
    add_request(
        &db,
        "team-2",
        NOW - 2 * 86_400,
        "claude",
        "claude-oauth@team",
        Some(400_000_000),
    );
    add_request(
        &db,
        "own-1",
        NOW - 600,
        "claude",
        "claude-oauth@own",
        Some(100_000_000),
    );
    // Another provider and an out-of-window row do not distort either answer.
    add_request(
        &db,
        "other",
        NOW - 600,
        "openai",
        "openai-oauth@x",
        Some(900_000_000),
    );
    add_request(
        &db,
        "stale",
        NOW - 8 * 86_400,
        "claude",
        "claude-oauth@team",
        Some(900_000_000),
    );
    let history = UsageHistory::at(&path);
    let forecast = history.forecasts(&["claude".into()], NOW).unwrap()["claude"];
    // $800 from team turns plus $100 from own, $900 across all accounts.
    let expected = 900.0 / 604_800.0;
    assert!(
        (forecast - expected).abs() < 1e-12,
        "forecast {forecast} != {expected}"
    );

    // Weekly window began 4 days ago; $8 of team turns moved it 40 points.
    let team = id("claude:team");
    let readings = vec![Reading {
        window: Window::days(7),
        unit: Unit::Percent,
        used: 40.0,
        limit: None,
        resets_at: Some(NOW + 3 * 86_400),
        model_class: None,
    }];
    assert_eq!(history.measured_scale(&team, &readings, NOW), Some(20.0));

    // An unpriced turn in the window makes the measurement incomplete.
    add_request(
        &db,
        "unpriced",
        NOW - 60,
        "claude",
        "claude-oauth@team",
        None,
    );
    assert_eq!(history.measured_scale(&team, &readings, NOW), None);

    // Too small a movement is not enough to refine the prior.
    let tiny = vec![Reading {
        used: 4.0,
        ..readings[0].clone()
    }];
    assert_eq!(history.measured_scale(&team, &tiny, NOW), None);
}

/// The indexed text-range queries answer exactly what the old
/// `julianday()`/`lower()` queries did, on mixed-case providers and window
/// edges, and the planner serves them from `requests_provider_at`.
#[test]
fn request_history_queries_match_julianday_lower_and_use_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let db = request_history(&dir.path().join("request-usage-v1.sqlite3"));
    db.execute_batch("CREATE INDEX requests_provider_at ON requests(provider COLLATE NOCASE, at);")
        .unwrap();
    let (from, to) = ("2026-12-10T00:00:00+00:00", "2026-12-17T00:00:00+00:00");
    let stamps = [
        "2026-12-09T23:59:59+00:00",
        "2026-12-10T00:00:00+00:00",
        "2026-12-10T00:00:00.000+00:00",
        "2026-12-10T00:00:00.000001+00:00",
        "2026-12-14T12:00:00.123456789+00:00",
        "2026-12-16T23:59:59+00:00",
        "2026-12-17T00:00:00+00:00",
        "2026-12-17T00:00:00.500+00:00",
        "2026-12-17T00:00:01+00:00",
    ];
    let providers = [
        "Claude",
        "claude",
        "CLAUDE",
        "OpenAI",
        "Cursor",
        "claude-oauth",
    ];
    let mut n = 0;
    for stamp in stamps {
        for provider in providers {
            n += 1;
            db.execute(
                "INSERT INTO requests(request_id, session_id, at, provider, model, api_method)
                 VALUES (?1, 's', ?2, ?3, 'm', ?4)",
                rusqlite::params![format!("r{n}"), stamp, provider, "api@x"],
            )
            .unwrap();
            db.execute(
                "INSERT INTO request_stats(request_id, cost_micros) VALUES (?1, ?2)",
                rusqlite::params![format!("r{n}"), n * 10],
            )
            .unwrap();
        }
    }
    let families: Vec<String> = vec!["claude".into(), "claude-oauth".into()];
    let marks = crate::history::placeholders(3, families.len());
    let args: Vec<String> = [from, to]
        .iter()
        .map(|s| s.to_string())
        .chain(families.clone())
        .collect();
    let run = |sql: &str| -> (i64, i64, i64) {
        db.query_row(sql, rusqlite::params_from_iter(args.iter()), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap()
    };
    let old = run(&format!(
        "SELECT COUNT(*), COUNT(s.cost_micros), COALESCE(SUM(s.cost_micros), 0)
         FROM requests r LEFT JOIN request_stats s USING(request_id)
         WHERE julianday(r.at) >= julianday(?1) AND julianday(r.at) <= julianday(?2)
           AND lower(r.provider) IN ({marks})"
    ));
    let new_sql = crate::history::spend_sql("", &marks);
    assert_eq!(run(&new_sql), old);
    assert!(old.0 > 0 && old.0 < i64::try_from(stamps.len() * 4).unwrap());
    // A sub-millisecond stamp just before `from` is outside the window. The old
    // `julianday()` query may round it onto the bound; the text range must not.
    db.execute(
        "INSERT INTO requests(request_id, session_id, at, provider, model, api_method)
         VALUES ('edge', 's', '2026-12-09T23:59:59.999999+00:00', 'Claude', 'm', 'api@x')",
        [],
    )
    .unwrap();
    assert_eq!(run(&new_sql), old);

    let plan = |sql: &str, params: &[String]| -> String {
        let mut stmt = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
            r.get::<_, String>(3)
        })
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<_>>()
        .join("\n")
    };
    for sql in [new_sql, crate::history::forecast_sql(&marks)] {
        let plan = plan(&sql, &args);
        assert!(
            plan.contains("SEARCH r USING INDEX requests_provider_at"),
            "{plan}"
        );
    }
    let plan = plan(
        "SELECT MIN(at) FROM requests WHERE provider COLLATE NOCASE = ?1",
        &["claude".to_string()],
    );
    assert!(plan.contains("requests_provider_at"), "{plan}");

    let old_earliest: String = db
        .query_row(
            "SELECT at FROM requests WHERE lower(provider) IN (?1, ?2) ORDER BY julianday(at) LIMIT 1",
            rusqlite::params_from_iter(families.iter()),
            |r| r.get(0),
        )
        .unwrap();
    let want = chrono::DateTime::parse_from_rfc3339(&old_earliest)
        .unwrap()
        .timestamp();
    assert_eq!(
        crate::history::earliest_request(&db, &families).unwrap(),
        Some(want)
    );
    assert_eq!(
        crate::history::earliest_request(&db, &["nobody".to_string()]).unwrap(),
        None
    );
}

#[test]
fn request_history_reports_failed_reads_without_fabricating_demand() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static REPORTED_ERRORS: AtomicUsize = AtomicUsize::new(0);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("request-usage-v1.sqlite3");
    let providers = ["claude".to_string()];
    let history = UsageHistory::at(&path).with_read_error_reporter(|_| {
        REPORTED_ERRORS.fetch_add(1, Ordering::Relaxed);
    });
    assert!(history.forecasts(&providers, NOW).is_none());
    assert_eq!(REPORTED_ERRORS.load(Ordering::Relaxed), 0);

    // An existing SQLite database without the ledger schema fails query preparation.
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE unrelated (id INTEGER)")
        .unwrap();
    drop(db);
    assert!(history.forecasts(&providers, NOW).is_none());
    assert_eq!(REPORTED_ERRORS.load(Ordering::Relaxed), 1);
}

#[test]
fn build_joins_request_history_into_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("request-usage-v1.sqlite3");
    let db = request_history(&path);
    add_request(
        &db,
        "old",
        NOW - 5 * 86_400,
        "claude",
        "claude-oauth@team",
        Some(0),
    );
    add_request(
        &db,
        "team",
        NOW - 3_600,
        "claude",
        "claude-oauth@team",
        Some(800_000_000),
    );
    let history = UsageHistory::at(&path);
    let policy = policy(&HF_POLICY.replace("kind = \"metered\"", "kind = \"subscription\""));
    let team = id("claude:team");
    let meters = Fixed(BTreeMap::from([(
        team.clone(),
        vec![Reading {
            window: Window::days(7),
            unit: Unit::Percent,
            used: 40.0,
            limit: None,
            resets_at: Some(NOW + 3 * 86_400),
            model_class: None,
        }],
    )]));
    let snapshot = build(&policy, NOW, &meters, None, Some(&history), &Utc);
    assert!(
        snapshot.accounts[&team]
            .forecast_units_per_sec
            .is_some_and(|rate| (rate - 800.0 / 604_800.0).abs() < 1e-12),
        "{:?}",
        snapshot.accounts[&team].forecast_units_per_sec
    );
    assert_eq!(snapshot.accounts[&team].measured_scale, Some(20.0));
    assert_eq!(snapshot.accounts[&team].effective_scale, Some(20.0));
    assert_eq!(
        snapshot.accounts[&team].scale_source,
        jcode_routing_policy::ScaleSource::Measured
    );
}

#[test]
fn calibrated_20x_sibling_derives_the_5x_effective_scale() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("request-usage-v1.sqlite3");
    let db = request_history(&path);
    // The provider's measured base is $3.00 / 20x = $0.15 per 1x percent.
    // The team seat's 5x plan therefore has an effective $0.75 per percent,
    // not the old $5 plan-default number.
    add_request(
        &db,
        "baseline",
        NOW - 8 * 86_400,
        "claude",
        "claude-oauth@own20x",
        Some(0),
    );
    add_request(
        &db,
        "own-spend",
        NOW - 3_600,
        "claude",
        "claude-oauth@own20x",
        Some(120_000_000),
    );
    // Unattributed owner demand brings the trailing-week total to $1680,
    // i.e. 10 units/hour against an 8h deadline (80 units absorbed).
    add_request(
        &db,
        "owner-demand",
        NOW - 7_200,
        "claude",
        "claude-oauth",
        Some(1_560_000_000),
    );
    let history = UsageHistory::at(&path);
    let policy = policy(
        r#"
        [[routing.accounts]]
        id = "claude:team5x"
        priority = 1
        multiplier = 5

        [[routing.accounts]]
        id = "claude:own20x"
        priority = 2
        multiplier = 20
        "#,
    );
    let reader = |used: f64| {
        vec![
            Reading {
                window: Window::hours(5),
                unit: Unit::Percent,
                used: 0.0,
                limit: None,
                resets_at: Some(NOW + 5 * 3_600),
                model_class: None,
            },
            Reading {
                window: Window::days(7),
                unit: Unit::Percent,
                used,
                limit: None,
                resets_at: Some(NOW + 8 * 3_600),
                model_class: None,
            },
        ]
    };
    let team = id("claude:team5x");
    let own = id("claude:own20x");
    let meters = Fixed(BTreeMap::from([
        (team.clone(), reader(70.0)),
        (own.clone(), reader(40.0)),
    ]));
    let snapshot = build(&policy, NOW, &meters, None, Some(&history), &Utc);
    assert_eq!(snapshot.accounts[&own].measured_scale, Some(3.0));
    assert_eq!(snapshot.accounts[&own].effective_scale, Some(3.0));
    assert_eq!(
        snapshot.accounts[&own].scale_source,
        jcode_routing_policy::ScaleSource::Measured
    );
    assert_eq!(snapshot.accounts[&team].measured_scale, None);
    assert_eq!(snapshot.accounts[&team].effective_scale, Some(0.75));
    assert_eq!(
        snapshot.accounts[&team].scale_source,
        jcode_routing_policy::ScaleSource::DerivedFrom(vec![own.clone()])
    );
    let decision = decide(
        &policy,
        &snapshot,
        &Intents::default(),
        Request {
            model: "claude-sonnet-5-5",
            role: Role::Interactive,
            ..Request::default()
        },
        NOW,
    );
    // With the consistent scale team5x has 30 x 0.75 = 22.5 units, under
    // the 80 unit absorb; own20x has 60 x 3.0 = 180 units and wins.
    assert!(
        matches!(&decision, Decision::Use { account, .. } if account == &own),
        "{decision:?}"
    );
}

#[test]
fn an_uncalibrated_provider_uses_the_plan_default_scale() {
    let policy = policy(
        r#"
        [[routing.accounts]]
        id = "claude:team5x"
        priority = 1
        multiplier = 5
        "#,
    );
    let team = id("claude:team5x");
    let meters = Fixed(BTreeMap::from([(
        team.clone(),
        vec![Reading {
            window: Window::days(7),
            unit: Unit::Percent,
            used: 10.0,
            limit: None,
            resets_at: Some(NOW + 8 * 3_600),
            model_class: None,
        }],
    )]));
    let snapshot = build(&policy, NOW, &meters, None, None, &Utc);
    assert_eq!(snapshot.accounts[&team].measured_scale, None);
    assert_eq!(snapshot.accounts[&team].effective_scale, Some(5.0));
    assert_eq!(
        snapshot.accounts[&team].scale_source,
        jcode_routing_policy::ScaleSource::PlanDefault
    );
}

#[test]
fn several_calibrated_accounts_use_their_median_base_for_siblings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("request-usage-v1.sqlite3");
    let db = request_history(&path);
    add_request(
        &db,
        "baseline",
        NOW - 8 * 86_400,
        "claude",
        "claude-oauth@ten10x",
        Some(0),
    );
    // ten: $1 / percent over 50 points; twenty: $6 / percent over 50 points.
    add_request(
        &db,
        "ten",
        NOW - 3_600,
        "claude",
        "claude-oauth@ten10x",
        Some(50_000_000),
    );
    add_request(
        &db,
        "twenty",
        NOW - 3_600,
        "claude",
        "claude-oauth@twenty20x",
        Some(300_000_000),
    );
    let history = UsageHistory::at(&path);
    let policy = policy(
        r#"
        [[routing.accounts]]
        id = "claude:ten10x"
        multiplier = 10

        [[routing.accounts]]
        id = "claude:twenty20x"
        multiplier = 20

        [[routing.accounts]]
        id = "claude:seat5x"
        multiplier = 5
        "#,
    );
    let ten = id("claude:ten10x");
    let twenty = id("claude:twenty20x");
    let seat = id("claude:seat5x");
    let weekly = |used: f64| {
        vec![Reading {
            window: Window::days(7),
            unit: Unit::Percent,
            used,
            limit: None,
            resets_at: Some(NOW + 8 * 3_600),
            model_class: None,
        }]
    };
    let meters = Fixed(BTreeMap::from([
        (ten.clone(), weekly(50.0)),
        (twenty.clone(), weekly(50.0)),
        (seat.clone(), weekly(50.0)),
    ]));
    let snapshot = build(&policy, NOW, &meters, None, Some(&history), &Utc);
    assert_eq!(snapshot.accounts[&ten].measured_scale, Some(1.0));
    assert_eq!(snapshot.accounts[&twenty].measured_scale, Some(6.0));
    // Ratios are 1/10 = 0.10 and 6/20 = 0.30; median base 0.20 -> 5x = 1.0.
    assert_eq!(snapshot.accounts[&seat].effective_scale, Some(1.0));
    assert_eq!(
        snapshot.accounts[&seat].scale_source,
        jcode_routing_policy::ScaleSource::DerivedFrom(vec![ten.clone(), twenty.clone()])
    );
}

#[test]
fn mixed_policy_capacity_matches_provider_only_routing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("request-usage-v1.sqlite3");
    let db = request_history(&path);
    let history = UsageHistory::at(&path);
    let config = |name: &str| format!("[[routing.accounts]]\nid = \"{name}\"\npriority = 1\n");
    let names = ["claude:team", "openai:team", "openai:other"];
    let mixed = policy(&names.map(config).join(""));
    let weekly = reading(Window::days(7), 1.0, Some(NOW + 86_400));
    let meters = Fixed(names.map(|name| (id(name), vec![weekly.clone()])).into());
    let capacity = |policy: &Policy, name: &str| {
        let snapshot = build(policy, NOW, &meters, None, Some(&history), &Utc);
        jcode_routing_policy::account_capacity(
            &snapshot,
            policy.account(&id(name)).unwrap(),
            None,
            None,
            NOW,
        )
    };
    let request =
        |key, provider, method, cost| add_request(&db, key, NOW - 100, provider, method, cost);
    request("main", "OpenAI", "openai-oauth@team", Some(70_000_000));
    request("other", "codex", "openai-oauth@other", Some(70_000_000));
    request("unpriced", "claude", "claude-oauth@team", None);
    let unknown = capacity(&mixed, names[0]);
    assert_eq!(unknown.absorb_units, None);
    assert!(!unknown.use_or_lose);
    request(
        "claude",
        "Anthropic",
        "claude-oauth@team",
        Some(700_000_000),
    );
    for (name, expected) in names.into_iter().zip([100.0, 20.0, 20.0]) {
        let cap = capacity(&mixed, name);
        assert_eq!(cap, capacity(&policy(&config(name)), name));
        assert!((cap.absorb_units.unwrap() - expected).abs() < 1e-9);
        assert_eq!(cap.use_or_lose, expected < 99.0);
    }
}
