#![deny(unsafe_code)]

use serde::{Deserialize, Serialize};

mod openai_credits;
mod stats;
pub use openai_credits::OpenAiCredits;
pub use stats::*;

/// Read-only banked reset metadata from the ChatGPT usage response, pinned to
/// the login whose usage was fetched. `None` label denotes the default scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiResetCredits {
    pub available_count: u64,
    /// One expiry per available reset, in RFC3339. Missing entries are unknown.
    pub available_expirations: Vec<Option<String>>,
    pub account_label: Option<String>,
    pub ordinary_usage_allowed: Option<bool>,
}

/// Read-only Claude session-limit reset offer (the `/limit-reset` program),
/// pinned to the login whose usage was fetched. `None` label is the default
/// scope. Only fetched at the five-hour wall, where the offer applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnthropicLimitResetOffer {
    pub account_label: Option<String>,
    /// The server says a reset can be claimed right now.
    pub available: bool,
    /// RFC3339 time the next reset becomes available when one was spent.
    pub next_available_at: Option<String>,
    pub resets_per_week: u64,
}

/// Read-only Claude saved limit resets (the `cedar_ember` program, shown by
/// Claude Code as banked resets), pinned to the login whose usage was fetched.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnthropicBankedResets {
    pub account_label: Option<String>,
    /// Unexpired resets left across all grants, usable now or not.
    pub available_count: u64,
    /// Resets the server says can be spent right now.
    pub usable_count: u64,
    /// RFC3339 expiry of the soonest-expiring unexpired grant.
    pub expires_at: Option<String>,
    /// Why nothing is spendable: the server's `ineligible_reason`, or
    /// `cooldown` while `cooldown_until` is in the future.
    pub reason: Option<String>,
    /// RFC3339 time a spent-recently account may claim again.
    pub cooldown_until: Option<String>,
    /// Every grant the server listed, soonest expiry first.
    pub grants: Vec<BankedGrant>,
    /// Stale imported observation, never authority to spend a reset. The
    /// source is displayed to distinguish it from a live provider response.
    pub cached_source: Option<String>,
}

/// One saved-reset grant and whether it can be spent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BankedGrant {
    pub id: String,
    pub label: Option<String>,
    pub remaining: u64,
    /// RFC3339 expiry, when the grant has one.
    pub expires_at: Option<String>,
    pub status: BankedGrantStatus,
    /// The grant the server would spend next.
    pub next: bool,
}

/// What can be done with a saved-reset grant right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BankedGrantStatus {
    Expired,
    Redeemed,
    Paused,
    Available,
    Unavailable,
}

/// How an account is billed, as shown beside its name and used as the default
/// routing kind. Mirrors the routing policy's account kinds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CredentialKind {
    /// Rate windows (5h, 7d, ...) that reset on their own.
    #[default]
    Subscription,
    /// A prepaid or monthly grant spent in money or credits.
    Credits,
    /// Pay per token.
    Metered,
}

impl CredentialKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Subscription => "subscription",
            Self::Credits => "credits",
            Self::Metered => "metered",
        }
    }
}

/// Who a saved login is, for display. Never carries token material.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountIdentity {
    /// Credential family: `claude`, `openai`, or an API-key provider id.
    pub provider: String,
    /// Internal, stable label (`claude-fox`). Never the only thing shown.
    pub label: String,
    /// What the user called the login, if they did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Masked email of the login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Human plan, for example `Max 20x`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// What to print for this login: the user's name, else the organization or
    /// email, plus the plan (`team · Max 20x`).
    pub display_name: String,
    pub kind: CredentialKind,
    #[serde(default)]
    pub active: bool,
    /// Resolved account icon: the `[[routing.accounts]]` override, else the
    /// stable default for the label. Shown first wherever the account is named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

/// What an account's balance is denominated in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CreditUnit {
    #[default]
    Credits,
    Usd,
}

/// Credit balance and spend for an account that is paid in credits or dollars
/// (ChatGPT credits, Cursor on-demand spend, Claude extra-usage credits).
///
/// `None` fields are unknown. A provider that does not state a figure must not
/// be shown as zero: `state` is `Unknown` when the endpoint gave no usable
/// numbers at all.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CreditsReport {
    pub state: CreditsState,
    pub unit: CreditUnit,
    /// Remaining balance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance: Option<f64>,
    /// Spent in the current period.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    /// Period or spend limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(default)]
    pub unlimited: bool,
    /// RFC3339 end of the billing period, when the provider reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    /// `resets_at` is the provider's usual cycle boundary (a calendar month),
    /// not a date the provider stated. Clients show it as approximate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resets_estimated: bool,
    /// Spend granted beyond the plan (Cursor bonus usage).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bonus: Option<f64>,
    /// Pay-as-you-go spend past the plan, against its own cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_demand: Option<SpendCap>,
}

/// Spend against a cap. `None` is unknown, never zero.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpendCap {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CreditsState {
    /// The provider did not report usable numbers.
    #[default]
    Unknown,
    Known,
}

#[derive(Debug, Clone, Default)]
pub struct ProviderUsage {
    /// Stable activity ledger key. Never render this as account identity.
    pub oauth_source_key: Option<String>,
    pub provider_name: String,
    /// Model routes advertised by the provider, or unknown if not reported.
    pub models: Option<bool>,
    pub limits: Vec<UsageLimit>,
    pub extra_info: Vec<(String, String)>,
    pub hard_limit_reached: bool,
    /// OpenAI: paid credits fund requests, before or after the plan window is
    /// spent, so a reached plan limit does not make the account unusable.
    pub openai_credit_overage: bool,
    pub openai_credits: Option<OpenAiCredits>,
    pub openai_reset_credits: Option<OpenAiResetCredits>,
    pub anthropic_limit_reset: Option<AnthropicLimitResetOffer>,
    pub anthropic_banked_resets: Option<AnthropicBankedResets>,
    pub error: Option<String>,
    /// When jcode last successfully used this login/credential (unix seconds).
    /// Drives most-recently-used-first ordering in `/usage`. `None` sorts last.
    pub last_used_unix_secs: Option<u64>,
    /// Which saved login this report describes.
    pub account: Option<AccountIdentity>,
    /// Credit balance and spend, for accounts paid in credits or dollars.
    pub credits: Option<CreditsReport>,
}

/// Credential-free provider usage shared with attached clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteProviderUsage {
    pub provider_name: String,
    /// Unknown when omitted by older servers or unavailable from the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<bool>,
    pub limits: Vec<RemoteUsageLimit>,
    pub account: Option<AccountIdentity>,
    pub credits: Option<CreditsReport>,
    pub error: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteUsageLimit {
    pub name: String,
    pub usage_percent: f32,
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UsageLimit {
    pub name: String,
    pub usage_percent: f32,
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ProviderUsageProgress {
    pub results: Vec<ProviderUsage>,
    pub completed: usize,
    pub total: usize,
    pub done: bool,
    pub from_cache: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CopilotUsageTracker {
    pub today: DayUsage,
    pub month: MonthUsage,
    pub all_time: AllTimeUsage,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DayUsage {
    pub date: String,
    pub requests: u64,
    pub premium_requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MonthUsage {
    pub month: String,
    pub requests: u64,
    pub premium_requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AllTimeUsage {
    pub requests: u64,
    pub premium_requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// Local usage of one model route, aggregated across reasoning efforts.
///
/// `count` is the number of agent turns with at least one persisted assistant
/// response on this route. Tool continuations in the same turn count once.
/// Tracking is prospective, not an estimate of all-time usage. Picker selections
/// are a separate legacy signal and never contribute to the tracked-turn count.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ModelUsage {
    pub count: u64,
    pub last_used_unix_secs: Option<u64>,
    pub tracking_started_unix_secs: Option<u64>,
    pub selection_count: u64,
    pub last_selected_unix_secs: Option<u64>,
}

impl ModelUsage {
    /// Merge a possibly delayed observation from another session. Counts cannot
    /// regress within one tracking epoch. A newer epoch represents a new ledger.
    pub fn merge_observation(&mut self, observed: &Self) {
        if observed.tracking_started_unix_secs > self.tracking_started_unix_secs {
            self.count = observed.count;
            self.last_used_unix_secs = observed.last_used_unix_secs;
            self.tracking_started_unix_secs = observed.tracking_started_unix_secs;
        } else if observed.tracking_started_unix_secs == self.tracking_started_unix_secs {
            self.count = self.count.max(observed.count);
            self.last_used_unix_secs = self.last_used_unix_secs.max(observed.last_used_unix_secs);
        }
        self.selection_count = self.selection_count.max(observed.selection_count);
        self.last_selected_unix_secs = self
            .last_selected_unix_secs
            .max(observed.last_selected_unix_secs);
    }
}

/// Compare usage best-first for `sort_by`. Callers should apply search relevance
/// first and a stable model/route identity tie-breaker afterwards. Missing usage
/// means unknown, not never used. Historical selections seed unused routes.
pub fn compare_model_usage(a: Option<&ModelUsage>, b: Option<&ModelUsage>) -> std::cmp::Ordering {
    let key = |usage: Option<&ModelUsage>| {
        usage.map(|u| {
            (
                u.count,
                u.last_used_unix_secs,
                u.selection_count,
                u.last_selected_unix_secs,
            )
        })
    };
    key(b).cmp(&key(a))
}

#[cfg(test)]
mod model_usage_tests {
    use super::*;

    #[test]
    fn remote_models_are_tristate_and_older_snapshots_are_unknown() {
        let old = serde_json::json!({
            "provider_name": "Jcode", "limits": [], "account": null,
            "credits": null, "error": false
        });
        let report: RemoteProviderUsage = serde_json::from_value(old).unwrap();
        assert_eq!(report.models, None);
        assert!(
            serde_json::to_value(&report)
                .unwrap()
                .get("models")
                .is_none()
        );
        for value in [true, false] {
            let mut report = report.clone();
            report.models = Some(value);
            let json = serde_json::to_value(&report).unwrap();
            assert_eq!(json["models"], value);
            assert_eq!(
                serde_json::from_value::<RemoteProviderUsage>(json)
                    .unwrap()
                    .models,
                Some(value)
            );
        }
    }

    #[test]
    fn observations_are_monotonic_until_a_new_tracking_epoch() {
        let mut usage = ModelUsage {
            count: 4,
            last_used_unix_secs: Some(50),
            tracking_started_unix_secs: Some(10),
            selection_count: 9,
            last_selected_unix_secs: Some(8),
        };
        usage.merge_observation(&ModelUsage {
            count: 2,
            last_used_unix_secs: Some(30),
            tracking_started_unix_secs: Some(10),
            ..Default::default()
        });
        assert_eq!(usage.count, 4);
        assert_eq!(usage.last_used_unix_secs, Some(50));
        usage.merge_observation(&ModelUsage {
            count: 1,
            last_used_unix_secs: Some(60),
            tracking_started_unix_secs: Some(55),
            ..Default::default()
        });
        assert_eq!(usage.count, 1);
        assert_eq!(usage.selection_count, 9);
        usage.merge_observation(&ModelUsage {
            count: 100,
            tracking_started_unix_secs: Some(10),
            ..Default::default()
        });
        assert_eq!(usage.count, 1);
        assert_eq!(usage.last_used_unix_secs, Some(60));
    }

    #[test]
    fn usage_order_prefers_turns_then_recency_then_historical_selections() {
        let popular = ModelUsage {
            count: 2,
            last_used_unix_secs: Some(10),
            ..Default::default()
        };
        let recent = ModelUsage {
            count: 1,
            last_used_unix_secs: Some(20),
            ..Default::default()
        };
        let legacy = ModelUsage {
            selection_count: 100,
            last_selected_unix_secs: Some(30),
            ..Default::default()
        };
        let unused = ModelUsage::default();
        let mut entries = vec![
            None,
            Some(&unused),
            Some(&legacy),
            Some(&recent),
            Some(&popular),
        ];
        entries.sort_by(|a, b| compare_model_usage(*a, *b));
        assert_eq!(
            entries,
            vec![
                Some(&popular),
                Some(&recent),
                Some(&legacy),
                Some(&unused),
                None
            ]
        );
        assert!(compare_model_usage(Some(&popular), Some(&popular)).is_eq());
        let newer = ModelUsage {
            last_used_unix_secs: Some(11),
            ..popular.clone()
        };
        assert!(compare_model_usage(Some(&newer), Some(&popular)).is_lt());
    }

    #[test]
    fn usage_dto_defaults_missing_metadata_without_inventing_history() {
        let usage: ModelUsage = serde_json::from_str("{}").unwrap();
        assert_eq!(usage, ModelUsage::default());
        assert_eq!(usage.tracking_started_unix_secs, None);
    }
}
