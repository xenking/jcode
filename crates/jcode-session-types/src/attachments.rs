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

/// Resolve markers in the original prompt only, never in another pasted
/// block. A missing or duplicate position must not lose the attached text.
pub fn expand_pastes<'a>(
    content: &mut String,
    pastes: impl IntoIterator<Item = (Option<u32>, &'a str)>,
) {
    let mut replacements: Vec<(usize, usize, &str)> = Vec::new();
    let mut unplaced = Vec::new();
    for (anchor, block) in pastes {
        if let Some(anchor) = anchor {
            let marker = paste_marker(anchor);
            if let Some(start) = content.find(&marker)
                && !replacements.iter().any(|(at, ..)| *at == start)
            {
                replacements.push((start, marker.len(), block));
                continue;
            }
        }
        unplaced.push(block);
    }
    replacements.sort_unstable_by_key(|(start, ..)| *start);
    for (start, width, block) in replacements.into_iter().rev() {
        content.replace_range(start..start + width, block);
    }
    for block in unplaced {
        content.push_str(block);
    }
}

/// Recover the human-visible prompt from the text and attachments of a history row.
pub fn expand_stored_pastes(content: &mut String, attachments: &[StoredAttachment]) {
    expand_pastes(
        content,
        attachments.iter().filter_map(|item| match item {
            StoredAttachment::PastedText { text, anchor } => Some((*anchor, text.as_str())),
            _ => None,
        }),
    );
}

#[test]
fn stored_pastes_preserve_nested_markers_and_append_unanchored_blocks() {
    let paste = |anchor, text: &str| StoredAttachment::PastedText {
        anchor,
        text: text.into(),
    };
    let mut prompt = "📎 [#paste 4] then [#paste 7]".to_owned();
    expand_stored_pastes(
        &mut prompt,
        &[
            paste(Some(7), "second"),
            StoredAttachment::Unknown,
            paste(Some(4), "example: [#paste 7]"),
            paste(None, "\nthird"),
            paste(Some(4), "\nfourth"),
            paste(Some(9), "\nfifth"),
        ],
    );
    assert_eq!(
        prompt,
        "📎 example: [#paste 7] then second\nthird\nfourth\nfifth"
    );
    let mut empty = String::new();
    expand_stored_pastes(&mut empty, &[paste(None, "paste only")]);
    assert_eq!(empty, "paste only");
}
