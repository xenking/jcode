use std::collections::BTreeMap;

use crate::config::Unit;
use crate::economics::{Balance, Grant};
use crate::policy::{Account, AccountId, Window};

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
    pub forecast_units_per_sec: Option<f64>,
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

/// Capacity of one account from its relevant readings and grants. Pure over
/// measured values: forecast and calibrated scale come from the snapshot.
pub(super) fn capacity_of(
    account: &Account,
    state: Option<&AccountState>,
    readings: &[&Reading],
    grants: &[&Grant],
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
        state
            .and_then(|s| s.forecast_units_per_sec)
            .filter(|rate| rate.is_finite() && *rate > 0.0),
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
        .into_iter()
        .flat_map(|state| &state.readings)
        .filter(|reading| {
            reading.model_class.is_none() || reading.model_class.as_deref() == model_class
        })
        .collect();
    let grants: Vec<&Grant> = state
        .into_iter()
        .flat_map(|state| &state.grants)
        .filter(|grant| grant.model_class.is_none() || grant.model_class.as_deref() == model_class)
        .collect();
    capacity_of(
        account,
        state,
        &readings,
        &grants,
        current == Some(&account.id),
        now,
    )
}
