//! Stored transcript rows as every client renders them.

use crate::{AskRecord, CodemodeSummary, MemoryDisplay, StoredAttachment};
use jcode_message_types::ToolCall;
use serde::{Deserialize, Serialize};

/// Durable usage for one user turn, summed across its assistant/tool rounds.
/// Input is the raw provider-reported count, not normalized across providers.
/// Cache reads may be included in input (OpenAI) or separate (Anthropic).
/// Missing telemetry is unknown, not zero. Counts are absent if any assistant
/// round lacks that metric. This is not a session total or a billing estimate.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ResponseStats {
    /// Whole-turn wall-clock seconds, including tools. Currently not persisted,
    /// so restored history leaves this absent. Never inferred from tool timings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    /// Full prompt size of this turn's final provider request, resolved with
    /// the provider that actually served it. Unlike the summed `input_tokens`
    /// field this is the current context size, not the sum of every tool round,
    /// so clients can restore it after a restart without a local transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    /// Sum of full prompts for all requests in a complete turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_prompt_tokens: Option<u64>,
    /// Sum of recorded API-equivalent estimates in billionths of a US dollar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metered_cost_nanos: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_tokens: Option<u64>,
    /// Distinct tool calls in the completed turn, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RenderedMessage {
    /// Stable identity of this rendered row when it comes from a stored
    /// message: `<session_id>:<stored_message.id>:<stored_timestamp_ms|none>:<duplicate_ordinal>:<row_ordinal>`.
    /// `None` for rows the daemon synthesizes with no canonical stored row
    /// behind them (compaction notice and divider, replay notices, memory
    /// injections, archived-image placeholders).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Unix epoch milliseconds when the stored message was recorded, so
    /// clients show when it arrived rather than when they rendered it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<i64>,
    /// Execution duration for a completed tool row, when recorded by the runner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_duration_ms: Option<u64>,
    /// On a tool row: the stored result was an error, so a reload shows the
    /// same failure the live row showed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codemode: Option<Box<CodemodeSummary>>,
    /// The typed answer of an `ask` result; the result text is derived from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<Box<AskRecord>>,
    /// A wait result for a decision already represented by its settled opener.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ask_receipt: bool,
    /// Display-only memory entries of a memory call or injection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<Box<MemoryDisplay>>,
    /// Present only on the final visible answer of a completed stored turn,
    /// including a confirmed user_response receipt. Intermediate tool rounds
    /// contribute to these totals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_stats: Option<ResponseStats>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<crate::MessageAuthor>,
    pub role: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<StoredAttachment>,
    pub tool_calls: Vec<String>,
    pub tool_data: Option<ToolCall>,
    /// Index of the stored session message this rendered message came from.
    /// `None` for synthetic UI-only messages (e.g. the compacted-history
    /// notice). Used to map user-facing rewind targets back to the stored
    /// transcript (issue #432).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored_index: Option<usize>,
}
