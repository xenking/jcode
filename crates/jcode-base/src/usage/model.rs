use super::display::{format_reset_time, usage_reading, usage_reset_passed};
use super::{
    ANTHROPIC_CACHE_DURATION, CACHE_DURATION, ERROR_BACKOFF, RATE_LIMIT_BACKOFF,
    TRANSPORT_ERROR_BACKOFF, TRANSPORT_ERROR_PREFIX,
};
use serde::Deserialize;
use std::time::Instant;

pub fn mask_email(email: &str) -> String {
    let trimmed = email.trim();
    let Some((local, domain)) = trimmed.split_once('@') else {
        return trimmed.to_string();
    };

    if local.is_empty() {
        return format!("***@{}", domain);
    }

    let mut chars = local.chars();
    let first = chars.next().unwrap_or('*');
    let last = chars.last().unwrap_or(first);

    let masked_local = if local.chars().count() <= 2 {
        format!("{}*", first)
    } else {
        format!("{}***{}", first, last)
    };

    format!("{}@{}", masked_local, domain)
}

/// Normalize a provider-supplied reset timestamp to RFC3339. Values arrive as
/// RFC3339 strings or epoch numbers (seconds, or milliseconds when too large
/// for seconds); protobuf int64 fields JSON-encode as decimal strings, so
/// strings are tried as numbers first. Non-positive epochs mean "unknown".
pub(super) fn reset_timestamp_from_json_value(value: &serde_json::Value) -> Option<String> {
    let epoch = value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<f64>().ok()));
    if let Some(epoch) = epoch {
        if !epoch.is_finite() || epoch <= 0.0 {
            return None;
        }
        let secs = if epoch > 1.0e12 {
            epoch / 1000.0
        } else {
            epoch
        };
        let dt = chrono::DateTime::from_timestamp(secs as i64, 0)?;
        return Some(dt.to_rfc3339());
    }
    value.as_str().map(|text| text.to_string())
}

pub(super) fn openai_provider_display_name(
    label: &str,
    email: Option<&str>,
    account_count: usize,
    is_active: bool,
) -> String {
    let email_suffix = email
        .map(mask_email)
        .map(|masked| format!(" ({})", masked))
        .unwrap_or_default();

    if account_count <= 1 {
        format!("OpenAI (ChatGPT){}", email_suffix)
    } else {
        // The user's name, or the email, plus the plan. The internal label is
        // the last resort, never the only thing shown.
        let who = crate::auth::account_identity::oauth_identity("openai", label).map_or_else(
            || format!("{label}{email_suffix}"),
            |identity| identity.display_name,
        );
        let active_marker = if is_active { " ✦" } else { "" };
        format!("OpenAI - {who}{active_marker}")
    }
}

/// Usage data from the API
#[derive(Debug, Clone, Default)]
pub struct UsageData {
    /// Five-hour window utilization (0.0-1.0)
    pub five_hour: f32,
    /// Five-hour reset time (ISO timestamp)
    pub five_hour_resets_at: Option<String>,
    /// Seven-day window utilization (0.0-1.0)
    pub seven_day: f32,
    /// Seven-day reset time (ISO timestamp)
    pub seven_day_resets_at: Option<String>,
    /// Seven-day Opus utilization (0.0-1.0)
    pub seven_day_opus: Option<f32>,
    /// Model-specific weekly windows returned by newer OAuth usage responses.
    pub model_scoped: Vec<ModelScopedUsageWindow>,
    /// Windows in `model_scoped` that the latest response left out and that
    /// were kept from an earlier one: model name and the unix milliseconds
    /// the provider last stated the figure.
    pub carried_model_windows: Vec<(String, i64)>,
    /// Whether extra usage (long context, etc.) is enabled
    pub extra_usage_enabled: bool,
    /// Credit balance and spend, for accounts paid in credits or dollars.
    pub credits: Option<jcode_usage_types::CreditsReport>,
    /// Last fetch time
    pub fetched_at: Option<Instant>,
    /// Last successful provider fetch, retained when a later fetch fails.
    pub last_success_at: Option<Instant>,
    /// Earliest next Anthropic probe, independent of quota window resets.
    pub refresh_after: Option<Instant>,
    /// Last error (if any)
    pub last_error: Option<String>,
}

impl UsageData {
    /// Whether Anthropic reports an exhausted model-scoped weekly window for
    /// `model`. The API currently uses display names such as `Fable`, while
    /// callers use catalog ids such as `claude-fable-5`, so compare normalized
    /// model families rather than requiring the strings to be identical.
    pub fn model_scoped_exhausted(&self, model: &str) -> bool {
        if self.last_error.is_some() {
            return false;
        }
        let model = model.to_ascii_lowercase();
        self.model_scoped.iter().any(|window| {
            let scope = window.model_name.to_ascii_lowercase();
            window.utilization >= 0.99
                && !usage_reset_passed([window.resets_at.as_deref()])
                && ((model.contains("fable") && scope.contains("fable"))
                    || (model.contains("opus") && scope.contains("opus"))
                    || (model.contains("sonnet") && scope.contains("sonnet"))
                    || (model.contains("haiku") && scope.contains("haiku")))
        })
    }

    /// Check if data is stale and should be refreshed
    pub fn is_stale(&self) -> bool {
        if let Some(deadline) = self.refresh_after {
            return Instant::now() >= deadline;
        }
        // A last-good window can roll over while a failed probe is backing
        // off. Its old reset must not schedule another refresh every frame.
        // display_snapshot still clears rolled-over limits independently.
        if self.last_error.is_some() {
            let ttl = if self.is_rate_limited() {
                RATE_LIMIT_BACKOFF
            } else {
                ERROR_BACKOFF
            };
            return self.fetched_at.is_none_or(|at| at.elapsed() > ttl);
        }
        if usage_reset_passed([
            self.five_hour_resets_at.as_deref(),
            self.seven_day_resets_at.as_deref(),
        ]) || self
            .model_scoped
            .iter()
            .any(|window| usage_reset_passed([window.resets_at.as_deref()]))
        {
            return true;
        }

        self.fetched_at
            .is_none_or(|at| at.elapsed() > ANTHROPIC_CACHE_DURATION)
    }

    /// Check if the last error was a rate limit (429)
    fn is_rate_limited(&self) -> bool {
        self.last_error
            .as_ref()
            .map(|e| e.contains("429") || e.contains("rate limit") || e.contains("Rate limited"))
            .unwrap_or(false)
    }

    /// Format five-hour usage as percentage string
    pub fn five_hour_percent(&self) -> String {
        format!("{:.0}%", self.five_hour * 100.0)
    }

    /// Format seven-day usage as percentage string
    pub fn seven_day_percent(&self) -> String {
        format!("{:.0}%", self.seven_day * 100.0)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelScopedUsageWindow {
    pub model_name: String,
    /// Utilization as a fraction in [0.0, 1.0].
    pub utilization: f32,
    pub resets_at: Option<String>,
}

/// API response structures
#[derive(Deserialize, Debug)]
pub(super) struct UsageResponse {
    /// Read reset eligibility with the quota response, never a second poll.
    pub juniper_tide: Option<serde_json::Value>,
    /// Saved limit resets, evaluated only when `cedar_ember=1` is requested.
    pub cedar_ember: Option<serde_json::Value>,
    pub(super) five_hour: Option<UsageWindow>,
    pub(super) seven_day: Option<UsageWindow>,
    pub(super) seven_day_opus: Option<UsageWindow>,
    pub(super) seven_day_sonnet: Option<UsageWindow>,
    /// Structured limits. A `null` list is an empty list, not a parse failure.
    #[serde(default, deserialize_with = "null_as_default")]
    pub(super) limits: Vec<StructuredUsageLimit>,
    pub(super) extra_usage: Option<ExtraUsageResponse>,
    /// Organization spend cap and amount spent. Kept as raw JSON: its shape
    /// differs between plans, and an unreadable one must not fail the whole
    /// usage response.
    pub(super) spend: Option<serde_json::Value>,
}

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize, Debug)]
pub(super) struct StructuredUsageLimit {
    pub(super) kind: Option<String>,
    pub(super) percent: Option<f32>,
    pub(super) resets_at: Option<String>,
    pub(super) scope: Option<UsageLimitScope>,
}

#[derive(Deserialize, Debug)]
pub(super) struct UsageLimitScope {
    pub(super) model: Option<UsageLimitModel>,
}

#[derive(Deserialize, Debug)]
pub(super) struct UsageLimitModel {
    pub(super) display_name: Option<String>,
}

#[derive(Deserialize, Debug)]
pub(super) struct UsageWindow {
    pub(super) utilization: Option<f32>,
    pub(super) resets_at: Option<String>,
}

#[derive(Deserialize, Debug)]
pub(super) struct ExtraUsageResponse {
    pub(super) is_enabled: Option<bool>,
    /// Monthly allowance in minor currency units.
    #[serde(default)]
    pub(super) monthly_limit: Option<f64>,
    #[serde(default)]
    pub(super) used_credits: Option<f64>,
    #[serde(default)]
    pub(super) currency: Option<String>,
    /// Digits after the decimal point of the minor unit. Cents when absent.
    #[serde(default)]
    pub(super) decimal_places: Option<u32>,
}

// ─── Combined usage for /usage command ───────────────────────────────────────

/// Normalized OpenAI/Codex usage window info used by the TUI widget.
#[derive(Debug, Clone, Default)]
pub struct OpenAIUsageWindow {
    pub name: String,
    /// Utilization as a fraction in [0.0, 1.0].
    pub usage_ratio: f32,
    pub resets_at: Option<String>,
}

/// Cached OpenAI/Codex usage snapshot for info widgets.
#[derive(Debug, Clone, Default)]
pub struct OpenAIUsageData {
    pub additional_windows: Vec<OpenAIUsageWindow>,
    pub five_hour: Option<OpenAIUsageWindow>,
    pub seven_day: Option<OpenAIUsageWindow>,
    pub spark: Option<OpenAIUsageWindow>,
    pub hard_limit_reached: bool,
    /// Paid credits fund requests, before or after the plan window is spent.
    pub credit_overage: bool,
    pub openai_credits: Option<jcode_usage_types::OpenAiCredits>,
    pub openai_reset_credits: Option<jcode_usage_types::OpenAiResetCredits>,
    /// Credits the account is paid in, such as a workspace seat's monthly cap.
    pub credits: Option<jcode_usage_types::CreditsReport>,
    pub fetched_at: Option<Instant>,
    pub last_error: Option<String>,
}

impl OpenAIUsageData {
    /// Recommend a reset only with fresh, account-matched availability and an
    /// actually reached limit. The general `exhausted` heuristic's 99% threshold
    /// is useful for failover, but must not encourage spending a reset early.
    pub fn banked_reset_available_for_account(&self, account_label: Option<&str>) -> bool {
        if self.is_stale() || self.last_error.is_some() {
            return false;
        }
        let Some(credits) = &self.openai_reset_credits else {
            return false;
        };
        if credits.available_count == 0 || credits.account_label.as_deref() != account_label {
            return false;
        }
        // OpenAI can report rounded 100% usage while still allowing requests.
        // Conversely an enforced limit need not have a corresponding window.
        if let Some(allowed) = credits.ordinary_usage_allowed {
            return !allowed;
        }
        self.hard_limit_reached
            || [self.five_hour.as_ref(), self.seven_day.as_ref()]
                .into_iter()
                .flatten()
                .any(|window| window.usage_ratio >= 1.0)
    }

    pub fn age_ms(&self) -> Option<u128> {
        self.fetched_at.map(|t| t.elapsed().as_millis())
    }

    pub fn freshness_state(&self) -> &'static str {
        if self.fetched_at.is_none() {
            "unknown"
        } else if self.is_stale() {
            "stale"
        } else {
            "fresh"
        }
    }

    pub fn exhausted(&self) -> bool {
        // A plan window funded by paid credits still serves requests, before
        // or after it is spent (the Codex CLI keeps using it). Live
        // usage_limit_reached errors stay authoritative for blocking.
        if self.credit_overage {
            return false;
        }
        if self.hard_limit_reached {
            return true;
        }
        // OpenAI reports rounded 99-100% windows while still serving requests
        // (e.g. from credits); its explicit allowed flag beats the heuristic.
        if self
            .openai_reset_credits
            .as_ref()
            .and_then(|credits| credits.ordinary_usage_allowed)
            == Some(true)
        {
            return false;
        }

        if !self.has_limits() {
            return false;
        }

        let mut windows = [self.five_hour.as_ref(), self.seven_day.as_ref()]
            .into_iter()
            .flatten()
            .peekable();
        windows.peek().is_some() && windows.all(|window| window.usage_ratio >= 0.99)
    }

    pub fn diagnostic_fields(&self) -> String {
        let fmt_ratio = |window: Option<&OpenAIUsageWindow>| {
            window
                .map(|w| format!("{:.1}%", w.usage_ratio * 100.0))
                .unwrap_or_else(|| "unknown".to_string())
        };

        format!(
            "freshness={} age_ms={} exhausted={} hard_limit_reached={} has_limits={} five_hour={} seven_day={} spark={} last_error={}",
            self.freshness_state(),
            self.age_ms()
                .map(|age| age.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            self.exhausted(),
            self.hard_limit_reached,
            self.has_limits(),
            fmt_ratio(self.five_hour.as_ref()),
            fmt_ratio(self.seven_day.as_ref()),
            fmt_ratio(self.spark.as_ref()),
            self.last_error.as_deref().unwrap_or("none")
        )
    }

    pub fn is_stale(&self) -> bool {
        if usage_reset_passed([
            self.five_hour.as_ref().and_then(|w| w.resets_at.as_deref()),
            self.seven_day.as_ref().and_then(|w| w.resets_at.as_deref()),
            self.spark.as_ref().and_then(|w| w.resets_at.as_deref()),
        ]) || self
            .additional_windows
            .iter()
            .any(|window| usage_reset_passed([window.resets_at.as_deref()]))
        {
            return true;
        }

        match self.fetched_at {
            Some(t) => {
                let ttl = if self.is_rate_limited() {
                    RATE_LIMIT_BACKOFF
                } else if self.is_transport_error() {
                    TRANSPORT_ERROR_BACKOFF
                } else if self.last_error.is_some() {
                    ERROR_BACKOFF
                } else {
                    CACHE_DURATION
                };
                t.elapsed() > ttl
            }
            None => true,
        }
    }

    fn is_rate_limited(&self) -> bool {
        self.last_error
            .as_ref()
            .map(|e| e.contains("429") || e.contains("rate limit") || e.contains("Rate limited"))
            .unwrap_or(false)
    }

    /// The request never received an HTTP response (DNS, connect, TLS, reset).
    pub(crate) fn is_transport_error(&self) -> bool {
        self.last_error
            .as_deref()
            .is_some_and(|e| e.starts_with(TRANSPORT_ERROR_PREFIX))
    }

    pub fn has_limits(&self) -> bool {
        self.five_hour.is_some()
            || self.seven_day.is_some()
            || self.spark.is_some()
            || !self.additional_windows.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultiAccountProviderKind {
    Anthropic,
    OpenAI,
}

impl MultiAccountProviderKind {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic",
            Self::OpenAI => "OpenAI",
        }
    }

    pub fn switch_command(self, label: &str) -> String {
        match self {
            Self::Anthropic => format!("/account switch {}", label),
            Self::OpenAI => format!("/account openai switch {}", label),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountUsageSnapshot {
    pub additional_windows: Vec<jcode_protocol::AccountUsageWindow>,
    pub label: String,
    pub email: Option<String>,
    pub exhausted: bool,
    pub primary_label: Option<String>,
    pub five_hour_ratio: Option<f32>,
    pub secondary_label: Option<String>,
    pub five_hour_resets_at: Option<String>,
    pub seven_day_resets_at: Option<String>,
    pub seven_day_ratio: Option<f32>,
    pub resets_at: Option<String>,
    pub error: Option<String>,
}

impl AccountUsageSnapshot {
    /// One-line reading of every window, worded like the info widget.
    pub fn summary(&self) -> String {
        self.summary_with(crate::config::config().display.usage_display_used())
    }

    pub fn summary_with(&self, display_used: bool) -> String {
        if let Some(error) = &self.error {
            return error.clone();
        }

        let reading = |ratio: f32| usage_reading(ratio * 100.0, display_used);
        let mut parts = Vec::new();
        if let Some(ratio) = self.five_hour_ratio {
            parts.push(format!(
                "{} {}",
                self.primary_label.as_deref().unwrap_or("primary"),
                reading(ratio)
            ));
        }
        if let Some(ratio) = self.seven_day_ratio {
            parts.push(format!(
                "{} {}",
                self.secondary_label.as_deref().unwrap_or("secondary"),
                reading(ratio)
            ));
        }
        for window in &self.additional_windows {
            parts.push(format!("{} {}", window.label, reading(window.usage_ratio)));
        }
        if let Some(reset) = &self.resets_at {
            parts.push(format!("resets {}", format_reset_time(reset)));
        }

        if parts.is_empty() {
            "limits unknown".to_string()
        } else {
            parts.join(", ")
        }
    }

    /// Windows as (utilization 0.0..=1.0, reset time) for reset policy.
    ///
    /// The snapshot carries one shared display deadline (the five-hour one
    /// first), so a full weekly window can only borrow it when no five-hour
    /// window exists. A full window without its own time is an unknown wait,
    /// never a zero one. Callers that can read the raw cached report should
    /// prefer [`crate::usage::cached_account_usage_windows`], which keeps each
    /// window's own deadline.
    pub fn window_ratios(&self) -> Vec<(f32, Option<String>)> {
        let mut out = Vec::new();
        if let Some(ratio) = self.five_hour_ratio {
            out.push((ratio, self.resets_at.clone()));
        }
        if let Some(ratio) = self.seven_day_ratio {
            let at = self
                .five_hour_ratio
                .is_none()
                .then(|| self.resets_at.clone());
            out.push((ratio, at.flatten()));
        }
        out.extend(
            self.additional_windows
                .iter()
                .map(|window| (window.usage_ratio, window.resets_at.clone())),
        );
        out
    }

    fn preference_score(&self) -> f32 {
        if self.error.is_some() {
            return f32::INFINITY;
        }
        self.five_hour_ratio
            .unwrap_or(0.0)
            .max(self.seven_day_ratio.unwrap_or(0.0))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountUsageProbe {
    pub provider: MultiAccountProviderKind,
    pub current_label: String,
    pub accounts: Vec<AccountUsageSnapshot>,
}

impl AccountUsageProbe {
    pub fn current_account(&self) -> Option<&AccountUsageSnapshot> {
        self.accounts
            .iter()
            .find(|account| account.label == self.current_label)
    }

    pub fn current_exhausted(&self) -> bool {
        self.current_account()
            .map(|account| account.exhausted)
            .unwrap_or(false)
    }

    pub fn has_multiple_accounts(&self) -> bool {
        self.accounts.len() > 1
    }

    pub fn best_available_alternative(&self) -> Option<&AccountUsageSnapshot> {
        if !self.current_exhausted() {
            return None;
        }

        self.accounts
            .iter()
            .filter(|account| account.label != self.current_label)
            .filter(|account| !account.exhausted && account.error.is_none())
            .min_by(|a, b| a.preference_score().total_cmp(&b.preference_score()))
    }

    pub fn all_accounts_exhausted(&self) -> bool {
        self.has_multiple_accounts()
            && self
                .accounts
                .iter()
                .filter(|account| account.error.is_none())
                .all(|account| account.exhausted)
    }

    pub fn switch_guidance(&self) -> Option<String> {
        let alternative = self.best_available_alternative()?;
        Some(format!(
            "Another {} account has headroom: `{}` ({}). Use `{}`.",
            self.provider.display_name(),
            alternative.label,
            alternative.summary(),
            self.provider.switch_command(&alternative.label)
        ))
    }
}

const RETRY_AT_MARKER: &str = "retry at ";

/// Annotate a usage fetch error with when the next probe is allowed, so
/// throttled accounts can show a countdown instead of a bare failure.
pub fn usage_error_with_retry(error: Option<String>, retry: Option<Instant>) -> Option<String> {
    let error = error?;
    let Some(retry) = retry else {
        return Some(error);
    };
    if error.contains(RETRY_AT_MARKER) {
        return Some(error);
    }
    let wait = retry.saturating_duration_since(Instant::now());
    let Ok(wait) = chrono::Duration::from_std(wait) else {
        // A deadline outside chrono's range must not erase the original error.
        return Some(error);
    };
    let at = chrono::Utc::now() + wait;
    Some(format!(
        "{error} ({RETRY_AT_MARKER}{})",
        at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    ))
}

/// RFC3339 retry time embedded by [`usage_error_with_retry`].
pub fn usage_error_retry_at(error: &str) -> Option<&str> {
    let start = error.find(RETRY_AT_MARKER)? + RETRY_AT_MARKER.len();
    let rest = &error[start..];
    let end = rest.find(')').unwrap_or(rest.len());
    let at = &rest[..end];
    match chrono::DateTime::parse_from_rfc3339(at) {
        Ok(_) => Some(at),
        Err(_) => None, // Malformed annotations are not usable retry deadlines.
    }
}

#[cfg(test)]
mod retry_hint_tests {
    use super::*;

    #[test]
    fn retry_hint_roundtrips() {
        let error = usage_error_with_retry(
            Some("HTTP 429".into()),
            Instant::now().checked_add(std::time::Duration::from_secs(3000)),
        )
        .unwrap();
        let at = usage_error_retry_at(&error).unwrap();
        let at = chrono::DateTime::parse_from_rfc3339(at).unwrap();
        let secs = at.signed_duration_since(chrono::Utc::now()).num_seconds();
        assert!((2990..=3001).contains(&secs), "{secs}");
        assert!(usage_error_retry_at("HTTP 429").is_none());
        assert_eq!(
            usage_error_with_retry(Some("x".into()), None).as_deref(),
            Some("x")
        );
    }

    #[test]
    fn malformed_retry_hints_are_not_deadlines() {
        for error in [
            "HTTP 429 (retry at invalid)",
            "retry at ",
            "retry at 2026-99-99",
        ] {
            assert!(usage_error_retry_at(error).is_none(), "{error}");
        }
        assert!(usage_error_with_retry(None, Some(Instant::now())).is_none());
        let annotated = "HTTP 429 (retry at 2026-11-10T12:00:00Z)";
        assert_eq!(
            usage_error_with_retry(Some(annotated.into()), Some(Instant::now())).as_deref(),
            Some(annotated)
        );
    }
}
