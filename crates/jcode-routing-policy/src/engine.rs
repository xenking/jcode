//! `decide`: which account serves the next request, as a pure function.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use crate::config::{BudgetAction, MeterSource, OnLimit, PaidMode, Unit};
use crate::economics::{
    Balance, CacheContext, Grant, Leave, Options, Pool, Redemption, SWEEP_BEFORE_EXPIRY_SECS, Seam,
    grant_wastes,
};
use crate::policy::{Account, AccountId, Budget, Policy, Scope, Window};

/// A percent window this full is a wall the provider enforces: the account
/// can no longer serve. The soft ceiling (`limit_pct`) only steers choices.
const HARD_LIMIT_PCT: f64 = 99.0;

/// One usage window an account reports right now.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub window: Window,
    pub unit: Unit,
    /// Percent (0..=100) for [`Unit::Percent`], otherwise an amount in `unit`.
    pub used: f64,
    /// The provider's own cap for non-percent units, when it reports one.
    pub limit: Option<f64>,
    /// Unix seconds.
    pub resets_at: Option<i64>,
    /// A window that only counts for one model class (`opus`, `fable`, ...).
    pub model_class: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Availability {
    #[default]
    Ready,
    /// Consecutive failures took the account out until `until` (unix seconds).
    Evicted { until: i64 },
    /// Its required egress proxy is unreachable.
    EgressDown,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AccountState {
    pub readings: Vec<Reading>,
    pub availability: Availability,
    /// Reset grants not yet redeemed.
    pub grants: Vec<Grant>,
    /// Measured scale in API-equivalent USD per percent: cost of served turns
    /// divided by the percent the window moved.
    pub measured_scale: Option<f64>,
    /// Effective USD-per-percent scale the snapshot derived for this account.
    /// `None` falls back to the plan default of $1 per 1x percent.
    pub effective_scale: Option<f64>,
    /// Where `effective_scale` came from: its own measurement, a calibrated
    /// sibling's provider base, or the $1 plan default.
    pub scale_source: ScaleSource,
}

/// Everything measured, gathered by the daemon before each decision. Accounts
/// missing from `accounts` count as ready with unknown meters.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub accounts: BTreeMap<AccountId, AccountState>,
    /// Ledger usage per budget name, in the budget's unit and current window.
    pub ledger: BTreeMap<String, f64>,
    /// When each ledger budget's window resets next (unix seconds), passed by
    /// the caller so `decide` stays free of calendar knowledge.
    pub resets: BTreeMap<String, i64>,
    /// Credit balances the providers state, per account. A balance is a pool
    /// of its own: it needs no capacity, only what remains.
    pub balances: BTreeMap<AccountId, Vec<Balance>>,
    /// The owner's trailing 7-day spend across all accounts of the routed
    /// provider, in absolute units per wall-clock second. `None` without
    /// usable history: priority decides and no account is use-or-lose.
    pub forecast_units_per_sec: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeadlineKind {
    Reset,
    Grant,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ScaleSource {
    /// The base is the median measured USD-per-percent divided by plan
    /// multiplier over the provider's calibrated accounts.
    #[default]
    PlanDefault,
    Measured,
    DerivedFrom(Vec<AccountId>),
}

impl ScaleSource {
    pub fn describe(&self) -> String {
        match self {
            Self::Measured => "measured".into(),
            Self::PlanDefault => "plan default".into(),
            Self::DerivedFrom(accounts) => format!(
                "derived from {}",
                accounts
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// How one account's percent windows stand against the use-or-lose rule.
/// Units are absolute API-equivalent USD: a percent window's room is percent
/// left times its effective USD-per-percent scale.
#[derive(Debug, Clone, PartialEq)]
pub struct Capacity {
    /// Configured or plan capacity multiplier (20x, 5x, ...).
    pub multiplier: f64,
    /// Own measured USD per percent, when history exists.
    pub measured_scale: Option<f64>,
    /// Effective USD per percent used for room and throughput.
    pub effective_scale: f64,
    pub scale_source: ScaleSource,
    /// Room in the holding (longest) window, in units.
    pub room_units: Option<f64>,
    /// When the room stops being worth anything (unix seconds).
    pub deadline: Option<i64>,
    pub deadline_kind: Option<DeadlineKind>,
    /// What demand and shorter windows let it absorb before the deadline.
    pub absorb_units: Option<f64>,
    pub use_or_lose: bool,
}

/// The current account stays use-or-lose until this share of absorb is left.
const HYSTERESIS_SHARE: f64 = 0.7;

/// An account chosen until a deadline (unix seconds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timed {
    pub account: AccountId,
    pub until: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PaidIntent {
    /// Use `[routing] paid`.
    #[default]
    Default,
    Auto,
    Off,
    /// Allowed until the deadline, then off.
    AllowUntil(i64),
}

/// Human intents that apply to this request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Intents {
    /// Session and its children stay on this account.
    pub pin: Option<AccountId>,
    /// This session moved here by hand.
    pub switch: Option<AccountId>,
    /// Interactive sessions prefer this account until the deadline.
    pub hold: Option<Timed>,
    /// Keep spending past an `ask` limit on this account until the deadline.
    pub ack: Option<Timed>,
    pub paid: PaidIntent,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Role {
    #[default]
    Interactive,
    Subagent,
    Headless,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Request<'a> {
    pub model: &'a str,
    pub model_class: Option<&'a str>,
    pub role: Role,
    /// The account the session runs on now.
    pub current: Option<&'a AccountId>,
    /// The account the parent session runs on. A child's first turn starts
    /// there when it can serve, so both share the cached prefix.
    pub parent: Option<&'a AccountId>,
    pub cache: CacheContext,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GateOption {
    Switch {
        account: AccountId,
        detail: String,
    },
    /// Compact on the warm current account, then move to `account`.
    CompactSwitch {
        account: AccountId,
        detail: String,
    },
    /// Redeem a reset grant on `account` and stay there.
    RedeemReset {
        account: AccountId,
        expires_at: i64,
    },
    WaitUntil {
        resets_at: i64,
    },
    Ack {
        account: AccountId,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct GateLimitReading {
    pub window: Window,
    pub percent: Option<(f64, f64)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Use {
        account: AccountId,
        reason: String,
        warnings: Vec<String>,
        /// A better account a warm session moves to at its next cold seam.
        pending: Option<AccountId>,
    },
    /// Compact on the warm current account, then move to `account`.
    CompactThenMove {
        account: AccountId,
        reason: String,
        warnings: Vec<String>,
    },
    /// Redeem the reset grant on `account` (the current one) and stay, so the
    /// cache survives.
    Redeem {
        account: AccountId,
        expires_at: i64,
        reason: String,
    },
    /// Ask the human. Only for interactive sessions.
    Gate {
        account: Option<AccountId>,
        reason: String,
        options: Vec<GateOption>,
        limit_reading: Option<GateLimitReading>,
    },
    Block {
        reason: String,
    },
}

/// How one account stands for one request.
#[derive(Debug, Clone)]
struct Standing<'p> {
    account: &'p Account,
    index: usize,
    ready: bool,
    /// Why it cannot serve at all, empty when it can: a percent window at
    /// [`HARD_LIMIT_PCT`], a provider cap or a `block` budget reached, or the
    /// account is evicted or its proxy is down. A merely `spent` account (the
    /// soft ceiling) still serves.
    hard: Vec<String>,
    /// The strictest action among the limits it reached, with their reasons.
    spent: Option<(OnLimit, Vec<String>)>,
    limit_reading: Option<GateLimitReading>,
    warnings: Vec<String>,
    /// Highest relevant percent reading, for balancing within a priority.
    load: Option<f64>,
    resets_at: Option<i64>,
    /// Non-percent pools (credits, ledger budgets) are behind their pace line
    /// or a balance has a reset: the soonest such loss, kept for paid ordering
    /// and legacy credit pools.
    lost_room: Option<i64>,
    /// It spends a balance that states no reset: after every pool that resets
    /// and, at equal priority, after every account that still has plan room.
    on_balance: bool,
    /// The request would spend credits instead of its subscription window.
    pays_past_wall: bool,
    /// `λ`: what one unit of its quota is worth now.
    price: f64,
    /// Absolute capacity and the use-or-lose rule.
    capacity: Capacity,
    /// The grant that clears every limit the account reached, as its expiry
    /// and whether it would otherwise expire unused.
    redeemable: Option<(i64, bool)>,
}

impl Standing<'_> {
    fn usable(&self) -> bool {
        self.hard.is_empty() && self.spent.is_none()
    }

    fn paid(&self) -> bool {
        self.account.kind.is_paid() || self.pays_past_wall
    }

    /// Rule 4, first step: at the wall, a reset that would expire unused is
    /// free and keeps the cache.
    fn redeem_at_wall(&self) -> Option<Decision> {
        match (self.ready, &self.spent, self.redeemable) {
            (true, Some(_), Some((expires_at, true))) => Some(Decision::Redeem {
                account: self.account.id.clone(),
                expires_at,
                reason: format!(
                    "{} at its limit, redeeming a reset that would expire unused",
                    self.account.id
                ),
            }),
            _ => None,
        }
    }
}

/// Capacity of one account from its relevant readings and grants. Pure over
/// measured values: forecast and calibrated scale come from the snapshot.
fn capacity_of(
    account: &Account,
    state: Option<&AccountState>,
    readings: &[&Reading],
    grants: &[&Grant],
    forecast: Option<f64>,
    is_current: bool,
    now: i64,
) -> Capacity {
    let measured_scale = state
        .and_then(|state| state.measured_scale)
        .filter(|scale| scale.is_finite() && *scale > 0.0);
    let effective = state
        .and_then(|state| {
            state
                .effective_scale
                .filter(|scale| scale.is_finite() && *scale > 0.0)
                .map(|scale| (scale, state.scale_source.clone()))
        })
        .or_else(|| measured_scale.map(|scale| (scale, ScaleSource::Measured)));
    let (scale, scale_source) = match effective {
        Some((scale, source)) => (scale, source),
        None => (account.multiplier, ScaleSource::PlanDefault),
    };
    let percent: Vec<&Reading> = readings
        .iter()
        .copied()
        .filter(|reading| reading.unit == Unit::Percent)
        .collect();
    if percent.is_empty() {
        return Capacity {
            multiplier: account.multiplier,
            measured_scale,
            effective_scale: scale,
            scale_source,
            room_units: None,
            deadline: None,
            deadline_kind: None,
            absorb_units: None,
            use_or_lose: false,
        };
    }
    let longest = percent
        .iter()
        .map(|reading| reading.window.approx_secs())
        .max()
        .unwrap_or(0);
    let holding: Vec<&Reading> = percent
        .iter()
        .copied()
        .filter(|reading| reading.window.approx_secs() == longest)
        .collect();
    let room_units = holding
        .iter()
        .map(|reading| (100.0 - reading.used).clamp(0.0, 100.0) * scale)
        .reduce(f64::min);
    let deadline = holding
        .iter()
        .filter_map(|reading| {
            let reset = reading
                .resets_at
                .filter(|at| *at > now)
                .map(|at| (at, DeadlineKind::Reset));
            let grant = grants
                .iter()
                .filter(|grant| grant.expires_at > now && grant.windows.contains(&reading.window))
                .map(|grant| (grant.expires_at, DeadlineKind::Grant))
                .min_by_key(|(at, _)| *at);
            match (reset, grant) {
                (Some(reset), Some(grant)) => Some(if grant.0 < reset.0 { grant } else { reset }),
                (Some(one), None) | (None, Some(one)) => Some(one),
                (None, None) => None,
            }
        })
        .min_by_key(|(at, _)| *at);
    let deadline_at = deadline.map(|(at, _)| at);
    let deadline_kind = deadline.map(|(_, kind)| kind);
    let deadline_secs = deadline.map(|(at, _)| (at - now).max(0) as f64);
    // The shorter windows cap how much of the holding room can be spent in
    // the time left before its deadline.
    let throughput = if percent
        .iter()
        .all(|reading| reading.window.approx_secs() == longest)
    {
        f64::INFINITY
    } else {
        percent
            .iter()
            .filter(|reading| reading.window.approx_secs() < longest)
            .map(|reading| {
                let capacity = 100.0 * scale;
                let room = (100.0 - reading.used).clamp(0.0, 100.0) * scale;
                let Some(secs) = deadline_secs else {
                    return room;
                };
                match reading.resets_at.filter(|at| *at > now) {
                    Some(reset) => {
                        let until_reset = (reset - now) as f64;
                        if secs <= until_reset {
                            room
                        } else {
                            let rest = secs - until_reset;
                            let window = reading.window.approx_secs().max(1) as f64;
                            let periods = (rest / window - 1e-9).ceil().max(0.0);
                            room + capacity * periods
                        }
                    }
                    None => room,
                }
            })
            .reduce(f64::min)
            .unwrap_or(f64::INFINITY)
    };
    let absorb_units = match (
        forecast.filter(|rate| rate.is_finite() && *rate > 0.0),
        deadline_secs,
    ) {
        (Some(forecast), Some(secs)) => Some((forecast * secs).min(throughput)),
        _ => None,
    };
    let use_or_lose = match (absorb_units, room_units) {
        (Some(absorb), Some(room)) => {
            let threshold = if is_current {
                absorb * HYSTERESIS_SHARE
            } else {
                absorb
            };
            room > 0.0 && room >= threshold
        }
        _ => false,
    };
    Capacity {
        multiplier: account.multiplier,
        measured_scale,
        effective_scale: scale,
        scale_source,
        room_units,
        deadline: deadline_at,
        deadline_kind,
        absorb_units,
        use_or_lose,
    }
}

/// Public capacity view of one account for routing status. Readings with no
/// `model_class` count when `model_class` is `None`.
pub fn account_capacity(
    snapshot: &Snapshot,
    account: &Account,
    model_class: Option<&str>,
    current: Option<&AccountId>,
    now: i64,
) -> Capacity {
    let state = snapshot.accounts.get(&account.id);
    let readings: Vec<&Reading> = state
        .map(|state| {
            state
                .readings
                .iter()
                .filter(|reading| {
                    reading.model_class.is_none() || reading.model_class.as_deref() == model_class
                })
                .collect()
        })
        .unwrap_or_default();
    let grants: Vec<&Grant> = state
        .map(|state| {
            state
                .grants
                .iter()
                .filter(|grant| {
                    grant.model_class.is_none() || grant.model_class.as_deref() == model_class
                })
                .collect()
        })
        .unwrap_or_default();
    capacity_of(
        account,
        state,
        &readings,
        &grants,
        snapshot.forecast_units_per_sec,
        current == Some(&account.id),
        now,
    )
}

pub fn decide(
    policy: &Policy,
    snapshot: &Snapshot,
    intents: &Intents,
    request: Request<'_>,
    now: i64,
) -> Decision {
    let acked = intents
        .ack
        .as_ref()
        .filter(|ack| ack.until > now)
        .map(|ack| &ack.account);
    let standings: Vec<Standing<'_>> = policy
        .accounts
        .iter()
        .enumerate()
        .filter(|(_, account)| account.serves(request.model))
        .map(|(index, account)| {
            stand(
                policy,
                snapshot,
                account,
                index,
                request,
                acked == Some(&account.id),
                now,
            )
        })
        .collect();
    if standings.is_empty() {
        return Decision::Block {
            reason: format!("no routing account serves {}", request.model),
        };
    }
    let find = |id: &AccountId| standings.iter().find(|s| &s.account.id == id);

    let hold = intents.hold.as_ref().filter(|hold| hold.until > now);
    let chosen = [
        intents.pin.as_ref().map(|id| (id, "pinned")),
        intents.switch.as_ref().map(|id| (id, "switched")),
        hold.filter(|_| request.role == Role::Interactive)
            .map(|hold| (&hold.account, "held")),
    ];
    for (id, how) in chosen.into_iter().flatten() {
        let Some(standing) = find(id) else {
            if how == "pinned" {
                return Decision::Block {
                    reason: format!("pinned account {id} does not serve {}", request.model),
                };
            }
            continue;
        };
        if !standing.ready {
            if how == "pinned" {
                return Decision::Block {
                    reason: format!("pinned account {id} is unavailable"),
                };
            }
            continue;
        }
        if let Some(redeem) = standing.redeem_at_wall() {
            return redeem;
        }
        return match &standing.spent {
            None => use_account(standing, format!("{how} to {id}"), None),
            Some((OnLimit::Block, reasons)) => Decision::Block {
                reason: reasons.join("; "),
            },
            // A human chose this account; spending past its limit is a question, not a switch.
            Some((_, reasons)) => gate(&standings, Some(standing), reasons, request, intents),
        };
    }

    let paid_allowed = paid_allowed(policy, intents, now);
    let allowed = |s: &Standing<'_>| s.usable() && (paid_allowed || !s.paid());
    // A warm session keeps an account that can still serve, past its soft ceiling.
    let serves_warm = |s: &Standing<'_>| s.hard.is_empty() && (paid_allowed || !s.paid());
    let mut ranked: Vec<&Standing<'_>> = standings.iter().filter(|s| allowed(s)).collect();
    ranked.sort_by(|a, b| rank(a, b, request));

    // Rule 7: a child starts where its parent runs, sharing the cached prefix.
    if request.cache.seam == Seam::Start
        && let Some(parent) = request.parent.and_then(find)
        && allowed(parent)
    {
        return use_account(
            parent,
            format!("parent session's account {}", parent.account.id),
            None,
        );
    }

    let current = request.current.and_then(find);
    if let Some(current) = current
        && let Some((action, reasons)) = &current.spent
    {
        if let Some(redeem) = current.redeem_at_wall() {
            return redeem;
        }
        match action {
            OnLimit::Block => {
                return Decision::Block {
                    reason: reasons.join("; "),
                };
            }
            OnLimit::Ask => return gate(&standings, Some(current), reasons, request, intents),
            OnLimit::Switch => {}
        }
    }

    // Rule 4: a warm session leaves an account that can still serve only when
    // a human asked (pin, switch and hold are handled above). A better account
    // is taken at the next cold seam.
    if request.cache.seam == Seam::Warm
        && let Some(current) = current.filter(|current| serves_warm(current))
        && ranked
            .first()
            .is_none_or(|best| best.account.id != current.account.id)
    {
        let pending = ranked.first().map(|best| best.account.id.clone());
        let reason = match &pending {
            Some(to) => format!(
                "staying on warm {}: moving to {to} waits for a cold cache",
                current.account.id
            ),
            None => format!(
                "staying on warm {}: no other account can take the turn",
                current.account.id
            ),
        };
        return use_account(current, reason, pending);
    }

    match ranked.first() {
        Some(best) => match current {
            Some(current)
                if current.account.id != best.account.id && request.cache.seam == Seam::Warm =>
            {
                leave_warm(request, current, best)
            }
            _ => {
                let reason = tier_label(best, now);
                use_account(best, reason, None)
            }
        },
        None => {
            let mut reasons: Vec<String> = standings
                .iter()
                .filter_map(|s| s.spent.as_ref())
                .flat_map(|(_, reasons)| reasons.iter().cloned())
                .collect();
            if reasons.is_empty() {
                reasons.push(if paid_allowed {
                    "every account is unavailable".into()
                } else {
                    "subscriptions spent and paid accounts are off".into()
                });
            }
            let strictest = standings
                .iter()
                .filter_map(|s| s.spent.as_ref().map(|(action, _)| *action))
                .max();
            if strictest == Some(OnLimit::Block) && standings.iter().all(|s| !s.usable()) {
                return Decision::Block {
                    reason: reasons.join("; "),
                };
            }
            let current = request.current.and_then(find);
            gate(&standings, current, &reasons, request, intents)
        }
    }
}

fn use_account(standing: &Standing<'_>, reason: String, pending: Option<AccountId>) -> Decision {
    Decision::Use {
        account: standing.account.id.clone(),
        reason,
        warnings: standing.warnings.clone(),
        pending,
    }
}

/// A warm session whose account cannot serve moves now, compacting on the
/// warm account first when that is the cheaper way out.
fn leave_warm(request: Request<'_>, current: &Standing<'_>, best: &Standing<'_>) -> Decision {
    let to = &best.account.id;
    let from = &current.account.id;
    let why = if current.hard.is_empty() {
        "paid accounts are off".to_string()
    } else {
        current.hard.join("; ")
    };
    match warm_options(request, current, best).cheapest_move() {
        (Leave::Move, _) => use_account(
            best,
            format!("{from} cannot serve ({why}), moving to {to}"),
            None,
        ),
        (Leave::CompactThenMove, _) => Decision::CompactThenMove {
            account: to.clone(),
            reason: format!(
                "compacting on warm {from} ({why}), then moving to {to}: cheaper than a full move"
            ),
            warnings: best.warnings.clone(),
        },
    }
}

fn warm_options(request: Request<'_>, current: &Standing<'_>, target: &Standing<'_>) -> Options {
    Options::price(
        &request.cache,
        current.ready.then_some(current.price),
        target.price,
    )
}

/// The order of choice: use-or-lose accounts first by earliest deadline, then
/// priority for the request's class. Without a use-or-lose account, priority
/// leads, with the legacy non-percent losing-room ordering for credit pools
/// and expiring balances, then plan room before a balance that never resets,
/// then the lowest `λ`, then the current account, then lighter load, then
/// config order. Unknown load sorts after known load.
fn rank(a: &Standing<'_>, b: &Standing<'_>, request: Request<'_>) -> Ordering {
    let class = request.model_class;
    let is_current = |s: &Standing<'_>| request.current == Some(&s.account.id);
    let lost = |s: &Standing<'_>| s.lost_room.map_or((1, 0), |at| (0, at));
    let urgency = match (a.capacity.use_or_lose, b.capacity.use_or_lose) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (true, true) => a.capacity.deadline.cmp(&b.capacity.deadline),
        (false, false) => lost(a).cmp(&lost(b)),
    };
    urgency
        .then_with(|| {
            a.account
                .priority
                .for_class(class)
                .cmp(&b.account.priority.for_class(class))
        })
        .then_with(|| a.on_balance.cmp(&b.on_balance))
        .then_with(|| a.price.total_cmp(&b.price))
        .then_with(|| is_current(b).cmp(&is_current(a)))
        .then_with(|| match (a.load, b.load) {
            (Some(x), Some(y)) => x.total_cmp(&y),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        })
        .then_with(|| a.index.cmp(&b.index))
}

/// Why `standing` is the account to use, as a sentence about that account.
fn tier_label(standing: &Standing<'_>, now: i64) -> String {
    let id = &standing.account.id;
    if standing.capacity.use_or_lose {
        let room = units_text(standing.capacity.room_units.unwrap_or(0.0));
        let when = duration_text(
            standing
                .capacity
                .deadline
                .map_or(0, |deadline| deadline - now),
        );
        return match standing.capacity.deadline_kind {
            Some(DeadlineKind::Grant) => {
                format!("grant on {id} expires in {when}; {room} units would be lost")
            }
            _ => format!("{id}: {room} units would be lost at its reset in {when}"),
        };
    }
    if standing.lost_room.is_some() {
        return format!("{id} resets soon and its room would be lost");
    }
    format!("{id} ranks first")
}

fn units_text(value: f64) -> String {
    if !value.is_finite() {
        return "?".into();
    }
    if (value - value.round()).abs() < 0.05 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

fn duration_text(secs: i64) -> String {
    let minutes = (secs.max(0) + 59) / 60;
    match (minutes / 60, minutes % 60) {
        (0, minutes) => format!("{minutes}m"),
        (hours, 0) => format!("{hours}h"),
        (hours, minutes) => format!("{hours}h {minutes}m"),
    }
}

fn gate(
    standings: &[Standing<'_>],
    current: Option<&Standing<'_>>,
    reasons: &[String],
    request: Request<'_>,
    intents: &Intents,
) -> Decision {
    let reason = reasons.join("; ");
    if request.role != Role::Interactive {
        return Decision::Block { reason };
    }
    let current_id = current.map(|s| &s.account.id);
    let mut options: Vec<GateOption> = Vec::new();
    if let Some(current) = current
        && current.ready
        && let Some((expires_at, _)) = current.redeemable
    {
        options.push(GateOption::RedeemReset {
            account: current.account.id.clone(),
            expires_at,
        });
    }
    let warm = current.filter(|_| request.cache.seam == Seam::Warm);
    for target in standings
        .iter()
        .filter(|s| can_offer(s, intents) && Some(&s.account.id) != current_id)
    {
        options.push(GateOption::Switch {
            account: target.account.id.clone(),
            detail: describe(target),
        });
        let compacts = warm.is_some_and(|current| {
            warm_options(request, current, target).cheapest_move().0 == Leave::CompactThenMove
        });
        if compacts {
            options.push(GateOption::CompactSwitch {
                account: target.account.id.clone(),
                detail: format!("{}, compacted first", describe(target)),
            });
        }
    }
    if let Some(resets_at) = current
        .and_then(|s| s.resets_at)
        .or_else(|| standings.iter().filter_map(|s| s.resets_at).min())
    {
        options.push(GateOption::WaitUntil { resets_at });
    }
    if let Some(current) = current
        && current.ready
        && !matches!(current.spent, Some((OnLimit::Block, _)))
    {
        options.push(GateOption::Ack {
            account: current.account.id.clone(),
        });
    }
    Decision::Gate {
        account: current_id.cloned(),
        reason,
        options,
        limit_reading: current.and_then(|standing| standing.limit_reading.clone()),
    }
}

fn can_offer(standing: &Standing<'_>, intents: &Intents) -> bool {
    standing.usable()
        && intents
            .pin
            .as_ref()
            .is_none_or(|id| id == &standing.account.id)
}

fn paid_allowed(policy: &Policy, intents: &Intents, now: i64) -> bool {
    match intents.paid {
        PaidIntent::Auto => true,
        PaidIntent::Off => false,
        PaidIntent::AllowUntil(until) => until > now,
        PaidIntent::Default => policy.paid == PaidMode::Auto,
    }
}

/// A strict route pin cannot switch, redeem a grant or spend past a limit.
pub fn admit_exact_pin(
    policy: &Policy,
    snapshot: &Snapshot,
    intents: &Intents,
    request: Request<'_>,
    account_id: &AccountId,
    now: i64,
) -> Result<(), String> {
    let (index, account) = policy
        .accounts
        .iter()
        .enumerate()
        .find(|(_, account)| &account.id == account_id && account.serves(request.model))
        .ok_or_else(|| format!("{account_id} does not serve {}", request.model))?;
    let target = stand(policy, snapshot, account, index, request, false, now);
    if target.pays_past_wall && !account.kind.is_paid() {
        return Err(format!(
            "{account_id} reached its included limit and would spend credits"
        ));
    }
    if target.paid() && !paid_allowed(policy, intents, now) {
        return Err(format!("Paid spending is disabled for {account_id}"));
    }
    if !target.hard.is_empty() {
        return Err(target.hard.join("; "));
    }
    if let Some((_, reasons)) = target.spent {
        return Err(reasons.join("; "));
    }
    Ok(())
}

/// Evaluate an explicitly selectable route's account with the target model's
/// readings and budget scope. A prior acknowledgement cannot make a target
/// eligible, and paid options must say so before the user can choose them.
pub fn gate_switch(
    policy: &Policy,
    snapshot: &Snapshot,
    intents: &Intents,
    request: Request<'_>,
    account: &AccountId,
    now: i64,
) -> Option<GateSwitch> {
    if let Some(class) = request.model_class
        && snapshot.accounts.get(account).is_some_and(|state| {
            state.readings.iter().any(|reading| {
                reading.model_class.as_deref() == Some(class)
                    && reading.unit == Unit::Percent
                    && reading.used >= HARD_LIMIT_PCT
            })
        })
    {
        return None;
    }
    let (index, account) = policy
        .accounts
        .iter()
        .enumerate()
        .find(|(_, candidate)| &candidate.id == account && candidate.serves(request.model))?;
    let target = stand(policy, snapshot, account, index, request, false, now);
    can_offer(&target, intents).then(|| GateSwitch {
        paid: target.paid(),
        detail: describe(&target),
    })
}

pub struct GateSwitch {
    pub paid: bool,
    pub detail: String,
}

fn describe(standing: &Standing<'_>) -> String {
    let kind = if standing.paid() {
        format!("paid {:?}", standing.account.kind).to_lowercase()
    } else {
        "subscription".to_string()
    };
    match standing.load {
        Some(load) => format!("{kind}, {load:.0}% used"),
        None => kind,
    }
}

fn stand<'p>(
    policy: &Policy,
    snapshot: &Snapshot,
    account: &'p Account,
    index: usize,
    request: Request<'_>,
    acked: bool,
    now: i64,
) -> Standing<'p> {
    let state = snapshot.accounts.get(&account.id);
    let ready = match state.map(|state| state.availability) {
        None | Some(Availability::Ready) => true,
        Some(Availability::Evicted { until }) => until <= now,
        Some(Availability::EgressDown) => false,
    };
    let readings: Vec<&Reading> = state
        .map(|state| {
            state
                .readings
                .iter()
                .filter(|r| {
                    r.model_class.is_none() || r.model_class.as_deref() == request.model_class
                })
                .collect()
        })
        .unwrap_or_default();
    // Balances with something left that have not lapsed.
    let balances: Vec<&Balance> = snapshot
        .balances
        .get(&account.id)
        .into_iter()
        .flatten()
        .filter(|b| b.remaining > 0.0 && b.resets_at.is_none_or(|at| at > now))
        .collect();
    let pays_past = balances.iter().any(|b| b.pays_past_limits);
    let subagent_reserve = if request.role == Role::Subagent {
        policy.subagent_reserve_pct
    } else {
        0.0
    };
    let budgets: Vec<&Budget> = policy
        .budgets
        .iter()
        .filter(|b| b.scope.covers(&account.id, request.model))
        .collect();
    let ceiling = (policy.limit_pct - subagent_reserve).max(0.0);
    let provider_budget = |reading: &Reading| {
        budgets.iter().copied().find(|b| {
            b.meter == MeterSource::Provider && b.window == reading.window && b.unit == reading.unit
        })
    };

    // Every pool the account spends from: its windows and credit grants as
    // the meter reports them, and ledger budgets on this account.
    let reading_pool = |r: &Reading| -> Option<Pool> {
        let budget = provider_budget(r).map(|b| b.limit);
        let capacity = match r.unit {
            Unit::Percent => 100.0,
            _ => budget.or(r.limit)?,
        };
        Some(Pool {
            used: r.used,
            capacity,
            resets_at: r.resets_at,
            window: r.window,
        })
    };
    let mut pools: Vec<Pool> = readings.iter().filter_map(|r| reading_pool(r)).collect();
    let mut non_percent_pools: Vec<Pool> = readings
        .iter()
        .filter(|r| r.unit != Unit::Percent)
        .filter_map(|r| reading_pool(r))
        .collect();
    let ledger_pools: Vec<Pool> = budgets
        .iter()
        .filter(|b| b.meter == MeterSource::Ledger && b.scope == Scope::Account(account.id.clone()))
        .filter_map(|b| {
            Some(Pool {
                used: *snapshot.ledger.get(&b.name)?,
                capacity: b.limit,
                resets_at: snapshot.resets.get(&b.name).copied(),
                window: b.window,
            })
        })
        .collect();
    pools.extend(ledger_pools.iter().copied());
    non_percent_pools.extend(ledger_pools);
    let grants: Vec<(&Grant, bool)> = state
        .map(|state| {
            state
                .grants
                .iter()
                .filter(|g| {
                    g.model_class.is_none() || g.model_class.as_deref() == request.model_class
                })
                .map(|g| (g, grant_wastes(g, &pools, now)))
                .collect()
        })
        .unwrap_or_default();
    let grant_refs: Vec<&Grant> = grants.iter().map(|(grant, _)| *grant).collect();
    let capacity = capacity_of(
        account,
        state,
        &readings,
        &grant_refs,
        snapshot.forecast_units_per_sec,
        request.current == Some(&account.id),
        now,
    );
    let behind =
        !non_percent_pools.is_empty() && non_percent_pools.iter().all(|pool| pool.behind_pace(now));
    let lost_room = if behind {
        non_percent_pools
            .iter()
            .filter_map(|pool| pool.resets_at)
            .min()
    } else {
        None
    };
    // What remains of a balance with a stated reset is lost at that reset.
    let lost_room = [lost_room, balances.iter().filter_map(|b| b.resets_at).min()]
        .into_iter()
        .flatten()
        .min();

    let mut hits: Vec<(OnLimit, String)> = Vec::new();
    let mut reported_limit = None;
    let mut note_limit = |action, window, unit, used: f64, threshold: f64| {
        if reported_limit
            .as_ref()
            .is_none_or(|(selected, _)| action > *selected)
        {
            let percent = (unit == Unit::Percent && used.is_finite() && threshold.is_finite())
                .then_some((used, threshold));
            reported_limit = Some((action, GateLimitReading { window, percent }));
        }
    };
    // The percent windows at their wall. A reset grant can only clear these.
    let mut walls: Vec<Window> = Vec::new();
    let mut clearable = true;
    let mut warnings = Vec::new();
    let mut resets_at: Option<i64> = None;
    let mut on_balance = false;
    let mut note_reset = |reading: &Reading| {
        if let Some(at) = reading.resets_at {
            resets_at = Some(resets_at.map_or(at, |seen: i64| seen.max(at)));
        }
    };

    // Windows the provider reports, judged against their own ceiling unless a budget names them.
    for reading in &readings {
        if provider_budget(reading).is_some() {
            continue;
        }
        let (spent, limit) = match reading.unit {
            Unit::Percent => (reading.used >= ceiling, format!("{ceiling:.0}%")),
            _ => match reading.limit {
                Some(limit) => (reading.used >= limit, format!("{limit:.0}")),
                None => (false, String::new()),
            },
        };
        if spent {
            // A plan window past its ceiling does not stop an account whose
            // balance the provider keeps serving from: it runs on credits.
            if reading.unit == Unit::Percent && pays_past {
                on_balance = true;
                warnings.push(format!(
                    "{} {} {} at {}, running on its credit balance",
                    account.id,
                    reading.window,
                    amount(reading.unit, reading.used),
                    limit
                ));
                continue;
            }
            note_reset(reading);
            if let Some(threshold) = if reading.unit == Unit::Percent {
                Some(ceiling)
            } else {
                reading.limit
            } {
                note_limit(
                    account.on_limit,
                    reading.window,
                    reading.unit,
                    reading.used,
                    threshold,
                );
            }
            if reading.unit == Unit::Percent {
                walls.push(reading.window);
            } else {
                clearable = false;
            }
            hits.push((
                account.on_limit,
                format!(
                    "{} {} {} at {}",
                    account.id,
                    reading.window,
                    amount(reading.unit, reading.used),
                    limit
                ),
            ));
        }
    }

    for budget in &budgets {
        let used = match budget.meter {
            MeterSource::Ledger => snapshot.ledger.get(&budget.name).copied(),
            MeterSource::Provider => readings
                .iter()
                .filter(|r| r.window == budget.window && r.unit == budget.unit)
                .inspect(|r| {
                    if r.used >= budget.limit {
                        note_reset(r);
                    }
                })
                .map(|r| r.used)
                .reduce(f64::max),
        };
        // Unreadable meters never disqualify.
        let Some(used) = used else { continue };
        let limit = if budget.unit == Unit::Percent {
            budget.limit - subagent_reserve
        } else {
            budget.limit
        };
        let line = format!(
            "budget {} {} of {}",
            budget.name,
            amount(budget.unit, used),
            amount(budget.unit, budget.limit)
        );
        if used >= limit {
            if budget.action != BudgetAction::Audit {
                clearable = false;
            }
            let action = match budget.action {
                BudgetAction::Audit => None,
                BudgetAction::Switch => Some(OnLimit::Switch.max(account.on_limit)),
                BudgetAction::Ask => Some(OnLimit::Ask.max(account.on_limit)),
                BudgetAction::Block => Some(OnLimit::Block),
            };
            if let Some(action) = action {
                note_limit(action, budget.window, budget.unit, used, limit);
                hits.push((action, line));
            } else {
                warnings.push(line);
            }
        } else if budget.warn.is_some_and(|warn| used >= warn) {
            warnings.push(line);
        }
    }

    if acked && hits.iter().all(|(action, _)| *action != OnLimit::Block) {
        warnings.extend(
            hits.drain(..)
                .map(|(_, line)| format!("{line} (acknowledged)")),
        );
    }
    // An acknowledged limit is spent on purpose, so it is not a wall. A budget `block` still is.
    let mut hard: Vec<String> = Vec::new();
    if !ready {
        hard.push(match state.map(|state| state.availability) {
            Some(Availability::Evicted { .. }) => {
                format!("{} is evicted after repeated failures", account.id)
            }
            _ => format!("{}'s required proxy is down", account.id),
        });
    }
    hard.extend(
        hits.iter()
            .filter(|(action, _)| *action == OnLimit::Block)
            .map(|(_, line)| line.clone()),
    );
    if !acked {
        for r in readings.iter().filter(|r| match r.unit {
            Unit::Percent => r.used >= HARD_LIMIT_PCT && !pays_past,
            _ => r.limit.is_some_and(|limit| r.used >= limit),
        }) {
            let reason = format!("{} {} {}", account.id, r.window, amount(r.unit, r.used));
            if hits.is_empty() {
                if let Some(threshold) = if r.unit == Unit::Percent {
                    Some(HARD_LIMIT_PCT)
                } else {
                    r.limit
                } {
                    note_limit(account.on_limit, r.window, r.unit, r.used, threshold);
                }
                hits.push((account.on_limit, reason.clone()));
            }
            hard.push(reason);
        }
    }
    let spent = hits.iter().map(|(action, _)| *action).max().map(|action| {
        (
            action,
            hits.iter()
                .map(|(_, line)| line.clone())
                .collect::<Vec<_>>(),
        )
    });
    // With no plan window at all the balance is all the account spends.
    let on_balance = (on_balance || !readings.iter().any(|r| r.unit == Unit::Percent))
        && balances.iter().any(|b| b.resets_at.is_none());
    let load = readings
        .iter()
        .filter(|r| r.unit == Unit::Percent)
        .map(|r| r.used)
        .reduce(f64::max);
    // Prefer a grant that would lapse unused, then the one expiring first.
    let redeemable = grants
        .iter()
        .filter(|_| spent.is_some() && clearable && !walls.is_empty())
        .filter(|(grant, _)| grant.expires_at > now)
        .filter(|(grant, _)| walls.iter().all(|wall| grant.windows.contains(wall)))
        .map(|(grant, wastes)| (grant.expires_at, *wastes))
        .min_by_key(|(expires_at, wastes)| (!wastes, *expires_at));
    let price = if let Some(scarcity) = pools.iter().map(|pool| pool.scarcity(now)).reduce(f64::max)
    {
        scarcity
    } else if account.kind.is_paid() {
        account.weight
    } else {
        // Unreadable meters are neither free nor scarce.
        1.0
    };

    let limit_reading = spent
        .as_ref()
        .and_then(|_| reported_limit.map(|(_, reading)| reading));
    Standing {
        account,
        index,
        ready,
        hard,
        spent,
        limit_reading,
        warnings,
        load,
        resets_at,
        lost_room,
        on_balance,
        pays_past_wall: pays_past
            && readings
                .iter()
                .any(|r| r.unit == Unit::Percent && r.used >= ceiling.min(HARD_LIMIT_PCT)),
        price,
        capacity,
        redeemable,
    }
}

/// Rule 5: grants due within [`SWEEP_BEFORE_EXPIRY_SECS`] whose redemption
/// restores used quota on one of the windows they clear.
pub fn sweep(policy: &Policy, snapshot: &Snapshot, now: i64) -> Vec<Redemption> {
    policy
        .accounts
        .iter()
        .filter_map(|account| Some((account, snapshot.accounts.get(&account.id)?)))
        .flat_map(|(account, state)| {
            state
                .grants
                .iter()
                .filter(move |grant| {
                    grant.expires_at > now
                        && grant.expires_at - now <= SWEEP_BEFORE_EXPIRY_SECS
                        && state.readings.iter().any(|reading| {
                            reading.unit == Unit::Percent
                                && reading.used > 0.0
                                && grant.windows.contains(&reading.window)
                                && (grant.model_class.is_none()
                                    || reading.model_class.is_none()
                                    || grant.model_class == reading.model_class)
                        })
                })
                .map(|grant| Redemption {
                    account: account.id.clone(),
                    grant: grant.clone(),
                })
        })
        .collect()
}

fn amount(unit: Unit, value: f64) -> String {
    match unit {
        Unit::Percent => format!("{value:.0}%"),
        Unit::Usd => format!("${value:.2}"),
        Unit::Credits => format!("{value:.0} credits"),
        Unit::Tokens => format!("{value:.0} tokens"),
    }
}
