//! Bounded attachments for human replies to questions and interactive reports.
use super::AskResponse;
use serde::{Deserialize, Serialize};

pub const REPLY_ATTACHMENTS_CAPABILITY: &str = "reply_attachments_v1";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReplyTarget {
    Other { question: usize },
    Comment { question: usize, option: String },
    Field { bind: String },
}

/// In-field markers `[#file N]` count from one within each target.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplyAttachment {
    pub target: ReplyTarget,
    pub file: jcode_session_types::Attachment,
}

impl ReplyAttachment {
    pub fn validate_batch(files: &[Self]) -> Result<(), &'static str> {
        if !(1..=8).contains(&files.len()) {
            return Err("Choose between one and eight files.");
        }
        let mut total = 0;
        for part in files {
            let jcode_session_types::Attachment::File {
                name,
                mime,
                size,
                data: Some(data),
                path: None,
            } = &part.file
            else {
                return Err("Reply files must contain bytes, never a path.");
            };
            if name.is_empty()
                || name.len() > 255
                || matches!(name.as_str(), "." | "..")
                || name.contains(['/', '\\'])
                || name.chars().any(char::is_control)
                || mime.is_empty()
                || mime.len() > 128
                || !mime.bytes().all(|c| c.is_ascii_graphic())
            {
                return Err("Invalid reply filename or media type.");
            }
            if *size > 10 * 1024 * 1024 || data.len() as u64 != size.div_ceil(3) * 4 {
                return Err("Choose a file up to 10 MiB with the correct size.");
            }
            total += size;
        }
        if total > 20 * 1024 * 1024 {
            return Err("Reply files exceed 20 MiB together.");
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AttachedReply {
    Ask {
        request_id: String,
        response: AskResponse,
    },
    Applet {
        instance: String,
        revision: u64,
        action: jcode_applet_types::Action,
        state: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_key: Option<String>,
    },
}
