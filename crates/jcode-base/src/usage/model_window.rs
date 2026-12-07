//! The latest dependable weekly window for one exact account and model.
//!
//! A limit card for `claude-fable-5-2` on `claude:otter` needs that account's
//! Fable window, not the account's general one. This module answers from data
//! jcode already holds (never the network) and says how old the figure is, so
//! the card can tell a fresh reading from one carried over a response that left
//! the window out. No answer means no usable data, never zero.

use jcode_routing_meters::model_class;
use jcode_routing_policy::AccountId;

use super::cache::anthropic_window_ratio_at;
use super::{UsageData, cached_anthropic_usage_for_label};

/// One model-scoped weekly window as last stated by the provider.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelWindowReading {
    /// The provider's name for the window, e.g. `Fable`.
    pub window: String,
    /// Share of the window used, 0 to 100.
    pub used_percent: f64,
    /// Unix seconds when the window resets. A reading is never returned past it.
    pub resets_at: Option<i64>,
    /// Unix milliseconds when the provider last stated this figure.
    pub observed_unix_ms: i64,
    /// A later response left the window out and this figure was kept from an
    /// earlier one. It is true until the provider states the window again.
    pub carried: bool,
}

/// The cached Claude window for `model` on `account`, if one can still speak.
pub fn model_window_reading(
    account: &AccountId,
    model: &str,
    now: i64,
) -> Option<ModelWindowReading> {
    if !matches!(account.provider(), "claude" | "anthropic") {
        return None;
    }
    let label = account
        .label()
        .map(str::to_string)
        .or_else(crate::auth::claude::active_account_label)?;
    anthropic_model_window_reading(&cached_anthropic_usage_for_label(&label)?, model, now)
}

pub(crate) fn anthropic_model_window_reading(
    usage: &UsageData,
    model: &str,
    now: i64,
) -> Option<ModelWindowReading> {
    let class = model_class(model)?;
    let window = usage
        .model_scoped
        .iter()
        .find(|window| model_class(&window.model_name).as_deref() == Some(class.as_str()))?;
    let ratio = anthropic_window_ratio_at(
        usage,
        window.utilization,
        window.resets_at.as_deref(),
        now,
    )?;
    let carried = usage
        .carried_model_windows
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(&window.model_name))
        .map(|(_, observed)| *observed);
    let observed_unix_ms = carried.or_else(|| {
        let fetched = usage.last_success_at.or(usage.fetched_at)?;
        Some(now.saturating_mul(1000) - fetched.elapsed().as_millis() as i64)
    })?;
    Some(ModelWindowReading {
        window: window.model_name.clone(),
        used_percent: (f64::from(ratio) * 100_000.0).round() / 1000.0,
        resets_at: window
            .resets_at
            .as_deref()
            .and_then(jcode_routing_meters::parse_rfc3339_unix),
        observed_unix_ms,
        carried: carried.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::ModelScopedUsageWindow;
    use std::time::{Duration, Instant};

    const NOW: i64 = 1_800_000_000;

    fn fable(utilization: f32, resets_at: &str) -> UsageData {
        UsageData {
            seven_day: 0.93,
            seven_day_resets_at: Some("2099-01-15T00:00:00Z".into()),
            model_scoped: vec![ModelScopedUsageWindow {
                model_name: "Fable".into(),
                utilization,
                resets_at: Some(resets_at.into()),
            }],
            fetched_at: Some(Instant::now() - Duration::from_secs(60)),
            last_success_at: Some(Instant::now() - Duration::from_secs(60)),
            ..Default::default()
        }
    }

    #[test]
    fn reads_the_window_of_the_exact_model() {
        let usage = fable(1.0, "2099-01-15T00:00:00Z");
        let reading = anthropic_model_window_reading(&usage, "claude-fable-5-2", NOW).unwrap();
        assert_eq!(reading.window, "Fable");
        assert_eq!(reading.used_percent, 100.0);
        assert!(!reading.carried);
        assert!(anthropic_model_window_reading(&usage, "claude-opus-5-5", NOW).is_none());
    }

    #[test]
    fn a_window_past_its_reset_is_unknown() {
        let usage = fable(1.0, "2020-01-01T00:00:00Z");
        assert!(anthropic_model_window_reading(&usage, "claude-fable-5-2", NOW).is_none());
    }

    #[test]
    fn a_carried_window_reports_when_the_provider_last_stated_it() {
        let mut usage = fable(1.0, "2099-01-15T00:00:00Z");
        usage.carried_model_windows = vec![("Fable".into(), (NOW - 600) * 1000)];
        let reading = anthropic_model_window_reading(&usage, "claude-fable-5-2", NOW).unwrap();
        assert!(reading.carried);
        assert_eq!(reading.observed_unix_ms, (NOW - 600) * 1000);
    }
}
