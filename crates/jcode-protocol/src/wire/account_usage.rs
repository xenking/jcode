use serde::{Deserialize, Serialize};

/// A provider-reported account limit beyond the two legacy quota slots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountUsageWindow {
    pub label: String,
    pub usage_ratio: f32,
    pub resets_at: Option<String>,
}

/// Credential-free usage attributed to an OAuth account on the daemon host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountUsageSnapshot {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_windows: Vec<AccountUsageWindow>,
    pub label: String,
    pub email: Option<String>,
    pub exhausted: bool,
    pub primary_label: Option<String>,
    pub five_hour_ratio: Option<f32>,
    pub secondary_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_hour_resets_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seven_day_resets_at: Option<String>,
    pub seven_day_ratio: Option<f32>,
    pub resets_at: Option<String>,
    pub error: Option<String>,
    /// Banked usage resets claimable now. `None` when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banked_resets: Option<u64>,
    /// Currently usable saved resets, distinct from the total.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banked_usable: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banked_cached_source: Option<String>,
    /// RFC3339 expiry of the soonest-expiring banked reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banked_expires_at: Option<String>,
    /// RFC3339 time the next banked reset unlocks when none are claimable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banked_next_at: Option<String>,
}
