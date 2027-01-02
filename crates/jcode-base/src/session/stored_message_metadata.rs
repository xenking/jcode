use crate::{
    message::{ContentBlock, Role},
    process_memory::estimate_json_bytes,
};
use jcode_session_types::{StoredDisplayRole, StoredMessage, StoredTokenUsage};

/// Same ordered envelope and omissions as StoredMessage, without cloning its
/// id, token metadata, or content Arc just to serialize an empty array.
#[derive(serde::Serialize)]
struct Metadata<'a> {
    id: &'a str,
    role: &'a Role,
    content: &'a [ContentBlock],
    #[serde(
        flatten,
        serialize_with = "jcode_session_types::stored_display_role_wire::serialize"
    )]
    display_role: &'a Option<StoredDisplayRole>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timestamp: &'a Option<chrono::DateTime<chrono::Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_started_at_ms: &'a Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_duration_ms: &'a Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_usage: &'a Option<StoredTokenUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempts_without_usage: &'a Option<Box<[jcode_session_types::AttemptTiming]>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    codemode: &'a Option<Box<jcode_session_types::CodemodeSummary>>,
}

fn metadata(message: &StoredMessage) -> Metadata<'_> {
    Metadata {
        id: &message.id,
        role: &message.role,
        content: &[],
        display_role: &message.display_role,
        timestamp: &message.timestamp,
        tool_started_at_ms: &message.tool_started_at_ms,
        tool_duration_ms: &message.tool_duration_ms,
        token_usage: &message.token_usage,
        attempts_without_usage: &message.attempts_without_usage,
        codemode: &message.codemode,
    }
}

pub(super) fn json_bytes(message: &StoredMessage) -> usize {
    estimate_json_bytes(&metadata(message)).saturating_sub(2)
        + message.content.serialized_json_bytes()
}

#[cfg(test)]
#[path = "stored_message_metadata_tests.rs"]
mod tests;
