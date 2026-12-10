//! Byte-bounded backward transcript fragments. Each fragment is a slice of one
//! JSON record. The opaque cursor validates the boundary against rewind/edits.
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::hash::{Hash, Hasher};

pub(super) const LAZY_IMAGE_PREFIX: &str = "jcode-lazy:";

pub(super) fn image_key(data: &str) -> String {
    format!("{:x}", Sha256::digest(data.as_bytes()))
}

/// Every record contains one rendered row and only metadata for its images.
/// Image bytes never enter a history response, even for the initial tail.
pub(super) fn records(session: &crate::session::Session) -> Result<Vec<String>, String> {
    let (messages, images, _, image_ids) =
        crate::session::render_messages_and_images_with_ids(session, usize::MAX);
    let mut image_rows = vec![Vec::new(); messages.len().max(1)];
    let user_indices: Vec<_> = messages
        .iter()
        .enumerate()
        .filter_map(|(i, m)| (m.role == "user").then_some(i))
        .collect();
    for (mut image, image_id) in images.into_iter().zip(image_ids) {
        let index = if let Some(boundary) = image.history_message_index {
            let index = boundary.min(image_rows.len() - 1);
            image.history_message_index = Some(boundary.saturating_sub(index));
            index
        } else {
            match &mut image.anchor {
                Some(crate::session::RenderedImageAnchor::UserPrompt { ordinal }) => user_indices
                    .get(*ordinal)
                    .copied()
                    .unwrap_or(image_rows.len() - 1),
                Some(crate::session::RenderedImageAnchor::ToolCall { id }) => messages
                    .iter()
                    .position(|m| m.tool_data.as_ref().is_some_and(|tool| &tool.id == id))
                    .unwrap_or(image_rows.len() - 1),
                None => image_rows.len() - 1,
            }
        };
        if let Some(crate::session::RenderedImageAnchor::UserPrompt { ordinal }) = &mut image.anchor
        {
            *ordinal = ordinal
                .saturating_sub(user_indices.partition_point(|user_index| *user_index < index));
        }
        image.data = format!("{LAZY_IMAGE_PREFIX}{image_id}");
        image_rows[index].push(image);
    }
    let mut records = Vec::with_capacity(image_rows.len());
    let mut prompt_offset = 0usize;
    for (index, message) in messages.into_iter().enumerate() {
        let is_prompt = is_owner_prompt(&message);
        #[derive(Serialize)]
        struct PagedTool {
            id: String,
            name: String,
            input: serde_json::Value,
            duration_ms: Option<u64>,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            is_error: bool,
            #[serde(flatten, skip_serializing_if = "Option::is_none")]
            codemode: Option<Box<jcode_session_types::CodemodeSummary>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            ask: Option<Box<jcode_session_types::AskRecord>>,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            ask_receipt: bool,
        }
        let (tool_ask, client_ask) = if message.role == "tool" {
            (message.ask, None)
        } else {
            (
                None,
                message.ask.filter(|record| record.opened_by.is_some()),
            )
        };
        let tool = (message.role == "tool")
            .then_some(message.tool_data)
            .flatten()
            .map(|tool| PagedTool {
                id: tool.id,
                name: tool.name,
                input: tool.input,
                duration_ms: message.tool_duration_ms,
                is_error: message.is_error,
                codemode: message.codemode,
                ask: tool_ask,
                ask_receipt: message.ask_receipt,
            });
        let mut row = serde_json::json!({ "role": message.role, "content": message.content,
            "timestamp_ms": message.timestamp_ms, "response_stats": message.response_stats, "tool": tool });
        if !message.attachments.is_empty() {
            row["attachments"] = serde_json::json!(message.attachments);
        }
        if let Some(record) = client_ask {
            row["ask"] = serde_json::json!(record);
        }
        if let Some(memory) = message.memory {
            row["memory"] = serde_json::json!(memory);
        }
        records.push(
            serde_json::json!({
                "message": row,
                "images": std::mem::take(&mut image_rows[index]),
                "prompt_offset": prompt_offset,
            })
            .to_string(),
        );
        prompt_offset += usize::from(is_prompt);
    }
    if records.is_empty() && !image_rows[0].is_empty() {
        records.push(serde_json::json!({"message":{"role":"system","content":""}, "images":image_rows.remove(0)}).to_string());
    }
    Ok(records)
}

/// Desktop's numbered user turns, including completed ask decisions. The
/// ordinal of a turn is the count of earlier rows passing this test.
fn is_owner_prompt(message: &crate::session::RenderedMessage) -> bool {
    !message.ask_receipt
        && crate::session::is_owner_prompt_row(
            &message.role,
            message.tool_data.as_ref().map(|t| t.name.as_str()),
            message.ask.is_some(),
            &message.content,
        )
}

/// Total owner prompts and a text-only window of them starting at `from`.
/// Only text is returned: no images, tool payloads or service rows.
pub(super) fn prompt_previews(
    session: &crate::session::Session,
    from: usize,
    limit: usize,
) -> (usize, Vec<crate::protocol::PromptPreview>) {
    let limit = limit.clamp(1, crate::protocol::MAX_PROMPT_PREVIEWS);
    let mut previews = Vec::new();
    let total = session.visit_owner_prompts(|p| {
        if p.ordinal >= from && previews.len() < limit {
            let ask_text = p.ask_record.map(ask_preview_text);
            let (text, truncated) = preview_text(ask_text.as_deref().unwrap_or(p.text));
            previews.push(crate::protocol::PromptPreview {
                ordinal: p.ordinal,
                text,
                truncated,
                ask: p.ask,
            });
        }
    });
    (total, previews)
}

pub(super) fn ask_preview_text(record: &jcode_session_types::AskRecord) -> String {
    if record.withdrawal_reason.is_some() || record.declined() {
        return record.model_text();
    }
    if let Some(answers) = &record.response.answers {
        return record
            .questions
            .iter()
            .enumerate()
            .map(|(index, question)| {
                let mut lines = vec![question.question.clone()];
                if let Some(answer) = answers.get(index) {
                    for selected in &answer.selected {
                        lines.push(selected.clone());
                        if let Some(note) = answer
                            .comments
                            .get(selected)
                            .filter(|note| !note.trim().is_empty())
                        {
                            lines.push(format!("Note: {note}"));
                        }
                    }
                    if let Some(other) = answer
                        .other
                        .as_ref()
                        .filter(|other| !other.trim().is_empty())
                    {
                        lines.push(other.clone());
                    }
                }
                lines.join("\n")
            })
            .collect::<Vec<_>>()
            .join("\n\n");
    }
    record
        .response
        .fields
        .as_ref()
        .map(|fields| {
            fields
                .iter()
                .filter_map(|(key, value)| {
                    let value = match value {
                        serde_json::Value::String(value) => value.clone(),
                        serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
                            value.to_string()
                        }
                        _ => return None,
                    };
                    Some(format!("{key}: {value}"))
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// Visible prompt text with service blocks and encoded payloads removed,
/// capped at [`crate::protocol::PROMPT_PREVIEW_CHARS`].
pub(super) fn preview_text(raw: &str) -> (String, bool) {
    let mut text = String::with_capacity(raw.len().min(4096));
    let mut rest = raw;
    while let Some(start) = rest.find("<system-reminder>") {
        text.push_str(&rest[..start]);
        rest = match rest[start..].find("</system-reminder>") {
            Some(end) => &rest[start + end + "</system-reminder>".len()..],
            None => "",
        };
    }
    text.push_str(rest);
    let mut joined = String::new();
    for word in text.split_inclusive(char::is_whitespace) {
        let token = word.trim_end_matches(char::is_whitespace);
        let whitespace = &word[token.len()..];
        let encoded = token.contains(";base64,")
            || token
                .split(|c: char| {
                    !c.is_ascii_alphanumeric() && !matches!(c, '+' | '/' | '=' | '-' | '_')
                })
                .any(|part| part.len() > 120);
        joined.push_str(if encoded { "[attachment]" } else { token });
        joined.push_str(whitespace);
    }
    let joined = joined.trim().to_owned();
    let limit = crate::protocol::PROMPT_PREVIEW_CHARS;
    match joined.char_indices().nth(limit) {
        Some((cut, _)) => (format!("{}…", joined[..cut].trim_end()), true),
        None => (joined, false),
    }
}

// JSON can expand each byte to six bytes when escaped. This keeps the entire
// NDJSON frame under 4 MiB even for adversarial control characters.
const MAX_RAW_BYTES: usize = 512 * 1024;
const MAX_ROWS: usize = 128;

#[derive(Debug, Serialize)]
pub(super) struct Fragment {
    pub index: usize,
    pub start: usize,
    pub total: usize,
    pub text: String,
}

#[derive(Debug, Serialize)]
pub(super) struct Page {
    pub fragments: Vec<Fragment>,
    pub before: Option<String>,
}

/// Presentation only. The source records remain available through raw paging.
pub(super) fn compact_error_runs(rows: &[String]) -> Vec<String> {
    let mut output = Vec::new();
    let mut index = 0;
    while index < rows.len() {
        let mut end = index + 1;
        while end < rows.len() && rows[end] == rows[index] {
            end += 1;
        }
        if end - index > 1
            && let Ok(mut row) = serde_json::from_str::<serde_json::Value>(&rows[index])
            && row["message"]["role"] == "error"
            && row["images"].as_array().is_some_and(Vec::is_empty)
            && let Some(content) = row["message"]["content"].as_str()
        {
            row["message"]["content"] = format!(
                "{content}\n\n[Repeated {} times. View raw history for individual events.]",
                end - index
            )
            .into();
            output.push(row.to_string());
        } else {
            output.extend(rows[index..end].iter().cloned());
        }
        index = end;
    }
    output
}

pub(super) fn projected_page(
    rows: &[String],
    before: Option<&str>,
    limit: usize,
    compact: bool,
) -> Result<Page, String> {
    let before = if compact {
        before
            .map(|value| {
                value
                    .strip_prefix("compact:")
                    .ok_or("cursor presentation mismatch")
            })
            .transpose()?
    } else {
        if before.is_some_and(|value| value.starts_with("compact:")) {
            return Err("cursor presentation mismatch".into());
        }
        before
    };
    let mut page = page_records(rows, before, limit)?;
    if compact {
        page.before = page.before.map(|cursor| format!("compact:{cursor}"));
    }
    Ok(page)
}

fn fingerprint(s: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn cursor(index: usize, end: usize, row: &str) -> String {
    format!("{index}:{end}:{:x}", fingerprint(row))
}

fn partial_cursor(index: usize, end: usize, row: &str, logical_index: usize) -> String {
    if index == logical_index {
        cursor(index, end, row)
    } else {
        format!("{}:{logical_index}", cursor(index, end, row))
    }
}

pub(super) fn page_records(
    rows: &[String],
    before: Option<&str>,
    limit: usize,
) -> Result<Page, String> {
    if rows.is_empty() {
        if before.is_some() {
            return Err("stale cursor".into());
        }
        return Ok(Page {
            fragments: vec![],
            before: None,
        });
    }
    let (mut index, mut end, mut logical_index) = if let Some(before) = before {
        let mut parts = before.split(':');
        let index: usize = parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or("invalid cursor")?;
        let end: usize = parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or("invalid cursor")?;
        let hash = parts
            .next()
            .and_then(|s| u64::from_str_radix(s, 16).ok())
            .ok_or("invalid cursor")?;
        let logical_index = match parts.next() {
            Some(value) => value.parse().map_err(|_| "invalid cursor")?,
            None => index,
        };
        if parts.next().is_some() || end == 0 {
            return Err("invalid cursor".into());
        }
        let matches = |row: &String| {
            end <= row.len() && row.is_char_boundary(end) && fingerprint(row) == hash
        };
        let resolved = if rows.get(index).is_some_and(&matches) {
            index
        } else {
            let mut found = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| matches(row))
                .map(|(i, _)| i);
            let candidate = found.next().ok_or("stale cursor")?;
            if found.next().is_some() {
                return Err("stale cursor".into());
            }
            candidate
        };
        (resolved, end, logical_index)
    } else {
        let index = rows.len() - 1;
        (index, rows[index].len(), index)
    };
    let mut fragments = Vec::new();
    let mut budget = MAX_RAW_BYTES;
    let limit = limit.clamp(1, MAX_ROWS);
    let before = loop {
        let row = &rows[index];
        if !fragments.is_empty() && end > budget {
            break Some(partial_cursor(index, end, row, logical_index));
        }
        let mut start = end.saturating_sub(budget);
        while start < end && !row.is_char_boundary(start) {
            start += 1;
        }
        if start == end {
            break Some(partial_cursor(index, end, row, logical_index));
        }
        fragments.push(Fragment {
            index: logical_index,
            start,
            total: row.len(),
            text: row[start..end].to_owned(),
        });
        budget -= end - start;
        if start > 0 {
            break Some(partial_cursor(index, start, row, logical_index));
        }
        if index == 0 {
            break None;
        }
        index -= 1;
        logical_index = index;
        end = rows[index].len();
        if budget < 4 || fragments.len() >= limit {
            break Some(cursor(index, end, &rows[index]));
        }
    };
    Ok(Page { fragments, before })
}
