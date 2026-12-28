//! Owner prompt projection: the numbered user turns of the canonical
//! transcript (typed prompts and completed ask decisions) without rendering
//! it. Rows, order and ordinals match [`super::render_messages_and_images_with_ids`]
//! filtered by [`is_owner_prompt_row`], but tool payloads and image bytes are
//! never copied, and the image index and ask sidecar load only on demand.

use super::context_messages::{
    auto_poke_user_message_display_summary, is_auto_poke_user_message, is_internal_system_reminder,
};
use super::{format_reasoning_markup, stored_message_renders_visible_message};
use crate::message::{ContentBlock, Role};
use crate::session::Session;
use jcode_session_types::AskRecord;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct SettledOpens(HashSet<String>);

impl SettledOpens {
    pub(super) fn classify(
        &mut self,
        name: &str,
        input: &serde_json::Value,
        content: &str,
        settled_open: bool,
    ) -> bool {
        if !jcode_session_types::is_ask_tool(name) {
            return false;
        }
        match input["action"].as_str() {
            Some("open") if settled_open => {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(content)
                    && let Some(id) = value["request_id"].as_str()
                {
                    self.0.insert(id.to_owned());
                }
                false
            }
            Some("wait") => input["request_id"]
                .as_str()
                .is_some_and(|id| self.0.contains(id)),
            _ => false,
        }
    }
}

/// One numbered owner turn. `text` is the rendered row content and is only
/// valid during the callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerPrompt<'a> {
    pub ordinal: usize,
    /// A completed `ask` decision rather than a typed prompt.
    pub ask: bool,
    pub text: &'a str,
    pub ask_record: Option<&'a AskRecord>,
}

const SERVICE_PREFIXES: [&str; 4] = [
    "**Background task** `",
    "**Background task started** `",
    "**Background task progress** `",
    "**Background task stalled** `",
];

/// The paging classifier for one rendered row: a nonblank user row that is
/// not a service notice or another sender's prompt, or an `ask` result
/// carrying a decision.
pub fn is_owner_prompt_row(
    role: &str,
    author: Option<&jcode_session_types::MessageAuthor>,
    tool_name: Option<&str>,
    has_record: bool,
    content: &str,
) -> bool {
    let text = content.trim();
    match role {
        "tool" => {
            tool_name.is_some_and(jcode_session_types::is_ask_tool)
                && (has_record || AskRecord::from_legacy(text).is_some())
        }
        "user" => {
            !text.is_empty()
                && author
                    .and_then(jcode_session_types::MessageAuthor::label)
                    .is_none()
                && !jcode_todo_policy::is_auto_poke_message(text)
                && !SERVICE_PREFIXES
                    .iter()
                    .any(|prefix| text.starts_with(prefix))
        }
        _ => false,
    }
}

impl Session {
    /// Visit owner prompts in transcript order and return their total.
    pub fn visit_owner_prompts(&self, mut visit: impl FnMut(OwnerPrompt<'_>)) -> usize {
        let mut walk = Walk {
            session: self,
            visit: &mut visit,
            total: 0,
            tools: HashMap::new(),
            image_index: None,
            open_asks: None,
            settled_opens: SettledOpens::default(),
        };
        walk.run();
        walk.total
    }

    /// Total owner prompts and the owned texts of `limit` of them from `from`.
    pub fn owner_prompt_window(
        &self,
        from: usize,
        limit: usize,
    ) -> (usize, Vec<(usize, bool, String)>) {
        let mut rows = Vec::new();
        let total = self.visit_owner_prompts(|prompt| {
            if prompt.ordinal >= from && rows.len() < limit {
                rows.push((prompt.ordinal, prompt.ask, prompt.text.to_owned()));
            }
        });
        (total, rows)
    }
}

struct Walk<'s, 'v, F: FnMut(OwnerPrompt<'_>)> {
    session: &'s Session,
    visit: &'v mut F,
    total: usize,
    /// Call id to tool name and input, borrowed in transcript order.
    tools: HashMap<&'s str, (&'s str, &'s serde_json::Value)>,
    image_index: Option<super::super::images::SessionImageIndex>,
    open_asks: Option<HashMap<String, Box<AskRecord>>>,
    settled_opens: SettledOpens,
}

impl<'s, F: FnMut(OwnerPrompt<'_>)> Walk<'s, '_, F> {
    fn emit(&mut self, ask: bool, text: &str, ask_record: Option<&AskRecord>) {
        (self.visit)(OwnerPrompt {
            ordinal: self.total,
            ask,
            text,
            ask_record,
        });
        self.total += 1;
    }

    fn user_row(&mut self, msg: &crate::session::StoredMessage, content: &str) {
        if is_owner_prompt_row("user", msg.author.as_ref(), None, false, content) {
            self.emit(false, content, None);
        }
    }

    fn run(&mut self) {
        let session = self.session;
        let messages = &session.messages;
        // The renderer's start with an unbounded compacted window: all
        // history, unless the compacted prefix renders nothing at all.
        let compacted = session
            .compaction
            .as_ref()
            .map_or(0, |state| state.compacted_count.min(messages.len()));
        let start = if compacted > 0
            && !messages[..compacted]
                .iter()
                .any(stored_message_renders_visible_message)
        {
            compacted
        } else {
            0
        };
        let mut text = String::new();
        let mut reasoning = String::new();
        for msg in &messages[start..] {
            if is_internal_system_reminder(msg)
                || auto_poke_user_message_display_summary(msg).is_some()
            {
                continue;
            }
            let user = msg.display_role.is_none()
                && matches!(msg.role, Role::User)
                && !is_auto_poke_user_message(msg)
                && !super::super::is_scheduled_task_message(msg);
            if user {
                self.user_message(msg, &mut text, &mut reasoning);
                continue;
            }
            for block in &msg.content {
                match block {
                    ContentBlock::ToolUse {
                        id, name, input, ..
                    } => self.tool_use(id, name, input),
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } => self.tool_result(msg, tool_use_id, content, *is_error),
                    _ => {}
                }
            }
        }
    }

    fn tool_use(&mut self, id: &'s str, name: &'s str, input: &'s serde_json::Value) {
        self.tools.insert(id, (name, input));
    }

    fn tool_result(
        &mut self,
        msg: &crate::session::StoredMessage,
        id: &str,
        content: &str,
        is_error: Option<bool>,
    ) {
        let Some(&(name, input)) = self.tools.get(id) else {
            return;
        };
        if !jcode_session_types::is_ask_tool(name)
            || (is_error.unwrap_or(false)
                && content.starts_with("[Tool 'ask' interrupted by server reload after "))
        {
            return;
        }
        let session_id = &self.session.id;
        let settled_open = input["action"] == "open"
            && self
                .open_asks
                .get_or_insert_with(|| {
                    super::super::open_ask_history::load(session_id).unwrap_or_default()
                })
                .contains_key(id);
        let receipt = self
            .settled_opens
            .classify(name, input, content, settled_open);
        let has_record = msg.ask.is_some() || settled_open;
        if !receipt && is_owner_prompt_row("tool", None, Some(name), has_record, content) {
            let stored = self
                .open_asks
                .as_ref()
                .and_then(|asks| asks.get(id))
                .map(Box::as_ref)
                .or(msg.ask.as_deref());
            let legacy = if stored.is_none() {
                AskRecord::from_legacy(content)
            } else {
                None
            };
            (self.visit)(OwnerPrompt {
                ordinal: self.total,
                ask: true,
                text: content,
                ask_record: stored.or(legacy.as_ref()),
            });
            self.total += 1;
        }
    }

    fn flush(
        &mut self,
        msg: &crate::session::StoredMessage,
        text: &mut String,
        reasoning: &mut String,
    ) {
        if text.is_empty() && reasoning.is_empty() {
            return;
        }
        if reasoning.is_empty() {
            self.user_row(msg, text);
        } else {
            reasoning.push_str(text);
            self.user_row(msg, reasoning);
        }
        text.clear();
        reasoning.clear();
    }

    /// Mirrors the renderer's block loop for a `user` row, keeping only text.
    fn user_message(
        &mut self,
        msg: &'s crate::session::StoredMessage,
        text: &mut String,
        reasoning: &mut String,
    ) {
        use super::super::images;
        let session = self.session;
        text.clear();
        reasoning.clear();
        let mut image_ordinal = 0usize;
        for (block_index, block) in msg.content.iter().enumerate() {
            match block {
                ContentBlock::Text { text: t, .. } => {
                    if images::image_blobs::is_unavailable_placeholder(t) {
                        image_ordinal += 1;
                    }
                    if images::is_archive_marker(t) {
                        let id = images::image_id(&session.id, &msg.id, image_ordinal);
                        image_ordinal += 1;
                        let index = self
                            .image_index
                            .get_or_insert_with(|| session.image_index());
                        if index
                            .reference(&id)
                            .is_some_and(|image| image.image_id != id)
                            || images::archived_image_media_type(t, &id).is_some()
                        {
                            continue;
                        }
                    }
                    if super::parse_attached_image_label(t).is_some()
                        || (images::is_image_annotation(t)
                            && t.split_once(": ").is_some_and(|(_, markers)| {
                                markers.split(", ").all(|marker| text.contains(marker))
                            }))
                    {
                        continue;
                    }
                    let body = super::super::strip_reload_interruption_marker(t);
                    let next_is_image = msg.content.get(block_index + 1).is_some_and(|next| {
                        matches!(next, ContentBlock::Image { .. })
                            || matches!(next, ContentBlock::Text { text, .. } if images::is_archive_marker(text))
                    });
                    match next_is_image
                        .then(|| super::super::image_catalog::trailing_marker(body))
                        .flatten()
                    {
                        Some(source) => {
                            text.push_str(&body[..body.len() - source.len() - 3]);
                            text.push_str("[#");
                            text.push_str(&images::image_id(&session.id, &msg.id, image_ordinal));
                            text.push(']');
                        }
                        None => text.push_str(body),
                    }
                }
                ContentBlock::ToolUse {
                    id, name, input, ..
                } => self.tool_use(id, name, input),
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    self.flush(msg, text, reasoning);
                    self.tool_result(msg, tool_use_id, content, *is_error);
                }
                ContentBlock::Reasoning { text: t } | ContentBlock::ReasoningTrace { text: t } => {
                    reasoning.push_str(&format_reasoning_markup(t));
                }
                ContentBlock::Image { .. } => image_ordinal += 1,
                ContentBlock::ProviderNative { provider, item } => {
                    if (!text.is_empty() || !reasoning.is_empty())
                        && jcode_message_types::provider_native::provider_native_display(
                            provider, item,
                        )
                        .is_some_and(|display| display.output.is_some())
                    {
                        self.flush(msg, text, reasoning);
                    }
                }
                _ => {}
            }
        }
        match &msg.attachment_data {
            Some(metadata) => self.user_row(msg, &metadata.display_content),
            None => self.flush(msg, text, reasoning),
        }
    }
}

#[cfg(test)]
#[path = "owner_prompts_tests.rs"]
mod tests;
