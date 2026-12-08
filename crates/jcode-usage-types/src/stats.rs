use serde::{Deserialize, Serialize};

pub const USAGE_STATS_CAPABILITY: &str = "usage_stats";

/// Time bounds are UTC Unix milliseconds. The lower bound is inclusive and
/// the upper bound exclusive. An empty session list means all sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageStatsQuery {
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub session_ids: Vec<String>,
    pub group_by_session: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageTotals {
    pub requests: u64,
    /// Fresh input only. Read and write tokens are separate, disjoint buckets.
    /// Before cache-write recording was added, fresh input includes writes.
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_write_reported_requests: u64,
    /// Sum over priced requests, including API-equivalent estimates for subscriptions.
    pub cost_micros: Option<u64>,
    pub priced_requests: u64,
    pub estimated_cost_requests: u64,
    /// Cache reads divided by fresh input plus cache reads, excluding writes.
    pub cache_hit_ratio: Option<f64>,
}

impl std::fmt::Display for UsageTotals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hit = self
            .cache_hit_ratio
            .map_or_else(|| "n/a".into(), |ratio| format!("{:.1}%", ratio * 100.0));
        let writes = if self.cache_write_reported_requests == 0 {
            "n/a".into()
        } else {
            self.cache_write_tokens.to_string()
        };
        let cost = self.cost_micros.map_or_else(
            || "n/a".into(),
            |micros| {
                let estimate = if self.estimated_cost_requests > 0 {
                    " incl. API-equivalent estimates"
                } else {
                    ""
                };
                format!(
                    "${:.4} ({}/{} priced{estimate})",
                    micros as f64 / 1_000_000.0,
                    self.priced_requests,
                    self.requests
                )
            },
        );
        write!(
            f,
            "{} requests | {} input | {} output | {} cache read | {writes} cache write | {hit} cache hit | {cost}",
            self.requests, self.input_tokens, self.output_tokens, self.cache_read_tokens
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelUsageStats {
    pub provider: String,
    pub model: String,
    pub totals: UsageTotals,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionUsageStats {
    pub session_id: String,
    /// Latest observed provider and model within the query window.
    pub provider: String,
    pub model: String,
    pub totals: UsageTotals,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageStats {
    pub total: UsageTotals,
    pub by_model: Vec<ModelUsageStats>,
    pub by_session: Vec<SessionUsageStats>,
}
