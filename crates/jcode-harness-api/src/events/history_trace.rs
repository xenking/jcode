//! Optional timing metadata on raw, byte-bounded history records.
use serde::{Deserialize, Serialize};

pub const HISTORY_TRACE_CAPABILITY: &str = "history_trace_v1";
pub const MAX_HISTORY_ATTEMPTS: usize = 512;

/// Metrics for exactly one persisted response. Prompt includes any cache
/// reads and writes. As in ResponseStats, meter values are API-equivalent
/// estimates expressed in decimal billionths of a US dollar.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metered_cost_nanos: Option<String>,
    /// Estimated API equivalent from the session host, never a subscription debit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_equivalent_nanos: Option<String>,
}

impl HistoryUsage {
    pub fn valid(&self) -> bool {
        [&self.provider, &self.model, &self.request_id]
            .into_iter()
            .flatten()
            .all(|s| !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
            && self
                .cache_read_tokens
                .zip(self.prompt_tokens)
                .is_none_or(|(cached, all)| cached <= all)
            && (self.api_equivalent_nanos.is_none()
                || (self.metered_cost_nanos.is_none()
                    && self.request_id.is_some()
                    && self.provider.is_some()
                    && self.model.is_some()
                    && self.prompt_tokens.is_some()
                    && self.output_tokens.is_some()))
            && self
                .metered_cost_nanos
                .as_deref()
                .or(self.api_equivalent_nanos.as_deref())
                .is_none_or(|s| {
                    s.len() <= 20
                        && s.bytes().all(|b| b.is_ascii_digit())
                        && s.parse::<u64>().is_ok()
                })
    }
}

/// One provider attempt in a stored assistant round, in the session host's
/// clock. Cancellation requires a recorded cancellation completion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryAttempt {
    pub round: usize,
    pub attempt: usize,
    pub started_at_ms: i64,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<HistoryUsage>,
}

/// A reference to an actual rendered user row of this session. The ordinal
/// is one-based. Each recorded round occurs once, on the first visible
/// assistant row or the associated tool result for a tool-only round.
/// Absent timing data does not establish that no calls took place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryTrace {
    pub version: u8,
    pub turn_row_id: String,
    pub turn_ordinal: usize,
    /// UTC milliseconds sampled with the runner's monotonic clock. Applies only
    /// to this row's tool duration. The message timestamp is a later receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_started_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<HistoryAttempt>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted_attempts: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

impl HistoryTrace {
    pub fn tool_interval(&self, duration_ms: Option<u64>) -> Option<(i64, i64)> {
        let start = self.tool_started_at_ms.filter(|&start| start >= 0)?;
        let end = start.checked_add_unsigned(duration_ms?)?;
        (end <= 9_007_199_254_740_991).then_some((start, end))
    }

    pub fn valid_for(&self, id: &str, role: &str) -> bool {
        let owner = self.turn_row_id == id && role == "user";
        self.version == 1
            && !id.is_empty()
            && !self.turn_row_id.is_empty()
            && self.turn_row_id.len() <= 2048
            && !self.turn_row_id.chars().any(char::is_control)
            && self.turn_ordinal > 0
            && (self.tool_started_at_ms.is_none() || role == "tool")
            && ((owner && self.attempts.is_empty() && self.omitted_attempts == 0)
                || (matches!(role, "tool" | "assistant") && self.turn_row_id != id))
            && self.attempts.len() <= MAX_HISTORY_ATTEMPTS
            && self.attempts.iter().all(|a| {
                a.round > 0
                    && a.attempt > 0
                    && a.usage.as_ref().is_none_or(HistoryUsage::valid)
                    && i64::try_from(a.duration_ms)
                        .is_ok_and(|duration| a.started_at_ms.checked_add(duration).is_some())
            })
            && self.attempts.windows(2).all(|w| {
                (w[0].round, w[0].attempt) < (w[1].round, w[1].attempt)
                    && (w[0].round != w[1].round || w[0].usage.is_none())
            })
    }
}
