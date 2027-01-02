//! Bounded wire pages, reassembled only at record boundaries for the UI.
use crate::{
    ApiEvent, ApiRequest, HistoryMessage, JcodeClient, RenderedImage, RenderedImageAnchor,
};
use crate::{Error, ErrorKind, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use jcode_harness_api::history_trace::{HISTORY_TRACE_CAPABILITY, HistoryTrace};
use jcode_session_types::{
    HISTORY_ATTACHMENT_LIMIT, HISTORY_ATTACHMENT_PREFIX, HISTORY_ATTACHMENTS_CAPABILITY,
};
use serde::Deserialize;

fn protocol(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Protocol, message)
}

#[derive(Debug, Clone)]
pub struct HistoryPage {
    pub messages: Vec<HistoryMessage>,
    pub images: Vec<RenderedImage>,
    pub before: Option<String>,
    /// Genuine user prompts preceding the first message, if supplied by the server.
    pub prompt_offset: Option<usize>,
}

/// Entries align with page.messages. Missing, unsupported and malformed
/// optional metadata is represented as None without discarding a chat row.
#[derive(Debug, Clone)]
pub struct TracedHistoryPage {
    pub page: HistoryPage,
    pub traces: Vec<Option<HistoryTrace>>,
}

#[derive(Deserialize)]
struct Fragment {
    index: usize,
    start: usize,
    total: usize,
    text: String,
}
#[derive(Deserialize)]
struct Record {
    #[serde(deserialize_with = "paged_message")]
    message: HistoryMessage,
    images: Vec<RenderedImage>,
    #[serde(default)]
    prompt_offset: Option<usize>,
    #[serde(default)]
    trace: Option<serde_json::Value>,
}

// Only bounded fragments ever forwarded the daemon's stored stats directly.
// Normalize them at that boundary, leaving the public HistoryMessage intact.
fn paged_message<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> std::result::Result<HistoryMessage, D::Error> {
    let mut message = serde_json::Value::deserialize(de)?;
    if let Some(stats) = message
        .get_mut("response_stats")
        .and_then(serde_json::Value::as_object_mut)
    {
        if let Some(sum) = stats.remove("turn_prompt_tokens") {
            stats.insert("prompt_tokens".into(), sum);
        } else if stats
            .get("prompt_scope")
            .and_then(serde_json::Value::as_str)
            != Some("turn")
        {
            stats.remove("prompt_tokens");
        }
        if let Some(nanos) = stats
            .get("metered_cost_nanos")
            .and_then(serde_json::Value::as_u64)
        {
            stats.insert("metered_cost_nanos".into(), nanos.to_string().into());
        }
    }
    serde_json::from_value(message).map_err(serde::de::Error::custom)
}

impl JcodeClient {
    /// Fetch one bounded page, rebuilding records split over multiple frames.
    pub fn get_history_page(
        &self,
        session_id: &str,
        before: Option<String>,
    ) -> Result<crate::HistoryPage> {
        page(self, session_id, before, false, false, None).map(|(page, _)| page)
    }

    /// Read the same authorized raw page, preserving optional history_trace_v1
    /// timing metadata. Old servers return one None per message.
    pub fn get_history_page_with_trace(
        &self,
        session_id: &str,
        before: Option<String>,
    ) -> Result<TracedHistoryPage> {
        let mut traces = Vec::new();
        let (page, _) = page(self, session_id, before, false, false, Some(&mut traces))?;
        Ok(TracedHistoryPage { page, traces })
    }

    /// Fetch a page with consecutive identical error rows summarized. Cursors
    /// from this method must only be used with this method. Use
    /// `get_history_page` for the individual rows.
    pub fn get_history_page_compact_errors(
        &self,
        session_id: &str,
        before: Option<String>,
    ) -> Result<crate::HistoryPage> {
        page(self, session_id, before, true, false, None).map(|(page, _)| page)
    }

    pub fn get_clean_history_page(
        &self,
        session_id: &str,
        before: Option<String>,
    ) -> Result<crate::HistoryPage> {
        page(self, session_id, before, false, true, None).map(|(page, _)| page)
    }

    /// Text-only owner prompt previews from ordinal `from`, at most `limit`
    /// (server caps at 256). Returns the session's total owner prompts too.
    /// Never pulls transcript pages, images or tool payloads.
    pub fn get_prompt_previews(
        &self,
        session_id: &str,
        from: usize,
        limit: usize,
    ) -> Result<(usize, Vec<crate::PromptPreview>)> {
        if !self.supports("prompt_previews_v1") {
            return Err(Error::new(
                ErrorKind::UnsupportedCapability,
                "This machine does not provide prompt previews.",
            ));
        }
        let frame = self.request(ApiRequest::GetPromptPreviews {
            session_id: session_id.into(),
            from,
            limit,
        })?;
        match frame.event {
            ApiEvent::PromptPreviews {
                session_id: got,
                total,
                previews,
            } if got == session_id => Ok((total, previews)),
            ApiEvent::Error { code, message } => {
                Err(crate::Error::new(crate::ErrorKind::Harness(code), message))
            }
            other => Err(crate::Error::new(
                crate::ErrorKind::Protocol,
                format!("unexpected prompt_previews reply: {other:?}"),
            )),
        }
    }

    /// Fetch a lazy history image in bounded chunks.
    pub fn get_history_image(&self, session_id: &str, key: &str) -> Result<String> {
        if key.starts_with(HISTORY_ATTACHMENT_PREFIX) {
            return Err(protocol("Expected an image key"));
        }
        history_payload(self, session_id, key)
    }

    /// Read a stored file or reply URI from one row of the attached session.
    /// Requires `history_attachments_v1`. No local file is opened.
    pub fn get_history_attachment(
        &self,
        session_id: &str,
        row_id: &str,
        source: crate::HistoryAttachment<'_>,
    ) -> Result<Vec<u8>> {
        if !self.supports(HISTORY_ATTACHMENTS_CAPABILITY) {
            return Err(Error::new(
                ErrorKind::UnsupportedCapability,
                "This machine does not provide history attachments.",
            ));
        }
        let selector = serde_json::to_string(&(session_id, row_id, source))
            .map_err(|_| protocol("Invalid history attachment"))?;
        let key = format!("{HISTORY_ATTACHMENT_PREFIX}{selector}");
        let data = history_payload(self, session_id, &key)?;
        let bytes = STANDARD
            .decode(data)
            .map_err(|_| protocol("Invalid history attachment"))?;
        if bytes.len() > HISTORY_ATTACHMENT_LIMIT {
            return Err(protocol("Invalid history attachment"));
        }
        Ok(bytes)
    }
}

fn validated_trace(message: &HistoryMessage, value: serde_json::Value) -> Option<HistoryTrace> {
    let id = message.id.as_deref()?;
    let Ok(trace) = serde_json::from_value::<HistoryTrace>(value) else {
        return None;
    };
    if !trace.valid_for(id, &message.role) {
        return None;
    }
    if trace.tool_started_at_ms.is_some() {
        let tool = message.tool.as_ref().filter(|tool| !tool.id.is_empty())?;
        trace.tool_interval(tool.duration_ms)?;
    }
    Some(trace)
}

pub(crate) fn page(
    client: &JcodeClient,
    session_id: &str,
    before: Option<String>,
    compact_error_runs: bool,
    clean_chat: bool,
    mut traces: Option<&mut Vec<Option<HistoryTrace>>>,
) -> Result<(HistoryPage, u64)> {
    let trace_enabled =
        !clean_chat && !compact_error_runs && client.supports(HISTORY_TRACE_CAPABILITY);
    let mut cursor = before;
    let mut first_order = None;
    let mut rows: Vec<String> = Vec::new();
    let mut partial: Option<(usize, usize, usize, Vec<String>)> = None;
    let boundary = loop {
        let (frame, order) = client.request_with_order(ApiRequest::GetHistoryPage {
            session_id: session_id.into(),
            before: cursor.clone(),
            limit: 128,
            compact_error_runs,
            clean_chat,
        })?;
        let boundary = *first_order.get_or_insert(order);
        let (fragments, next) = match frame.event {
            ApiEvent::HistoryPage {
                session_id: owner,
                fragments,
                before,
            } if owner == session_id => (fragments, before),
            ApiEvent::Error { code, message } => {
                return Err(Error::new(ErrorKind::Harness(code), message));
            }
            _ => {
                return Err(Error::new(
                    ErrorKind::UnexpectedReply,
                    "Unexpected history page reply",
                ));
            }
        };
        if next.is_some() && next == cursor {
            return Err(protocol("Repeated history cursor"));
        }
        if fragments.is_empty() && next.is_some() {
            return Err(protocol("Empty history page with cursor"));
        }
        for value in fragments {
            let frag: Fragment =
                serde_json::from_value(value).map_err(|e| protocol(e.to_string()))?;
            if frag.text.is_empty()
                || frag
                    .start
                    .checked_add(frag.text.len())
                    .is_none_or(|end| end > frag.total)
            {
                return Err(protocol("Invalid history fragment"));
            }
            if let Some((index, start, total, mut pieces)) = partial.take() {
                if frag.index != index
                    || frag.total != total
                    || frag.start + frag.text.len() != start
                {
                    return Err(protocol("Discontinuous history fragment"));
                }
                pieces.push(frag.text);
                if frag.start == 0 {
                    pieces.reverse();
                    rows.push(pieces.concat());
                } else {
                    partial = Some((index, frag.start, total, pieces));
                }
            } else {
                if frag.start + frag.text.len() != frag.total {
                    return Err(protocol("Incomplete history fragment tail"));
                }
                if frag.start == 0 {
                    rows.push(frag.text);
                } else {
                    partial = Some((frag.index, frag.start, frag.total, vec![frag.text]));
                }
            }
        }
        cursor = next;
        if partial.is_none() {
            break boundary;
        }
        if cursor.is_none() {
            return Err(protocol("Truncated history record"));
        }
    };
    rows.reverse();
    let mut messages = Vec::with_capacity(rows.len());
    let mut images = Vec::new();
    let mut users = 0;
    let mut prompt_offset = None;
    for row in rows {
        let record: Record = serde_json::from_str(&row)
            .map_err(|e| protocol(format!("Invalid history record: {e}")))?;
        if messages.is_empty() {
            prompt_offset = record.prompt_offset;
        }
        for mut image in record.images {
            if let Some(index) = &mut image.history_message_index {
                *index += messages.len();
            }
            if let Some(RenderedImageAnchor::UserPrompt { ordinal }) = &mut image.anchor {
                *ordinal += users;
            }
            images.push(image);
        }
        if record.message.role == "user" {
            users += 1;
        }
        if let Some(output) = traces.as_mut() {
            let trace = record
                .trace
                .filter(|_| trace_enabled)
                .and_then(|value| validated_trace(&record.message, value));
            output.push(trace);
        }
        messages.push(record.message);
    }
    Ok((
        HistoryPage {
            messages,
            images,
            before: cursor,
            prompt_offset,
        },
        boundary,
    ))
}

fn history_payload(client: &JcodeClient, session_id: &str, key: &str) -> Result<String> {
    let file = key.starts_with(HISTORY_ATTACHMENT_PREFIX);
    let mut expected_total = None;
    let mut result = String::new();
    loop {
        let request = if key.starts_with("img_") {
            ApiRequest::GetSessionImage {
                session_id: session_id.into(),
                image_id: key.into(),
                offset: result.len(),
            }
        } else {
            ApiRequest::GetHistoryImageChunk {
                session_id: session_id.into(),
                key: key.into(),
                offset: result.len(),
            }
        };
        let frame = client.request(request)?;
        if file && matches!(&frame.event, ApiEvent::SessionImage { .. }) {
            return Err(protocol("Unexpected attachment response"));
        }
        match frame.event {
            ApiEvent::HistoryImageChunk {
                session_id: owner,
                key: actual,
                offset,
                total,
                data,
                ..
            }
            | ApiEvent::SessionImage {
                session_id: owner,
                image_id: actual,
                offset,
                total,
                data,
                ..
            } => {
                if file
                    && (owner != session_id
                        || total > HISTORY_ATTACHMENT_LIMIT.div_ceil(3) * 4
                        || *expected_total.get_or_insert(total) != total
                        || data.len() != total.saturating_sub(offset).min(512 * 1024))
                {
                    return Err(protocol("Invalid attachment chunk"));
                }
                if actual != key
                    || offset != result.len()
                    || data.is_empty() && offset < total
                    || offset.checked_add(data.len()).is_none_or(|end| end > total)
                {
                    return Err(protocol("Invalid image chunk"));
                }
                result.push_str(&data);
                if result.len() == total {
                    return Ok(result);
                }
            }
            ApiEvent::Error { code, message } => {
                return Err(Error::new(ErrorKind::Harness(code), message));
            }
            _ => {
                return Err(Error::new(
                    ErrorKind::UnexpectedReply,
                    "Unexpected image chunk reply",
                ));
            }
        }
    }
}
