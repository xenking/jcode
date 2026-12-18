use jcode_message_types::ToolCall;
use jcode_session_types::{CodemodeSummary, MessageAuthor, RenderedMessage};

pub fn format_attachment_chips(
    mut content: String,
    attachments: &[jcode_session_types::StoredAttachment],
) -> String {
    for attachment in attachments {
        let label = match attachment {
            jcode_session_types::StoredAttachment::File { name, .. } => format!("[{name}]"),
            jcode_session_types::StoredAttachment::PastedText { text, anchor } => {
                if let Some(anchor) = anchor {
                    let marker = jcode_session_types::paste_marker(*anchor);
                    let label = jcode_session_types::paste_label(*anchor, text);
                    if content.contains(&marker) {
                        content = content.replacen(&marker, &label, 1);
                        continue;
                    }
                    label
                } else {
                    format!("[Pasted text, {} lines]", text.lines().count().max(1))
                }
            }
            jcode_session_types::StoredAttachment::Unknown => continue,
        };
        if !content.is_empty() {
            content.push('\n');
        }
        content.push_str(&label);
    }
    content
}
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// Collapse state for a completed-compaction divider, held in `title` so it
/// survives transcript rebuilds without a side table keyed by row index.
pub const COMPACTION_COLLAPSED_TITLE: &str = "compaction:collapsed";
/// Expanded state for a completed-compaction divider.
pub const COMPACTION_EXPANDED_TITLE: &str = "compaction:expanded";
/// Marks the transient divider shown while a compaction is running.
pub const COMPACTION_RUNNING_TITLE: &str = "compaction:running";

/// A message in the conversation for TUI display.
#[derive(Clone, Debug)]
pub struct DisplayMessage {
    pub role: String,
    pub content: String,
    pub tool_calls: Vec<String>,
    pub duration_secs: Option<f32>,
    pub title: Option<String>,
    /// Full tool call data for role="tool" messages.
    pub tool_data: Option<ToolCall>,
    /// Display-only receipt of the calls one codemode run dispatched.
    pub codemode: Option<Box<CodemodeSummary>>,
    /// The typed answer when this row is a completed `ask`.
    pub ask: Option<Box<jcode_session_types::AskRecord>>,
}

impl DisplayMessage {
    pub fn is_non_human_prompt(&self) -> bool {
        self.role == "non_human_prompt"
    }

    pub fn with_history_author(mut self, author: Option<&MessageAuthor>) -> Self {
        if self.role == "user"
            && matches!(
                author,
                Some(MessageAuthor::Agent { .. } | MessageAuthor::Automation { .. })
            )
        {
            self.role = "non_human_prompt".into();
        }
        if self.is_non_human_prompt() {
            self.title = Some("Context notification".into());
        }
        self
    }

    /// An ask result records a human decision, even though it is stored as a tool result.
    pub fn is_ask_decision(&self) -> bool {
        self.role == "tool"
            && self
                .tool_data
                .as_ref()
                .is_some_and(|tool| jcode_session_types::is_ask_tool(&tool.name))
    }

    /// The typed answer of a completed ask: the stored record, or one rebuilt
    /// from the prose of a session saved before records existed. `None` for an
    /// ask that has no answer (error, cancelled, still running).
    pub fn ask_record(&self) -> Option<jcode_session_types::AskRecord> {
        if !self.is_ask_decision() {
            return None;
        }
        jcode_session_types::AskRecord::resolve(self.ask.as_deref(), &self.content)
    }

    pub fn is_answered_ask(&self) -> bool {
        self.is_ask_decision()
            && (self.ask.is_some()
                || jcode_session_types::AskRecord::from_legacy(&self.content).is_some())
    }

    /// Create an error message.
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            role: "error".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: None,
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Create a system message.
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: None,
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Create a background task completion message (dedicated card display).
    pub fn background_task(content: impl Into<String>) -> Self {
        Self {
            role: "background_task".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: None,
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Create a display-only usage card. This is shown in the transcript UI but
    /// is not part of provider/model context.
    pub fn usage(content: impl Into<String>) -> Self {
        Self {
            role: "usage".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: Some("Usage".to_string()),
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Create a display-only overnight progress card. This is shown in the
    /// transcript UI but is not part of provider/model context.
    pub fn overnight(content: impl Into<String>) -> Self {
        Self {
            role: "overnight".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: Some("Overnight".to_string()),
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Create a display-only inline todo-list card. The content is either the
    /// legacy JSON array of todo items or an object containing `todos` and
    /// goal-level assessments in `goals`. Shown in the transcript UI but not
    /// part of provider/model context.
    pub fn todos(content: impl Into<String>) -> Self {
        Self {
            role: "todos".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: Some("Todos".to_string()),
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Create a completed-compaction divider row.
    ///
    /// `content` is the shared divider body (`label` + blank line + detail) the
    /// server also renders into stored history. The title carries the collapse
    /// state so a reload cannot lose it: `compaction:collapsed` by default.
    pub fn compaction(content: impl Into<String>) -> Self {
        Self {
            role: "compaction".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: Some(COMPACTION_COLLAPSED_TITLE.to_string()),
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Create the running divider shown while a compaction summarizes.
    pub fn compaction_running(content: impl Into<String>) -> Self {
        Self {
            role: "compaction".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: Some(COMPACTION_RUNNING_TITLE.to_string()),
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Whether this row is a compaction divider rather than a chat message.
    pub fn is_compaction(&self) -> bool {
        self.role == "compaction"
    }

    /// Whether the divider is expanded to show its detail.
    pub fn compaction_is_expanded(&self) -> bool {
        self.is_compaction() && self.title.as_deref() == Some(COMPACTION_EXPANDED_TITLE)
    }

    /// Whether this divider represents a compaction still in progress.
    pub fn compaction_is_running(&self) -> bool {
        self.is_compaction() && self.title.as_deref() == Some(COMPACTION_RUNNING_TITLE)
    }

    /// Flip a completion divider between collapsed and expanded.
    pub fn toggle_compaction_expanded(&mut self) -> bool {
        if !self.is_compaction() || self.compaction_is_running() {
            return false;
        }
        self.title = Some(
            if self.compaction_is_expanded() {
                COMPACTION_COLLAPSED_TITLE
            } else {
                COMPACTION_EXPANDED_TITLE
            }
            .to_string(),
        );
        true
    }

    /// Create a memory injection message (bordered box display).
    pub fn memory(title: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "memory".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: Some(title.into()),
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Create a swarm notification message (DM/channel/broadcast/shared context).
    pub fn swarm(title: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "swarm".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: Some(title.into()),
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Create a user message.
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: None,
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Create an assistant message.
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: None,
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Create an assistant message with duration.
    pub fn assistant_with_duration(content: impl Into<String>, duration_secs: f32) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: Some(duration_secs),
            title: None,
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Create a tool message.
    pub fn tool(content: impl Into<String>, tool_data: ToolCall) -> Self {
        Self {
            role: "tool".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: None,
            tool_data: Some(tool_data),
            codemode: None,
            ask: None,
        }
    }

    /// Create a tool transcript message when the caller only has rendered text.
    pub fn tool_text(content: impl Into<String>) -> Self {
        Self {
            role: "tool".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: None,
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Create a display-only metadata transcript message.
    pub fn meta(content: impl Into<String>) -> Self {
        Self {
            role: "meta".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: None,
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Create a display-only spacer used by the terminal-style clear (Ctrl+L):
    /// renders as `rows` blank lines so the prior transcript sits just above
    /// the viewport, exactly like a terminal's clear-with-scrollback. Not part
    /// of provider/model context.
    pub fn spacer(rows: usize) -> Self {
        Self {
            role: "spacer".to_string(),
            content: rows.to_string(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: None,
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Create a display-only collapsing reasoning trace ("current" mode). The
    /// content is sentinel-wrapped dim/italic markup; this message height-collapses
    /// toward a one-line summary and is excluded from provider/model context.
    pub fn reasoning(content: impl Into<String>) -> Self {
        Self {
            role: "reasoning".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: None,
            tool_data: None,
            codemode: None,
            ask: None,
        }
    }

    /// Convert the shared session renderer output into the TUI transcript model.
    pub fn from_rendered_message(item: RenderedMessage) -> Self {
        let duration_secs = (item.role == "tool")
            .then(|| {
                item.tool_duration_ms
                    .map(|ms| ms as f32 / 1000.0)
                    .or_else(|| Self::tool_duration_from_output(&item.content))
            })
            .flatten();
        // Stored compaction rows carry no title; the collapse state lives in the
        // title, so rehydrated dividers start collapsed like live ones.
        let title = (item.role == "compaction").then(|| COMPACTION_COLLAPSED_TITLE.to_string());
        let mut row = Self {
            role: item.role,
            content: format_attachment_chips(item.content, &item.attachments),
            tool_calls: item.tool_calls,
            duration_secs,
            title,
            tool_data: item.tool_data,
            codemode: item.codemode,
            ask: item.ask,
        }
        .with_history_author(item.author.as_ref());
        row.normalize_jarvis_role();
        row
    }

    /// Create a tool message with title.
    pub fn tool_with_title(
        content: impl Into<String>,
        tool_data: ToolCall,
        title: impl Into<String>,
    ) -> Self {
        Self {
            role: "tool".to_string(),
            content: content.into(),
            tool_calls: Vec::new(),
            duration_secs: None,
            title: Some(title.into()),
            tool_data: Some(tool_data),
            codemode: None,
            ask: None,
        }
    }

    /// Add tool calls to message (builder pattern).
    pub fn with_tool_calls(mut self, tool_calls: Vec<String>) -> Self {
        self.tool_calls = tool_calls;
        self
    }

    /// Add title to message (builder pattern).
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Read only the runner's leading timing header, not timing text in tool output.
    /// Some display paths prefix the header with `[tool_name]`.
    pub fn tool_duration_from_output(output: &str) -> Option<f32> {
        let mut prefix = output.trim_start();
        if !prefix.starts_with("[tool timing:") {
            let (label, rest) = prefix.strip_prefix('[')?.split_once(']')?;
            if label.is_empty() || label.chars().any(char::is_whitespace) {
                return None;
            }
            prefix = rest.trim_start();
        }
        let header = prefix.strip_prefix("[tool timing:")?.split_once(']')?.0;
        let value = header.split_once("duration=")?.1.trim();
        let seconds = if let Some(ms) = value.strip_suffix("ms") {
            parse_timing_number::<u64>(ms)? as f64 / 1000.0
        } else if let Some((minutes, seconds)) = value.split_once("m ") {
            parse_timing_number::<u64>(minutes)? as f64 * 60.0
                + parse_timing_number::<u64>(seconds.strip_suffix('s')?)? as f64
        } else if let Some(minutes) = value.strip_suffix('m') {
            parse_timing_number::<u64>(minutes)? as f64 * 60.0
        } else {
            parse_timing_number::<f64>(value.strip_suffix('s')?)?
        };
        (seconds.is_finite() && seconds >= 0.0 && seconds <= f32::MAX as f64)
            .then_some(seconds as f32)
    }

    pub fn stable_cache_hash(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.role.hash(&mut hasher);
        self.content.hash(&mut hasher);
        if self.role == "tool" {
            self.duration_secs.map(f32::to_bits).hash(&mut hasher);
        }
        self.tool_calls.hash(&mut hasher);
        self.title.hash(&mut hasher);
        if let Some(tool) = &self.tool_data {
            tool.id.hash(&mut hasher);
            tool.name.hash(&mut hasher);
            hash_json_value(&tool.input, &mut hasher);
        }
        if let Some(summary) = &self.codemode {
            format!("{summary:?}").hash(&mut hasher);
        }
        hasher.finish()
    }
}

pub fn display_messages_from_rendered_messages(
    messages: impl IntoIterator<Item = RenderedMessage>,
) -> Vec<DisplayMessage> {
    messages
        .into_iter()
        .map(DisplayMessage::from_rendered_message)
        .collect()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TranscriptPreviewLabels<'a> {
    pub user: &'a str,
    pub assistant: &'a str,
    pub system: &'a str,
    pub tool: &'a str,
    pub background_task: &'a str,
    pub meta: &'a str,
}

impl TranscriptPreviewLabels<'static> {
    pub const DESKTOP: Self = Self {
        user: "user",
        assistant: "asst",
        system: "sys",
        tool: "tool",
        background_task: "task",
        meta: "meta",
    };
}

impl<'a> TranscriptPreviewLabels<'a> {
    fn label_for_role(self, role: &str) -> Option<&'a str> {
        match role {
            "user" => Some(self.user),
            "assistant" => Some(self.assistant),
            "system" => Some(self.system),
            "tool" => Some(self.tool),
            "background_task" => Some(self.background_task),
            "meta" => Some(self.meta),
            _ => None,
        }
    }
}

pub fn transcript_preview_line(
    role: &str,
    content: &str,
    char_limit: usize,
    labels: TranscriptPreviewLabels<'_>,
) -> Option<String> {
    let role = labels.label_for_role(role)?;
    let text = normalize_transcript_preview_text(content);
    if text.is_empty() {
        None
    } else {
        Some(format!(
            "{role} {}",
            truncate_transcript_preview(&text, char_limit)
        ))
    }
}

pub fn transcript_preview_lines<'a>(
    messages: impl DoubleEndedIterator<Item = (&'a str, &'a str)>,
    limit: usize,
    char_limit: usize,
    labels: TranscriptPreviewLabels<'_>,
) -> Vec<String> {
    let mut previews = messages
        .rev()
        .filter_map(|(role, content)| transcript_preview_line(role, content, char_limit, labels))
        .take(limit)
        .collect::<Vec<_>>();
    previews.reverse();
    previews
}

pub fn latest_user_transcript_preview<'a>(
    messages: impl DoubleEndedIterator<Item = (&'a str, &'a str)>,
    char_limit: usize,
) -> Option<String> {
    messages.rev().find_map(|(role, content)| {
        (role == "user").then(|| {
            let text = normalize_transcript_preview_text(content);
            (!text.is_empty()).then(|| truncate_transcript_preview(&text, char_limit))
        })?
    })
}

pub fn normalize_transcript_preview_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn truncate_transcript_preview(text: &str, max_chars: usize) -> String {
    if text.chars().count() > max_chars {
        format!("{}…", text.chars().take(max_chars).collect::<String>())
    } else {
        text.to_string()
    }
}

fn hash_json_value(value: &Value, hasher: &mut DefaultHasher) {
    match value {
        Value::Null => 0u8.hash(hasher),
        Value::Bool(b) => {
            1u8.hash(hasher);
            b.hash(hasher);
        }
        Value::Number(n) => {
            2u8.hash(hasher);
            n.hash(hasher);
        }
        Value::String(s) => {
            3u8.hash(hasher);
            s.hash(hasher);
        }
        Value::Array(arr) => {
            4u8.hash(hasher);
            arr.len().hash(hasher);
            for item in arr {
                hash_json_value(item, hasher);
            }
        }
        Value::Object(map) => {
            5u8.hash(hasher);
            map.len().hash(hasher);
            for (k, v) in map {
                k.hash(hasher);
                hash_json_value(v, hasher);
            }
        }
    }
}

/// Reject malformed or partial timing fields without dropping their diagnostics.
fn parse_timing_number<T: std::str::FromStr>(value: &str) -> Option<T>
where
    T::Err: std::fmt::Display,
{
    match value.parse() {
        Ok(number) => Some(number),
        Err(error) => {
            jcode_logging::debug(&format!("Ignoring malformed tool timing number: {error}"));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message_with_input(input: Value) -> DisplayMessage {
        DisplayMessage {
            role: "tool".to_string(),
            content: "content".to_string(),
            tool_calls: vec!["read".to_string()],
            duration_secs: Some(1.0),
            title: Some("Read".to_string()),
            tool_data: Some(ToolCall {
                id: "call-1".to_string(),
                name: "read".to_string(),
                input,
                intent: None,
                thought_signature: None,
            }),
            codemode: None,
            ask: None,
        }
    }

    #[test]
    fn stable_cache_hash_includes_tool_input() {
        let first = message_with_input(json!({ "file_path": "a.rs" }));
        let second = message_with_input(json!({ "file_path": "b.rs" }));
        assert_ne!(first.stable_cache_hash(), second.stable_cache_hash());
    }

    #[test]
    fn stable_cache_hash_tracks_tool_duration_but_ignores_assistant_duration() {
        let mut first = message_with_input(json!({ "file_path": "a.rs" }));
        let mut second = first.clone();
        first.duration_secs = Some(1.0);
        second.duration_secs = Some(9.0);
        assert_ne!(first.stable_cache_hash(), second.stable_cache_hash());
        first.role = "assistant".into();
        second.role = "assistant".into();
        assert_eq!(first.stable_cache_hash(), second.stable_cache_hash());
    }

    #[test]
    fn tool_duration_headers_accept_runner_formats_only() {
        for (value, expected) in [
            ("0ms", 0.0),
            ("73ms", 0.073),
            ("2.4s", 2.4),
            ("1m", 60.0),
            ("1m 4s", 64.0),
        ] {
            let output = format!("[read] [tool timing: start=x finish=y duration={value}] body");
            assert_eq!(
                DisplayMessage::tool_duration_from_output(&output),
                Some(expected)
            );
        }
        for output in [
            "plain output",
            "body [tool timing: duration=2s]",
            "[tool timing: duration=NaNs]",
            "[tool timing: duration=-1s]",
            "[tool timing: duration=infs]",
            "[tool timing: duration=oops]",
        ] {
            assert_eq!(DisplayMessage::tool_duration_from_output(output), None);
        }
    }

    #[test]
    fn tool_duration_restored_metadata_wins_and_missing_stays_unknown() {
        let mut row = RenderedMessage {
            id: None,
            author: None,
            memory: None,
            codemode: None,
            ask: None,
            ask_receipt: false,
            attachments: Vec::new(),
            response_stats: None,
            timestamp_ms: None,
            tool_duration_ms: Some(1234),
            is_error: false,
            role: "tool".into(),
            content: "[tool timing: duration=2s] body".into(),
            tool_calls: vec![],
            tool_data: None,
            stored_index: None,
        };
        assert_eq!(
            DisplayMessage::from_rendered_message(row.clone()).duration_secs,
            Some(1.234)
        );
        row.tool_duration_ms = None;
        assert_eq!(
            DisplayMessage::from_rendered_message(row.clone()).duration_secs,
            Some(2.0)
        );
        row.content = "old result".into();
        assert_eq!(
            DisplayMessage::from_rendered_message(row.clone()).duration_secs,
            None
        );
        row.role = "assistant".into();
        row.tool_duration_ms = Some(1234);
        assert_eq!(
            DisplayMessage::from_rendered_message(row).duration_secs,
            None
        );
    }

    #[test]
    fn rendered_attachments_are_collapsed_in_transcript() {
        let rendered = RenderedMessage {
            id: None,
            author: None,
            memory: None,
            codemode: None,
            ask: None,
            ask_receipt: false,
            attachments: vec![
                jcode_session_types::StoredAttachment::File {
                    name: "main.rs".into(),
                    mime: "text/plain".into(),
                    size: 3,
                    path: None,
                },
                jcode_session_types::StoredAttachment::PastedText {
                    text: "one\ntwo\nthree".into(),
                    anchor: None,
                },
            ],
            response_stats: None,
            timestamp_ms: None,
            tool_duration_ms: None,
            is_error: false,
            role: "user".into(),
            content: "Review".into(),
            tool_calls: vec![],
            tool_data: None,
            stored_index: None,
        };
        let display = DisplayMessage::from_rendered_message(rendered);
        assert!(display.content.contains("main.rs"));
        assert!(display.content.contains("Pasted text, 3 lines"));
        assert!(!display.content.contains("one\ntwo\nthree"));
    }

    #[test]
    fn positioned_paste_chips_follow_transcript_order() {
        let attachments = [
            jcode_session_types::StoredAttachment::PastedText {
                text: "# Example\nsecond\nthird".into(),
                anchor: Some(2),
            },
            jcode_session_types::StoredAttachment::PastedText {
                text: "one\ntwo".into(),
                anchor: Some(1),
            },
        ];
        assert_eq!(
            format_attachment_chips(
                "before [#paste 1] middle [#paste 2] after".into(),
                &attachments
            ),
            "before [Paste #1, 2 lines] middle [Paste #2, 3 lines] after"
        );
    }

    #[test]
    fn rendered_messages_convert_to_display_messages() {
        let rendered = RenderedMessage {
            id: None,
            author: None,
            memory: None,
            codemode: None,
            ask: None,
            ask_receipt: false,
            attachments: Vec::new(),
            response_stats: None,
            timestamp_ms: None,
            tool_duration_ms: None,
            is_error: false,
            role: "assistant".to_string(),
            content: "done".to_string(),
            tool_calls: vec!["read".to_string()],
            tool_data: None,
            stored_index: None,
        };

        let display = DisplayMessage::from_rendered_message(rendered);
        assert_eq!(display.role, "assistant");
        assert_eq!(display.content, "done");
        assert_eq!(display.tool_calls, ["read"]);
        assert!(display.tool_data.is_none());
    }

    #[test]
    fn transcript_preview_lines_share_desktop_labeling() {
        let messages = [
            ("user", " hello\nworld "),
            ("assistant", "this answer is long"),
            ("tool", "ignored when outside the tail"),
        ];

        assert_eq!(
            transcript_preview_lines(
                messages.iter().copied(),
                2,
                11,
                TranscriptPreviewLabels::DESKTOP
            ),
            vec![
                "asst this answer…".to_string(),
                "tool ignored whe…".to_string()
            ]
        );
        assert_eq!(
            latest_user_transcript_preview(messages.iter().copied(), 20),
            Some("hello world".to_string())
        );
    }
}
