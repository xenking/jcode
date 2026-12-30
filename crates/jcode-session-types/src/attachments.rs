//! Attachments carried by a user message: files and positioned pastes, plus
//! the marker and label used to render pasted blocks in compact text.

use serde::{Deserialize, Serialize};

pub const HISTORY_ATTACHMENTS_CAPABILITY: &str = "history_attachments_v1";
pub const HISTORY_ATTACHMENT_PREFIX: &str = "attachment:v1:";
pub const HISTORY_ATTACHMENT_LIMIT: usize = 10 * 1024 * 1024;

/// A file on one stable history row. Neither variant accepts a host path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryAttachment<'a> {
    /// One-based ordinal among the row's stored files, excluding pastes.
    File(usize),
    /// The exact session-file URI in an Ask or applet answer.
    Reply(&'a str),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Attachment {
    File {
        name: String,
        mime: String,
        size: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    PastedText {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<u32>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StoredAttachment {
    File {
        name: String,
        mime: String,
        size: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    PastedText {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<u32>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageAttachments {
    pub display_content: String,
    pub items: Vec<StoredAttachment>,
}

pub fn paste_marker(anchor: u32) -> String {
    format!("[#paste {anchor}]")
}

pub fn paste_label(anchor: u32, text: &str) -> String {
    let lines = text.split('\n').count();
    if lines == 1 {
        format!("[Paste #{anchor}, {} chars]", text.encode_utf16().count())
    } else {
        format!("[Paste #{anchor}, {lines} lines]")
    }
}
