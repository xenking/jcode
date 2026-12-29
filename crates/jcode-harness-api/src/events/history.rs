use super::decimal_nanos;
use serde::{Deserialize, Serialize};

/// Durable usage for one user turn, summed across its assistant/tool rounds.
/// Input is the raw provider-reported count, not normalized across providers.
/// Cache reads may be included in input (OpenAI) or separate (Anthropic).
/// Missing telemetry is unknown, not zero. Counts are absent if any assistant
/// round lacks that metric. This is not a session total or a bill.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ResponseStats {
    /// Whole-turn wall-clock seconds, including tools. Currently not persisted,
    /// so restored history leaves this absent. Never inferred from tool timings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// Complete sum of normalized prompts, already including cache reads and writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    /// Complete sum of stored API-equivalent estimates in billionths of a US
    /// dollar. A decimal string on the public wire. Missing is not zero.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "decimal_nanos::optional"
    )]
    pub metered_cost_nanos: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_tokens: Option<u64>,
    /// Distinct tool calls in the completed turn, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<u64>,
}

impl From<jcode_session_types::ResponseStats> for ResponseStats {
    fn from(value: jcode_session_types::ResponseStats) -> Self {
        Self {
            duration_secs: value.duration_secs,
            input_tokens: value.input_tokens,
            output_tokens: value.output_tokens,
            // The stored prompt_tokens is the last request's context size.
            // Only turn_prompt_tokens includes every round in the response.
            prompt_tokens: value.turn_prompt_tokens,
            cache_read_tokens: value.cache_read_tokens,
            cache_creation_tokens: value.cache_creation_tokens,
            metered_cost_nanos: value.metered_cost_nanos,
            tool_calls: value.tool_calls,
        }
    }
}

// Legacy bounded pages forwarded the daemon's stored response_stats JSON
// verbatim. Decode only that small field, without cloning large messages.
fn history_stats<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Option<ResponseStats>, D::Error> {
    let Some(mut value) = Option::<serde_json::Value>::deserialize(de)? else {
        return Ok(None);
    };
    if let Some(map) = value.as_object_mut() {
        if let Some(prompt) = map.remove("turn_prompt_tokens") {
            map.insert("prompt_tokens".into(), prompt);
        } else if map
            .get("metered_cost_nanos")
            .is_some_and(serde_json::Value::is_number)
        {
            // A numeric cost identifies a legacy daemon row. Its last
            // context size cannot substitute for a missing whole-turn sum.
            map.remove("prompt_tokens");
        }
        if let Some(nanos) = map
            .get("metered_cost_nanos")
            .and_then(serde_json::Value::as_u64)
        {
            map.insert("metered_cost_nanos".into(), nanos.to_string().into());
        }
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryMessage {
    /// Stable row identity for a row rendered from a stored message:
    /// `<session_id>:<stored_message.id>:<stored_timestamp_ms|none>:<duplicate_ordinal>:<row_ordinal>`.
    /// Unique within a session even when stored ids/keys repeat or are empty,
    /// and unchanged across fetches, restart insertions and compaction when
    /// rendered or vector indices move. Absent on display-only rows with no canonical rendered origin
    /// (compaction notice and divider, replay notices, memory injections,
    /// archived-image placeholders, `peek_session` previews) and older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Unix epoch milliseconds when the stored message was recorded, so
    /// clients show when it arrived rather than when they rendered it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<i64>,
    /// Present only on the final visible assistant row of a completed stored
    /// user turn. Tool-only intermediate rounds contribute to these totals.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "history_stats"
    )]
    pub response_stats: Option<ResponseStats>,
    /// "user" | "assistant" | "tool", plus display-only rows: "compaction"
    /// and "memory" (daemon-formatted label and expandable detail).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<jcode_session_types::MessageAuthor>,
    /// Daemon display role, not provider role. Use `transcript::history_role` for older servers.
    pub role: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<jcode_session_types::StoredAttachment>,
    /// On "tool" rows: the call this result answers, so clients can rebuild
    /// tool cards after a reload. `content` is the tool output. Absent from
    /// older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<HistoryTool>,
    /// On a "system" row recording an ask an attached client opened: the
    /// typed decision (`opened_by`, questions, answer, `answered_by`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<Box<jcode_session_types::AskRecord>>,
    /// On "memory" rows and `memory` tool rows: the entries read or written.
    /// Absent from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<Box<jcode_session_types::MemoryDisplay>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryTool {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The stored result was an error, so a reload shows the live failure.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub input: serde_json::Value,
    #[serde(flatten)]
    pub codemode: Option<Box<jcode_session_types::CodemodeSummary>>,
    /// The typed answer when this row is a completed `ask`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<Box<jcode_session_types::AskRecord>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ask_receipt: bool,
}
