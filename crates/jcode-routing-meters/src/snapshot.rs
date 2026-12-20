//! `build`: policy + meters + ledger -> `Snapshot`.

use std::collections::BTreeMap;

use chrono::TimeZone;
use jcode_routing_policy::config::MeterSource;
use jcode_routing_policy::{
    AccountId, AccountState, Balance, Grant, Policy, Reading, ScaleSource, Snapshot,
};

use crate::history::{UsageHistory, provider_family};
use crate::ledger::{Ledger, window_reset, window_start};

/// Where live provider readings come from. Implementations read caches only:
/// `None` means unknown, and a call never waits on the network.
pub trait Meters {
    fn readings(&self, account: &AccountId, now: i64) -> Option<Vec<Reading>>;
    /// Reset grants the account holds, from cached metadata only.
    fn grants(&self, _account: &AccountId, _now: i64) -> Vec<Grant> {
        Vec::new()
    }
    /// Credit balances the account holds, from cached metadata only.
    fn balances(&self, _account: &AccountId, _now: i64) -> Vec<Balance> {
        Vec::new()
    }
}

/// The measured state of every account and ledger budget in `policy` at `now`
/// (unix seconds).
///
/// Accounts with no readable meter are left out: the engine treats a missing
/// account as ready with unknown meters. Availability stays `Ready` here;
/// egress and health eviction are layered on by the caller. A ledger budget the
/// store cannot answer has no entry, so it never disqualifies an account.
pub fn build<Tz: TimeZone>(
    policy: &Policy,
    now: i64,
    meters: &dyn Meters,
    ledger: Option<&Ledger>,
    history: Option<&UsageHistory>,
    tz: &Tz,
) -> Snapshot {
    let mut snapshot = Snapshot::default();
    struct Pending {
        id: AccountId,
        readings: Vec<Reading>,
        grants: Vec<Grant>,
        multiplier: f64,
        measured_scale: Option<f64>,
    }
    let mut pending: Vec<Pending> = Vec::new();
    for account in &policy.accounts {
        let balances = meters.balances(&account.id, now);
        if !balances.is_empty() {
            snapshot.balances.insert(account.id.clone(), balances);
        }
        let readings = meters
            .readings(&account.id, now)
            .filter(|readings| !readings.is_empty());
        if let Some(readings) = readings {
            let measured_scale = history
                .and_then(|history| history.measured_scale(&account.id, &readings, now))
                .filter(|scale| scale.is_finite() && *scale > 0.0);
            pending.push(Pending {
                id: account.id.clone(),
                readings,
                grants: meters.grants(&account.id, now),
                multiplier: account.multiplier,
                measured_scale,
            });
        }
    }
    // Per provider, calibrated accounts establish the USD-per-percent base
    // for one plan multiplier unit (median of measured scale / plan
    // multiplier). Uncalibrated siblings reuse that base with their own plan
    // multiplier; only a provider with no calibrated account falls back to
    // the $1-per-1x-percent plan default.
    let mut ratios: BTreeMap<String, Vec<(f64, AccountId)>> = BTreeMap::new();
    for item in &pending {
        if let Some(measured) = item.measured_scale
            && item.multiplier > 0.0
        {
            ratios
                .entry(provider_family(item.id.provider()))
                .or_default()
                .push((measured / item.multiplier, item.id.clone()));
        }
    }
    let mut bases: BTreeMap<String, (f64, Vec<AccountId>)> = BTreeMap::new();
    for (family, mut list) in ratios {
        list.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let len = list.len();
        let (base, accounts) = if len % 2 == 1 {
            let middle = len / 2;
            (list[middle].0, vec![list[middle].1.clone()])
        } else {
            let upper = len / 2;
            let lower = upper - 1;
            (
                (list[lower].0 + list[upper].0) / 2.0,
                vec![list[lower].1.clone(), list[upper].1.clone()],
            )
        };
        if base.is_finite() && base > 0.0 {
            bases.insert(family, (base, accounts));
        }
    }
    let forecasts = history.and_then(|history| {
        let providers: Vec<_> = pending
            .iter()
            .map(|item| item.id.provider().to_owned())
            .collect();
        history.forecasts(&providers, now)
    });
    for item in pending {
        let family = provider_family(item.id.provider());
        let (effective_scale, scale_source) = match item.measured_scale {
            Some(measured) => (measured, ScaleSource::Measured),
            None => match bases.get(&family) {
                Some((base, accounts)) => (
                    item.multiplier * base,
                    ScaleSource::DerivedFrom(accounts.clone()),
                ),
                None => (item.multiplier, ScaleSource::PlanDefault),
            },
        };
        snapshot.accounts.insert(
            item.id,
            AccountState {
                readings: item.readings,
                grants: item.grants,
                measured_scale: item.measured_scale,
                forecast_units_per_sec: forecasts
                    .as_ref()
                    .and_then(|rates| rates.get(&family))
                    .copied(),
                effective_scale: Some(effective_scale),
                scale_source,
                ..AccountState::default()
            },
        );
    }
    if let Some(ledger) = ledger {
        for budget in policy
            .budgets
            .iter()
            .filter(|budget| budget.meter == MeterSource::Ledger)
        {
            let Some(from) = window_start(budget.window, now, tz) else {
                continue;
            };
            if let Some(used) = ledger.sum(&budget.scope, budget.unit, from, now) {
                snapshot.ledger.insert(budget.name.clone(), used);
            }
            if let Some(at) = window_reset(budget.window, now, tz) {
                snapshot.resets.insert(budget.name.clone(), at);
            }
        }
    }
    snapshot
}
