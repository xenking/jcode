use super::tui_bench_side_panel::{
    make_bench_file, make_bench_side_panel, make_side_panel_refresh_content,
};
use super::{Args, BenchMode, SidePanelSource, make_text};
use anyhow::{Context, Result};
use jcode::message::{ContentBlock, Role, ToolCall};
use jcode::prompt::ContextInfo;
use jcode::session::{Session, StoredDisplayRole};
use jcode::side_panel::{
    SidePanelPage, SidePanelPageFormat, SidePanelPageSource, SidePanelSnapshot,
};
use jcode::tui::{DisplayMessage, ProcessingStatus, TuiState, info_widget::InfoWidgetData};
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn is_edit_tool_name(name: &str) -> bool {
    matches!(
        name,
        "write"
            | "edit"
            | "multiedit"
            | "patch"
            | "apply_patch"
            | "Write"
            | "Edit"
            | "MultiEdit"
            | "Patch"
            | "ApplyPatch"
    )
}

pub(super) struct BenchState {
    messages: Vec<DisplayMessage>,
    messages_version: u64,
    streaming_text: String,
    input: String,
    cursor_pos: usize,
    queued_messages: Vec<String>,
    scroll_offset: usize,
    is_processing: bool,
    status: ProcessingStatus,
    diff_mode: jcode::config::DiffDisplayMode,
    queue_mode: bool,
    context_info: ContextInfo,
    info_widget: InfoWidgetData,
    provider_name: String,
    provider_model: String,
    started_at: Instant,
    diff_pane_scroll: usize,
    diff_pane_scroll_x: i32,
    diff_pane_focus: bool,
    side_panel: SidePanelSnapshot,
    bench_file_paths: Vec<PathBuf>,
    linked_refresh_path: Option<PathBuf>,
    linked_refresh_generation: usize,
    session_source: Option<String>,
    copy_selection_range: Option<jcode::tui::CopySelectionRange>,
    copy_selection_mode: bool,
}

impl BenchState {
    pub(super) fn from_args(args: &Args) -> Result<Self> {
        let mut state = if let Some(session) = args.session.as_deref() {
            BenchState::from_session(
                session,
                args.mode,
                args.side_panel_page.as_deref(),
                args.session_max_messages,
            )?
        } else {
            BenchState::new(
                args.turns,
                args.user_len,
                args.assistant_len,
                args.mode,
                args.side_panel_source,
                args.side_panel_mermaids,
            )?
        };
        if matches!(args.mode, BenchMode::FileDiff) {
            state.diff_mode = jcode::config::DiffDisplayMode::File;
        }

        Ok(state)
    }

    pub(super) fn session_source(&self) -> Option<&str> {
        self.session_source.as_deref()
    }

    pub(super) fn prepare_frame(
        &mut self,
        args: &Args,
        frame: usize,
        stream_text: &str,
    ) -> Result<()> {
        if args.scroll_cycle > 0 {
            self.scroll_offset = frame % args.scroll_cycle;
            if matches!(args.mode, BenchMode::FileDiff) {
                self.diff_pane_scroll = (frame * 3) % args.scroll_cycle.max(1);
            } else if matches!(args.mode, BenchMode::SidePanel) {
                self.diff_pane_scroll = (frame * 3) % args.scroll_cycle.max(1);
                self.diff_pane_scroll_x = if frame % 2 == 0 { 0 } else { 2 };
            }
        }
        if matches!(args.mode, BenchMode::SidePanel)
            && args.linked_refresh_every > 0
            && frame > 0
            && frame.is_multiple_of(args.linked_refresh_every)
        {
            self.simulate_linked_refresh()?;
        }
        if matches!(args.mode, BenchMode::Streaming) {
            let chunk_len = ((frame + 1) * args.stream_chunk).min(stream_text.len());
            self.streaming_text = stream_text[..chunk_len].to_string();
            self.is_processing = true;
            self.status = ProcessingStatus::Streaming;
        }
        if matches!(args.mode, BenchMode::CopySelection) {
            let start_line = self.scroll_offset;
            let visible_lines = args.height.saturating_sub(6).max(1) as usize;
            let end_line = start_line.saturating_add(visible_lines.saturating_sub(1));
            self.copy_selection_range = Some(jcode::tui::CopySelectionRange {
                start: jcode::tui::CopySelectionPoint {
                    pane: jcode::tui::CopySelectionPane::Chat,
                    abs_line: start_line,
                    column: 0,
                },
                end: jcode::tui::CopySelectionPoint {
                    pane: jcode::tui::CopySelectionPane::Chat,
                    abs_line: end_line,
                    column: usize::MAX / 4,
                },
            });
        }
        Ok(())
    }

    fn new(
        turns: usize,
        user_len: usize,
        assistant_len: usize,
        mode: BenchMode,
        side_panel_source: SidePanelSource,
        side_panel_mermaids: usize,
    ) -> Result<Self> {
        let mut messages = Vec::with_capacity(turns * 2);
        let mut bench_file_paths = Vec::new();
        let side_panel = if matches!(mode, BenchMode::SidePanel | BenchMode::MermaidUi) {
            make_bench_side_panel(
                assistant_len.max(240),
                side_panel_source,
                side_panel_mermaids,
                &mut bench_file_paths,
            )?
        } else {
            SidePanelSnapshot::default()
        };
        for idx in 0..turns {
            let user_text = make_text(user_len);
            messages.push(DisplayMessage::user(user_text));

            let mut assistant = String::new();
            assistant.push_str("### Update\n");
            assistant.push_str(&make_text(assistant_len));
            if idx % 4 == 0 {
                assistant.push_str("\n\n```rs\nfn bench() {\n    println!(\"hello\");\n}\n```\n");
            }
            if idx % 7 == 0 {
                assistant
                    .push_str("\n\n| col | val |\n| --- | --- |\n| a   | 1   |\n| b   | 2   |\n");
            }
            messages.push(DisplayMessage::assistant(assistant));

            if matches!(mode, BenchMode::FileDiff) {
                let file_path = make_bench_file(idx, assistant_len.max(240))?;
                let file_path_str = file_path.to_string_lossy().to_string();
                bench_file_paths.push(file_path.clone());
                let tool = ToolCall {
                    id: format!("bench_edit_{idx}"),
                    name: "edit".to_string(),
                    input: json!({
                        "file_path": file_path_str,
                        "old_string": format!("target line {}", idx),
                        "new_string": format!("target line {} updated", idx),
                    }),
                    intent: None,
                    thought_signature: None,
                };
                let tool_output = format!(
                    "{line}- target line {idx}\n{line}+ target line {idx} updated",
                    line = idx + 1,
                );
                messages.push(DisplayMessage::tool(tool_output, tool));
            }
        }

        let is_processing = matches!(mode, BenchMode::Streaming);
        let status = if is_processing {
            ProcessingStatus::Streaming
        } else {
            ProcessingStatus::Idle
        };

        Ok(Self {
            messages,
            messages_version: 1,
            streaming_text: String::new(),
            input: String::new(),
            cursor_pos: 0,
            queued_messages: Vec::new(),
            scroll_offset: 0,
            is_processing,
            status,
            diff_mode: jcode::config::DiffDisplayMode::Off,
            queue_mode: true,
            context_info: ContextInfo::default(),
            info_widget: InfoWidgetData::default(),
            provider_name: "bench".to_string(),
            provider_model: "gpt-5.2-codex".to_string(),
            started_at: Instant::now(),
            diff_pane_scroll: usize::MAX,
            diff_pane_scroll_x: 0,
            diff_pane_focus: matches!(mode, BenchMode::FileDiff | BenchMode::SidePanel),
            side_panel,
            bench_file_paths,
            linked_refresh_path: matches!(mode, BenchMode::SidePanel)
                .then(|| match side_panel_source {
                    SidePanelSource::LinkedFile => Some(
                        std::env::temp_dir()
                            .join("jcode_tui_bench")
                            .join("side_panel_linked.md"),
                    ),
                    SidePanelSource::Managed => None,
                })
                .flatten(),
            linked_refresh_generation: 0,
            session_source: None,
            copy_selection_range: None,
            copy_selection_mode: matches!(mode, BenchMode::CopySelection),
        })
    }

    fn from_session(
        id_or_path: &str,
        mode: BenchMode,
        focused_page_id: Option<&str>,
        max_messages: usize,
    ) -> Result<Self> {
        let session = jcode::replay::load_session(id_or_path)
            .with_context(|| format!("failed to load session '{}'", id_or_path))?;
        let mut side_panel =
            jcode::side_panel::snapshot_for_session(session.id()).unwrap_or_else(|error| {
                jcode::logging::warn(&format!(
                    "Cannot load benchmark side panel, replaying tool history: {error:#}"
                ));
                SidePanelSnapshot::default()
            });
        if side_panel.pages.is_empty() {
            side_panel = reconstruct_side_panel_snapshot_from_session(&session);
        }
        if matches!(mode, BenchMode::SidePanel) && side_panel.pages.is_empty() {
            anyhow::bail!(
                "session '{}' has no side-panel content in storage or recoverable tool history",
                session.id()
            );
        }

        if let Some(page_id) = focused_page_id {
            if side_panel.pages.iter().any(|page| page.id == page_id) {
                side_panel.focused_page_id = Some(page_id.to_string());
            } else {
                anyhow::bail!(
                    "side-panel page '{}' not found in session '{}'",
                    page_id,
                    session.id()
                );
            }
        } else if side_panel.focused_page_id.is_none() {
            side_panel.focused_page_id = side_panel.pages.first().map(|page| page.id.clone());
        }

        Ok(Self {
            messages: session_to_display_messages(&session, max_messages),
            messages_version: 1,
            streaming_text: String::new(),
            input: String::new(),
            cursor_pos: 0,
            queued_messages: Vec::new(),
            scroll_offset: 0,
            is_processing: matches!(mode, BenchMode::Streaming),
            status: if matches!(mode, BenchMode::Streaming) {
                ProcessingStatus::Streaming
            } else {
                ProcessingStatus::Idle
            },
            diff_mode: if matches!(mode, BenchMode::FileDiff) {
                jcode::config::DiffDisplayMode::File
            } else {
                jcode::config::DiffDisplayMode::Off
            },
            queue_mode: true,
            context_info: ContextInfo::default(),
            info_widget: InfoWidgetData::default(),
            provider_name: session
                .provider_key()
                .map_or_else(|| "session".to_string(), str::to_owned),
            provider_model: session
                .model()
                .map_or_else(|| "session-replay".to_string(), str::to_owned),
            started_at: Instant::now(),
            diff_pane_scroll: usize::MAX,
            diff_pane_scroll_x: 0,
            diff_pane_focus: matches!(mode, BenchMode::FileDiff | BenchMode::SidePanel),
            side_panel,
            bench_file_paths: Vec::new(),
            linked_refresh_path: None,
            linked_refresh_generation: 0,
            session_source: Some(session.id().to_string()),
            copy_selection_range: None,
            copy_selection_mode: matches!(mode, BenchMode::CopySelection),
        })
    }

    fn simulate_linked_refresh(&mut self) -> Result<()> {
        let Some(path) = self.linked_refresh_path.as_ref() else {
            return Ok(());
        };
        let Some(page) = self.side_panel.focused_page() else {
            return Ok(());
        };
        if page.source != SidePanelPageSource::LinkedFile {
            return Ok(());
        }

        self.linked_refresh_generation += 1;
        let content = make_side_panel_refresh_content(self.linked_refresh_generation);
        fs::write(path, &content).with_context(|| {
            format!(
                "failed to rewrite linked side-panel bench file {}",
                path.display()
            )
        })?;
        jcode::side_panel::refresh_linked_page_content(&mut self.side_panel, None);
        Ok(())
    }

    pub(super) fn prewarm_side_panel(&self, width: u16, height: u16) -> bool {
        jcode::tui::prewarm_focused_side_panel(
            &self.side_panel,
            width,
            height,
            40,
            jcode::tui::mermaid::protocol_type().is_some(),
            false,
        )
    }
}

impl Drop for BenchState {
    fn drop(&mut self) {
        for path in &self.bench_file_paths {
            if let Err(error) = fs::remove_file(path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                jcode::logging::warn(&format!("Could not remove benchmark fixture: {error}"));
            }
        }
    }
}

fn session_to_display_messages(session: &Session, max_messages: usize) -> Vec<DisplayMessage> {
    let start = session.message_count().saturating_sub(max_messages);
    let mut out = Vec::new();

    for message in session.iter_messages_from(start) {
        let text = stored_message_visible_text(message);
        if text.trim().is_empty() {
            continue;
        }
        out.push(match message.display_role {
            Some(StoredDisplayRole::AutomaticWake(kinds)) => {
                DisplayMessage::system(format!("{}\n\n{text}", kinds.label()))
            }
            Some(StoredDisplayRole::JarvisUser) => DisplayMessage::jarvis_user(text),
            Some(StoredDisplayRole::BackgroundTask) => DisplayMessage::background_task(text),
            Some(role) if role.is_context() => DisplayMessage::system(text),
            Some(_) => DisplayMessage::system(text),
            None => match message.role {
                Role::User => DisplayMessage::user(text),
                Role::Assistant => DisplayMessage::assistant(text),
            },
        });
    }

    if out.is_empty() {
        out.push(DisplayMessage::assistant(format!(
            "Loaded session {} for side-panel benchmarking.",
            session.id()
        )));
    }

    out
}

fn stored_message_visible_text(message: &jcode::session::StoredMessage) -> String {
    let mut parts = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text, .. } | ContentBlock::Reasoning { text } => {
                if !text.trim().is_empty() {
                    parts.push(text.trim().to_string());
                }
            }
            ContentBlock::ToolUse { name, input, .. } => {
                parts.push(format!("[tool:{} {}]", name, input));
            }
            ContentBlock::ToolResult { content, .. } => {
                if !content.trim().is_empty() {
                    parts.push(content.trim().to_string());
                }
            }
            ContentBlock::Image { media_type, .. } => parts.push(format!("[image:{media_type}]")),
            ContentBlock::Video { media_type, .. } => parts.push(format!("[video:{media_type}]")),
            ContentBlock::OpenAICompaction { .. }
            | ContentBlock::AnthropicThinking { .. }
            | ContentBlock::ReasoningTrace { .. }
            | ContentBlock::OpenAIReasoning { .. }
            | ContentBlock::ToolReference { .. }
            | ContentBlock::ProviderNative { .. }
            | ContentBlock::Unknown => {}
        }
    }
    parts.join("\n\n")
}

fn reconstruct_side_panel_snapshot_from_session(session: &Session) -> SidePanelSnapshot {
    use std::collections::HashMap;

    let mut pages: HashMap<String, SidePanelPage> = HashMap::new();
    let mut focused_page_id: Option<String> = None;
    let mut revision = 1u64;

    for message in session.iter_messages() {
        for block in &message.content {
            let ContentBlock::ToolUse { name, input, .. } = block else {
                continue;
            };
            if name != "side_panel" {
                continue;
            }

            let Some(action) = input.get("action").and_then(|value| value.as_str()) else {
                continue;
            };
            match action {
                "write" | "append" => {
                    let Some(page_id) = input.get("page_id").and_then(|value| value.as_str())
                    else {
                        continue;
                    };
                    let title = input
                        .get("title")
                        .and_then(|value| value.as_str())
                        .filter(|value| !value.trim().is_empty())
                        .unwrap_or(page_id)
                        .to_string();
                    let content = input
                        .get("content")
                        .and_then(|value| value.as_str())
                        .unwrap_or("");
                    let page = pages
                        .entry(page_id.to_string())
                        .or_insert_with(|| SidePanelPage {
                            id: page_id.to_string(),
                            title: title.clone(),
                            file_path: format!("session://{}/{}.md", session.id(), page_id),
                            format: SidePanelPageFormat::Markdown,
                            pdf_data: None,
                            source: SidePanelPageSource::Managed,
                            content: String::new(),
                            updated_at_ms: revision,
                        });
                    page.title = title;
                    if action == "append"
                        && !page.content.is_empty()
                        && !page.content.ends_with('\n')
                    {
                        page.content.push('\n');
                    }
                    if action == "append" {
                        page.content.push_str(content);
                    } else {
                        page.content = content.to_string();
                    }
                    page.updated_at_ms = revision;
                    if input
                        .get("focus")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(true)
                    {
                        focused_page_id = Some(page_id.to_string());
                    }
                    revision = revision.saturating_add(1);
                }
                "load" => {
                    let page_id = input
                        .get("page_id")
                        .and_then(|value| value.as_str())
                        .or_else(|| {
                            input
                                .get("file_path")
                                .and_then(|value| value.as_str())
                                .and_then(|path| {
                                    std::path::Path::new(path)
                                        .file_stem()
                                        .and_then(|stem| stem.to_str())
                                })
                        });
                    let Some(page_id) = page_id else {
                        continue;
                    };
                    let Some(file_path) = input.get("file_path").and_then(|value| value.as_str())
                    else {
                        continue;
                    };
                    let title = input
                        .get("title")
                        .and_then(|value| value.as_str())
                        .filter(|value| !value.trim().is_empty())
                        .unwrap_or(page_id)
                        .to_string();
                    let content = fs::read_to_string(file_path).unwrap_or_else(|error| {
                        jcode::logging::warn(&format!(
                            "Cannot replay linked side-panel content: {error}"
                        ));
                        String::new()
                    });
                    pages.insert(
                        page_id.to_string(),
                        SidePanelPage {
                            id: page_id.to_string(),
                            title,
                            file_path: file_path.to_string(),
                            format: SidePanelPageFormat::Markdown,
                            pdf_data: None,
                            source: SidePanelPageSource::LinkedFile,
                            content,
                            updated_at_ms: revision,
                        },
                    );
                    if input
                        .get("focus")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(true)
                    {
                        focused_page_id = Some(page_id.to_string());
                    }
                    revision = revision.saturating_add(1);
                }
                "focus" => {
                    if let Some(page_id) = input.get("page_id").and_then(|value| value.as_str()) {
                        focused_page_id = Some(page_id.to_string());
                    }
                }
                "delete" => {
                    if let Some(page_id) = input.get("page_id").and_then(|value| value.as_str()) {
                        pages.remove(page_id);
                        if focused_page_id.as_deref() == Some(page_id) {
                            focused_page_id = None;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut pages: Vec<SidePanelPage> = pages.into_values().collect();
    pages.sort_by(|a, b| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
    if focused_page_id.is_none() {
        focused_page_id = pages.first().map(|page| page.id.clone());
    }

    SidePanelSnapshot {
        focus_revision: 0,
        focused_page_id,
        pages,
    }
}

impl TuiState for BenchState {
    fn display_messages(&self) -> &[DisplayMessage] {
        &self.messages
    }

    fn display_user_message_count(&self) -> usize {
        self.messages
            .iter()
            .filter(|message| message.role == "user")
            .count()
    }

    fn has_display_edit_tool_messages(&self) -> bool {
        self.messages.iter().any(|message| {
            message
                .tool_data
                .as_ref()
                .map(|tool| is_edit_tool_name(&tool.name))
                .unwrap_or(false)
        })
    }

    fn side_pane_images(&self) -> Vec<jcode::session::RenderedImage> {
        Vec::new()
    }

    fn display_messages_version(&self) -> u64 {
        self.messages_version
    }

    fn streaming_text(&self) -> &str {
        &self.streaming_text
    }

    fn input(&self) -> &str {
        &self.input
    }

    fn cursor_pos(&self) -> usize {
        self.cursor_pos
    }

    fn is_processing(&self) -> bool {
        self.is_processing
    }

    fn queued_messages(&self) -> &[String] {
        &self.queued_messages
    }

    fn interleave_message(&self) -> Option<&str> {
        None
    }

    fn pending_soft_interrupts(&self) -> &[String] {
        &[]
    }

    fn scroll_offset(&self) -> usize {
        self.scroll_offset
    }

    fn auto_scroll_paused(&self) -> bool {
        false
    }

    fn provider_name(&self) -> String {
        self.provider_name.clone()
    }

    fn provider_model(&self) -> String {
        self.provider_model.clone()
    }

    fn upstream_provider(&self) -> Option<String> {
        None
    }

    fn connection_type(&self) -> Option<String> {
        None
    }

    fn status_detail(&self) -> Option<String> {
        None
    }

    fn mcp_servers(&self) -> Vec<(String, usize)> {
        Vec::new()
    }

    fn available_skills(&self) -> Vec<String> {
        Vec::new()
    }

    fn streaming_tokens(&self) -> (u64, u64) {
        (0, 0)
    }

    fn streaming_cache_tokens(&self) -> (Option<u64>, Option<u64>) {
        (None, None)
    }

    fn output_tps(&self) -> Option<f32> {
        None
    }

    fn streaming_tool_calls(&self) -> Vec<ToolCall> {
        Vec::new()
    }

    fn elapsed(&self) -> Option<Duration> {
        None
    }

    fn status(&self) -> ProcessingStatus {
        self.status.clone()
    }

    fn command_suggestions(&self) -> Vec<(String, &'static str)> {
        Vec::new()
    }

    fn active_skill(&self) -> Option<String> {
        None
    }

    fn subagent_status(&self) -> Option<String> {
        None
    }

    fn batch_progress(&self) -> Option<jcode::bus::BatchProgress> {
        None
    }

    fn time_since_activity(&self) -> Option<Duration> {
        None
    }

    fn total_session_tokens(&self) -> Option<(u64, u64)> {
        None
    }

    fn is_remote_mode(&self) -> bool {
        false
    }

    fn is_canary(&self) -> bool {
        false
    }

    fn is_replay(&self) -> bool {
        false
    }

    fn diff_mode(&self) -> jcode::config::DiffDisplayMode {
        self.diff_mode
    }

    fn current_session_id(&self) -> Option<String> {
        Some("bench".to_string())
    }

    fn session_display_name(&self) -> Option<String> {
        Some("bench".to_string())
    }

    fn server_display_name(&self) -> Option<String> {
        None
    }

    fn server_display_icon(&self) -> Option<String> {
        None
    }

    fn server_sessions(&self) -> Vec<String> {
        Vec::new()
    }

    fn connected_clients(&self) -> Option<usize> {
        None
    }

    fn status_notice(&self) -> Option<String> {
        None
    }

    fn remote_startup_phase_active(&self) -> bool {
        false
    }

    fn dictation_key_label(&self) -> Option<String> {
        None
    }

    fn animation_elapsed(&self) -> f32 {
        let elapsed = self.started_at.elapsed().as_secs_f32();
        if elapsed > 2.0 { 2.0 } else { elapsed }
    }

    fn rate_limit_remaining(&self) -> Option<Duration> {
        None
    }

    fn queue_mode(&self) -> bool {
        self.queue_mode
    }

    fn next_prompt_new_session_armed(&self) -> bool {
        false
    }

    fn has_stashed_input(&self) -> bool {
        false
    }

    fn context_info(&self) -> ContextInfo {
        self.context_info.clone()
    }

    fn context_limit(&self) -> Option<usize> {
        Some(jcode::provider::DEFAULT_CONTEXT_LIMIT)
    }

    fn client_update_available(&self) -> bool {
        false
    }

    fn server_update_available(&self) -> Option<bool> {
        None
    }

    fn info_widget_data(&self) -> InfoWidgetData {
        self.info_widget.clone()
    }

    fn update_cost(&mut self) {
        // Benchmark doesn't track cost
    }

    fn render_streaming_markdown(&self, width: usize) -> Vec<ratatui::text::Line<'static>> {
        // For benchmarks, just use the standard markdown renderer
        jcode::tui::markdown::render_markdown_with_width(&self.streaming_text, Some(width))
    }

    fn centered_mode(&self) -> bool {
        false
    }

    fn auth_status(&self) -> jcode::auth::AuthStatus {
        jcode::auth::AuthStatus::default()
    }

    fn diagram_mode(&self) -> jcode::config::DiagramDisplayMode {
        jcode::config::DiagramDisplayMode::Pinned
    }

    fn diagram_focus(&self) -> bool {
        false
    }

    fn diagram_index(&self) -> usize {
        0
    }

    fn diagram_scroll(&self) -> (i32, i32) {
        (0, 0)
    }

    fn diagram_pane_ratio(&self) -> u8 {
        40
    }

    fn diagram_pane_ratio_user_adjusted(&self) -> bool {
        false
    }

    fn diagram_pane_animating(&self) -> bool {
        false
    }

    fn diagram_pane_enabled(&self) -> bool {
        true
    }

    fn diagram_pane_position(&self) -> jcode::config::DiagramPanePosition {
        jcode::config::DiagramPanePosition::default()
    }

    fn diagram_zoom(&self) -> u8 {
        100
    }
    fn diff_pane_scroll(&self) -> usize {
        self.diff_pane_scroll
    }
    fn diff_pane_scroll_x(&self) -> i32 {
        self.diff_pane_scroll_x
    }
    fn side_panel_image_zoom_percent(&self) -> u8 {
        100
    }
    fn diff_pane_focus(&self) -> bool {
        self.diff_pane_focus
    }
    fn side_panel(&self) -> &jcode::side_panel::SidePanelSnapshot {
        &self.side_panel
    }
    fn pin_images(&self) -> bool {
        false
    }

    fn chat_native_scrollbar(&self) -> bool {
        jcode::config::config().display.native_scrollbars.chat
    }

    fn side_panel_native_scrollbar(&self) -> bool {
        jcode::config::config().display.native_scrollbars.side_panel
    }

    fn inline_interactive_state(&self) -> Option<&jcode::tui::InlineInteractiveState> {
        None
    }

    fn changelog_scroll(&self) -> Option<usize> {
        None
    }

    fn help_scroll(&self) -> Option<usize> {
        None
    }

    fn session_picker_overlay(
        &self,
    ) -> Option<&std::cell::RefCell<dyn jcode::tui::SessionPickerOverlay>> {
        None
    }

    fn login_picker_overlay(
        &self,
    ) -> Option<&std::cell::RefCell<jcode::tui::login_picker::LoginPicker>> {
        None
    }

    fn account_picker_overlay(
        &self,
    ) -> Option<&std::cell::RefCell<jcode::tui::account_picker::AccountPicker>> {
        None
    }

    fn usage_overlay(
        &self,
    ) -> Option<&std::cell::RefCell<jcode::tui::usage_overlay::UsageOverlay>> {
        None
    }

    fn working_dir(&self) -> Option<String> {
        None
    }

    fn now_millis(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn copy_badge_ui(&self) -> jcode::tui::CopyBadgeUiState {
        jcode::tui::CopyBadgeUiState::default()
    }

    fn copy_selection_mode(&self) -> bool {
        self.copy_selection_mode
    }

    fn copy_selection_range(&self) -> Option<jcode::tui::CopySelectionRange> {
        self.copy_selection_range
    }

    fn copy_selection_status(&self) -> Option<jcode::tui::CopySelectionStatus> {
        None
    }

    fn suggestion_prompts(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    fn cache_ttl_status(&self) -> Option<jcode::tui::CacheTtlInfo> {
        None
    }
}
