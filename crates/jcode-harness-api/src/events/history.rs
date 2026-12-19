use super::ResponseStats;
use serde::{Deserialize, Serialize};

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
