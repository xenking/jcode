//! Bounded wire pages, reassembled only at record boundaries for the UI.
use crate::{
    ApiEvent, ApiRequest, HistoryMessage, JcodeClient, RenderedImage, RenderedImageAnchor,
};
use crate::{Error, ErrorKind, Result};
use jcode_harness_api::history_trace::{HISTORY_TRACE_CAPABILITY, HistoryTrace};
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
    message: HistoryMessage,
    images: Vec<RenderedImage>,
    #[serde(default)]
    prompt_offset: Option<usize>,
    #[serde(default)]
    trace: Option<serde_json::Value>,
}

impl JcodeClient {
    /// Fetch one bounded page, rebuilding records split over multiple frames.
    pub fn get_history_page(
        &self,
        session_id: &str,
        before: Option<String>,
    ) -> Result<crate::HistoryPage> {
        page(self, session_id, before, false, false, None)
    }

    /// Read the same authorized raw page, preserving optional history_trace_v1
    /// timing metadata. Old servers return one None per message.
    pub fn get_history_page_with_trace(
        &self,
        session_id: &str,
        before: Option<String>,
    ) -> Result<TracedHistoryPage> {
        let mut traces = Vec::new();
        let page = page(self, session_id, before, false, false, Some(&mut traces))?;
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
        page(self, session_id, before, true, false, None)
    }

    pub fn get_clean_history_page(
        &self,
        session_id: &str,
        before: Option<String>,
    ) -> Result<crate::HistoryPage> {
        page(self, session_id, before, false, true, None)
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
        image(self, session_id, key)
    }
}

fn page(
    client: &JcodeClient,
    session_id: &str,
    before: Option<String>,
    compact_error_runs: bool,
    clean_chat: bool,
    mut traces: Option<&mut Vec<Option<HistoryTrace>>>,
) -> Result<HistoryPage> {
    let trace_enabled =
        !clean_chat && !compact_error_runs && client.supports(HISTORY_TRACE_CAPABILITY);
    let mut cursor = before;
    let mut rows: Vec<String> = Vec::new();
    let mut partial: Option<(usize, usize, usize, Vec<String>)> = None;
    loop {
        let frame = client.request(ApiRequest::GetHistoryPage {
            session_id: session_id.into(),
            before: cursor.clone(),
            limit: 128,
            compact_error_runs,
            clean_chat,
        })?;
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
            break;
        }
        if cursor.is_none() {
            return Err(protocol("Truncated history record"));
        }
    }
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
                .and_then(|value| serde_json::from_value::<HistoryTrace>(value).ok())
                .filter(|t| {
                    record
                        .message
                        .id
                        .as_deref()
                        .is_some_and(|id| t.valid_for(id, &record.message.role))
                        && (t.tool_started_at_ms.is_none()
                            || record.message.tool.as_ref().is_some_and(|tool| {
                                !tool.id.is_empty() && t.tool_interval(tool.duration_ms).is_some()
                            }))
                });
            output.push(trace);
        }
        messages.push(record.message);
    }
    Ok(HistoryPage {
        messages,
        images,
        before: cursor,
        prompt_offset,
    })
}

fn image(client: &JcodeClient, session_id: &str, key: &str) -> Result<String> {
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
        match frame.event {
            ApiEvent::HistoryImageChunk {
                key: actual,
                offset,
                total,
                data,
                ..
            }
            | ApiEvent::SessionImage {
                image_id: actual,
                offset,
                total,
                data,
                ..
            } => {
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
