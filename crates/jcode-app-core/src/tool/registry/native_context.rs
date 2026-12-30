use super::{CompactionManager, Registry, Tool, ToolContext, ToolExecutionMode, ToolOutput};
use super::{codemode_ledger, creation_allows, remote_exec, result_artifact, sdk};
use crate::message::TokenFamily;
use jcode_message_types::token_estimate::estimate_text;
use serde_json::Value;
use std::{borrow::Cow, sync::Arc};

#[path = "native_context/binding.rs"]
mod binding;
#[path = "native_context/selection.rs"]
mod selection;
pub(super) use binding::Reader;

const MAX_DIGEST_TOKENS: usize = 1000;
const MIN_ORIGINAL_TOKENS: usize = 750;
const MIN_SAVED_TOKENS: usize = 128;

impl Registry {
    // A matching name alone can refer to a replacement or a hosted history.
    // Keep a weak identity for the original session-specific transcript tool.
    fn native_readers_match(
        &self,
        tools: &std::collections::HashMap<String, Arc<dyn Tool>>,
    ) -> bool {
        !tools.contains_key("context")
            && tools
                .get("read_result")
                .is_some_and(|tool| Arc::ptr_eq(tool, &result_artifact::READER))
            && self
                .native_transcript
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
                .is_some_and(|reader| {
                    tools
                        .get("conversation_search")
                        .is_some_and(|tool| Arc::ptr_eq(tool, &reader))
                })
    }

    pub(crate) fn try_native_readers(&self) -> Option<bool> {
        let Ok(tools) = self.tools.try_read() else {
            return None; // Concurrent mutation, so a binding cannot be issued.
        };
        Some(self.native_readers_match(&tools))
    }

    pub(crate) async fn bind_context_call(&mut self, tool: Arc<dyn Tool>) {
        let mut local = self.tools.read().await.clone();
        if self.native_readers_match(&local) {
            local.insert(tool.name().to_owned(), tool);
            self.tools = Arc::new(tokio::sync::RwLock::new(local));
        }
    }

    #[cfg(test)]
    pub(crate) async fn native_context_test_registry() -> Self {
        Self::new(Arc::new(super::tests::MockProvider)).await
    }

    #[doc(hidden)]
    pub fn bind_native_context_reader(&mut self, manager: &CompactionManager) {
        self.native_context_reader = manager
            .effective_config()
            .native_context
            .digest()
            .then(|| manager.token_family().into());
    }

    pub(super) async fn digest_native_context_result(
        &self,
        name: &str,
        input: &Value,
        ctx: &ToolContext,
        output: &mut ToolOutput,
    ) -> Option<binding::Unselected> {
        let reader = self.native_context_reader.as_ref()?;
        if !matches!(name, "bash" | "bg" | "agentgrep" | "batch" | "codemode")
            || output.output.len() < 1024
        {
            return None;
        }
        let skipped = |reason, raw: Option<&str>, pending: Option<&binding::Pending>| {
            binding::Unselected::new(reader, ctx, reason, raw, pending)
        };
        let session = ctx.session_id.as_str();
        if ctx.execution_mode != ToolExecutionMode::AgentTurn
            || ctx.root_invocation_id() != ctx.tool_call_id
            || ctx
                .graceful_shutdown_signal
                .as_ref()
                .is_some_and(|signal| signal.is_set())
            || matches!(name, "batch" | "codemode")
                && sdk::config(session).is_some_and(|config| !config.custom.is_empty())
            || !self.native_context_reader_available(session).await
        {
            return skipped("reader_or_scope", None, None);
        }

        let family = reader.family;
        let max_bytes = self.max_tool_output_bytes(false).await;
        let Some(mut digest) = Digest::from_output(name, input, output, family, max_bytes) else {
            return skipped("stock_guard", Some(&output.output), None);
        };
        let mut selection = None;
        if let Some(binding) = reader.ranking.as_deref() {
            if !binding.current(ctx) {
                return skipped("scope_changed", None, None);
            }
            let pending = binding
                .select(name, input, output, &mut digest, family, max_bytes)
                .await;
            if !self.native_context_reader_available(session).await || !binding.current(ctx) {
                return skipped("scope_changed", None, Some(&pending));
            }
            selection = Some((binding, pending));
        }
        let ranked = selection.is_some();
        let original = Arc::new(std::mem::take(&mut output.output));
        let source = Arc::clone(&original);
        let session = ctx.session_id.clone();
        let published = tokio::task::spawn_blocking(move || {
            let handle = result_artifact::save_native_context_original(&session, &source)?;
            if ranked {
                let verified = crate::session::verified_context_original(
                    &session,
                    &handle,
                    result_artifact::NATIVE_CONTEXT_MAX_BYTES,
                )?;
                anyhow::ensure!(
                    verified == *source,
                    "context receipt does not match original"
                );
            }
            anyhow::Ok(handle)
        })
        .await;
        if let Ok(Ok(handle)) = published
            && self.native_context_reader_available(&ctx.session_id).await
            && selection
                .as_ref()
                .is_none_or(|(binding, _)| binding.current(ctx))
        {
            output.output = digest.render(original.len(), &handle);
            output.structured = None;
            codemode_ledger::clear_report_boundary(&mut output.metadata);
            if let Some((binding, pending)) = selection {
                binding.publish(ctx, pending, &original, &output.output, max_bytes);
            }
        } else {
            crate::logging::debug("Could not publish a readable native context receipt");
            output.output = Arc::unwrap_or_clone(original);
            return skipped(
                "receipt_unavailable",
                None,
                selection.as_ref().map(|(_, result)| result),
            );
        }
        None
    }

    async fn native_context_reader_available(&self, session: &str) -> bool {
        const READER: &str = "read_result";
        !sdk::custom(session, READER)
            && creation_allows(session, READER)
            && self.check_turn_scope(READER).is_ok()
            && self.check_builtin_policy(session, READER).is_ok()
            && remote_exec::sandbox::check(session, READER).is_ok()
            && !remote_exec::routes(READER, session)
            && self
                .tools
                .read()
                .await
                .get(READER)
                .is_some_and(|tool| Arc::ptr_eq(tool, &result_artifact::READER))
    }
}

struct Digest {
    body: String,
}

impl Digest {
    fn render(&self, bytes: usize, handle: &str) -> String {
        format!(
            "Context digest ({bytes} bytes): {handle}. Use read_result.\n{}",
            self.body
        )
    }

    fn from_output(
        name: &str,
        input: &Value,
        output: &ToolOutput,
        family: TokenFamily,
        max_bytes: usize,
    ) -> Option<Self> {
        let original = output.output.as_str();
        if !(1024..=result_artifact::NATIVE_CONTEXT_MAX_BYTES).contains(&original.len())
            || !output.images.is_empty()
            || output.metadata.as_ref().is_some_and(|meta| {
                meta.get("result_artifact").is_some()
                    || [
                        "background",
                        "timeout_promoted",
                        "interrupted",
                        "timed_out",
                        "outcome_unknown",
                        "truncated",
                    ]
                    .iter()
                    .any(|key| meta[*key].as_bool() == Some(true))
            })
        {
            return None;
        }
        let original_tokens = estimate_text(family, original);
        if original_tokens < MIN_ORIGINAL_TOKENS {
            return None;
        }
        let text = if original.contains(|c| matches!(c, '\x1b' | '\u{0080}'..='\u{009f}')) {
            Cow::Owned(crate::message::strip_ansi_escape_sequences(original))
        } else {
            Cow::Borrowed(original)
        };
        if !safe_text(&text) {
            return None;
        }

        let duplicate = output.structured.as_ref().is_some_and(|structured| {
            structured.as_str() == Some(original)
                || serde_json::from_str::<Value>(original).is_ok_and(|parsed| &parsed == structured)
        });
        if output.structured.is_some() && !duplicate {
            return None;
        }
        let body = match name {
            "bash" => {
                let metadata = output.metadata.as_ref();
                let exit = match metadata.and_then(|meta| meta.get("exit_code")) {
                    Some(code) => {
                        let exit = code.as_i64()?;
                        if matches!(exit, 124 | 130 | 137 | 143) {
                            return None;
                        }
                        Some(exit)
                    }
                    None => None,
                };
                let command = input.get("command").and_then(Value::as_str).unwrap_or("");
                let trusted_build = simple_command(command, &["cargo", "justrust"]);
                if let Some(search) = ShellSearch::from_command(command) {
                    search.digest(&text, exit)?
                } else {
                    let diagnostic = diagnostics(&text, trusted_build)?;
                    match exit {
                        Some(exit) => {
                            let reported = format!("Exit code: {exit}");
                            if diagnostic.lines().any(|line| line == reported) {
                                diagnostic
                            } else {
                                format!("Shell exit code: {exit}\n{diagnostic}")
                            }
                        }
                        None => diagnostic,
                    }
                }
            }
            "bg" => background(input, output, &text)?,
            "agentgrep" => agentgrep(input, output, &text)?,
            "batch" => batch(input, output, &text)?,
            "codemode" => codemode(output, &text, original)?,
            _ => return None,
        };
        let digest = Self { body };
        digest
            .fits(original, original_tokens, family, max_bytes)
            .then_some(digest)
    }

    fn fits(
        &self,
        original: &str,
        original_tokens: usize,
        family: TokenFamily,
        max_bytes: usize,
    ) -> bool {
        let sample = self.render(original.len(), result_artifact::SAMPLE_HANDLE);
        let tokens = estimate_text(family, &sample);
        if sample.len() > max_bytes
            || tokens > MAX_DIGEST_TOKENS
            || tokens + MIN_SAVED_TOKENS > original_tokens
        {
            return false;
        }
        original.len() <= max_bytes
            || result_artifact::plain_preview_is_larger(original, max_bytes, family, tokens)
    }
}

fn safe_text(text: &str) -> bool {
    !text.match_indices("result:").any(|(offset, handle)| {
        text[offset + handle.len()..]
            .as_bytes()
            .get(..64)
            .is_some_and(|digest| digest.iter().all(u8::is_ascii_hexdigit))
    }) && !text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
        && !text.lines().any(|line| {
            let trimmed = line.trim();
            line.trim_end_matches('\r').contains('\r')
                || trimmed.starts_with("Result stored (")
                || trimmed.starts_with("Context digest ")
                || trimmed.contains("read_result result:")
                || trimmed.starts_with("[pre_tool context]")
                || trimmed.starts_with("[post_tool_feedback]")
                || trimmed.starts_with("diff --git ")
                || trimmed.starts_with("@@ ")
                || trimmed.starts_with("*** Begin Patch")
                || trimmed.starts_with("+++ ")
                || trimmed.contains("tool outcome unknown:")
                || trimmed.starts_with("Command interrupted by user")
                || trimmed.starts_with("Command terminated without an exit code.")
                || trimmed.starts_with("Bash timed out after ")
                || trimmed.starts_with("Could not confirm Bash termination")
                || trimmed.starts_with("Command continued in background")
                || trimmed.starts_with("Partial output:")
                || trimmed.contains("(Output truncated.")
                || trimmed.contains("(output truncated)")
                || trimmed.contains("console output exceeded")
        })
}

fn simple_command(command: &str, tools: &[&str]) -> bool {
    let command = command.trim();
    !command.contains(['\n', '\r', '|', '&', ';', '>', '<', '`', '$'])
        && tools.iter().any(|tool| {
            command
                .strip_prefix(tool)
                .is_some_and(|args| args.starts_with(char::is_whitespace))
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RoutineLine {
    Build,
    PassingTest,
}

fn routine_line(line: &str) -> Option<RoutineLine> {
    let text = line.trim();
    if line.len() > 512 {
        return None;
    }
    for stage in [
        "Compiling ",
        "Checking ",
        "Fresh ",
        "Documenting ",
        "Downloaded ",
    ] {
        if let Some(rest) = text.strip_prefix(stage)
            && let Some((name, version)) = rest.split_once(" v")
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            && version.starts_with(|c: char| c.is_ascii_digit())
        {
            return Some(RoutineLine::Build);
        }
    }
    if let Some(test) = text
        .strip_prefix("test ")
        .and_then(|text| text.strip_suffix(" ... ok"))
        && !test.is_empty()
        && !test.contains(char::is_whitespace)
    {
        return Some(RoutineLine::PassingTest);
    }
    None
}

fn diagnostics(text: &str, trusted_build: bool) -> Option<String> {
    let mut kept = String::new();
    let mut builds = 0;
    let mut passed = 0;
    let mut completion = false;
    for line in text.lines() {
        match routine_line(line) {
            Some(RoutineLine::Build) => builds += 1,
            Some(RoutineLine::PassingTest) => passed += 1,
            None => {
                let stripped = line.trim();
                completion |= stripped.starts_with("error: could not compile ")
                    || stripped.starts_with("test result: ")
                    || stripped.starts_with("Finished ") && stripped.contains(" in ");
                if kept.len() + line.len() > 8 * 1024 {
                    return None;
                }
                kept.push_str(line);
                kept.push('\n');
            }
        }
    }
    if builds + passed < 12 || (!trusted_build && !completion) {
        return None;
    }
    let mut digest = String::new();
    if builds > 0 {
        digest.push_str(&format!("{builds} routine build progress lines omitted.\n"));
    }
    if passed > 0 {
        digest.push_str(&format!("{passed} passing test lines omitted.\n"));
    }
    digest.push_str(kept.trim_matches('\n'));
    Some(digest)
}

enum ShellSearch {
    Matches,
    Paths,
}

impl ShellSearch {
    fn from_command(command: &str) -> Option<Self> {
        let command = command.trim();
        if command == "git ls-files" {
            return Some(Self::Paths);
        }
        if !simple_command(command, &["rg", "grep", "git grep", "git ls-files"]) {
            return None;
        }

        let words = jcode_command_risk::tokenize(command);
        if words
            .iter()
            .any(|word| word.is_operator || word.is_redirect_target)
        {
            return None;
        }
        if command.starts_with("git ls-files") {
            let options = words.iter().skip(2).take_while(|word| word.text != "--");
            return options
                .filter(|word| word.is_flag())
                .all(|word| {
                    matches!(
                        word.text.as_str(),
                        "-c" | "-o"
                            | "--cached"
                            | "--others"
                            | "--exclude-standard"
                            | "--full-name"
                            | "--directory"
                            | "--no-empty-directory"
                            | "--deduplicate"
                    )
                })
                .then_some(Self::Paths);
        }
        if words.first()?.text == "rg" {
            if words.iter().skip(1).any(|word| {
                word.text.starts_with("--pre")
                    || matches!(word.text.as_str(), "-z" | "--search-zip")
            }) {
                return None;
            }
            if words
                .iter()
                .skip(1)
                .take_while(|word| word.is_flag() && word.text != "--")
                .any(|word| word.text == "--files")
            {
                return Some(Self::Paths);
            }
        }
        Some(Self::Matches)
    }

    fn digest(self, text: &str, exit: Option<i64>) -> Option<String> {
        const HINT: &str = "Tip: use `agentgrep` for code search (regex, glob, paths_only).";
        let text = text.trim_end_matches(['\r', '\n']);
        let (text, hint) = text
            .strip_suffix(HINT)
            .and_then(|text| text.strip_suffix("\n\n"))
            .map_or((text, false), |text| (text, true));
        let (text, exit) = if let Some((rows, trailer)) = text.rsplit_once("\n\nExit code: ") {
            let Ok(code) = trailer.parse::<i64>() else {
                return None;
            };
            if code == 0 || trailer != code.to_string() || exit.is_some_and(|known| known != code) {
                return None;
            }
            (rows, Some(code))
        } else {
            (text, exit)
        };
        if exit.is_some_and(|code| matches!(code, 124 | 130 | 137 | 143))
            || matches!(self, Self::Paths) && exit.is_some_and(|code| code != 0)
        {
            return None;
        }

        let mut rows = text.trim_end_matches(['\r', '\n']).lines().peekable();
        let numbered = matches!(self, Self::Matches) && numbered_match(rows.peek()?).is_some();
        let mut count = 0;
        let mut paths = Vec::new();
        let mut examples = Vec::new();
        for row in rows {
            let path = match self {
                Self::Paths if plain_path(row) => None,
                Self::Paths => return None,
                Self::Matches if numbered => {
                    numbered_match(row)?;
                    None
                }
                Self::Matches => {
                    let (path, rest) = row.split_once(':')?;
                    if !plain_path(path) {
                        return None;
                    }
                    numbered_match(rest)?;
                    Some(path)
                }
            };
            count += 1;
            if examples.len() < 8 && row.len() <= 512 && path.is_none_or(|p| !paths.contains(&p)) {
                if let Some(path) = path {
                    paths.push(path);
                }
                examples.push(row);
            }
        }
        if count < 12 || examples.is_empty() {
            return None;
        }

        let mut digest = String::new();
        if let Some(exit) = exit {
            digest.push_str(&format!("Shell exit code: {exit}\n"));
        }
        let label = match self {
            Self::Matches => "matching lines",
            Self::Paths => "paths",
        };
        digest.push_str(&format!(
            "{count} {label} in this output. Showing {} exact lines.\n",
            examples.len()
        ));
        if matches!(self, Self::Matches) {
            digest.push_str("Search coverage may be incomplete.\n");
        }
        if numbered {
            digest.push_str(
                "The output omitted filenames. See the search command for the input paths.\n",
            );
        }
        digest.push_str(&examples.join("\n"));
        if hint {
            digest.push('\n');
            digest.push_str(HINT);
        }
        Some(digest)
    }
}

fn plain_path(path: &str) -> bool {
    !path.is_empty()
        && path.chars().all(|c| {
            c.is_alphanumeric() || matches!(c, '/' | '\\' | '.' | '_' | '-' | '+' | '@' | '~')
        })
}

fn numbered_match(row: &str) -> Option<()> {
    let (number, content) = row.split_once(':')?;
    if !decimal(number)
        || decimal(content)
        || content
            .split_once(':')
            .is_some_and(|(column, _)| decimal(column))
    {
        return None;
    }
    Some(())
}

fn decimal(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn agentgrep(input: &Value, output: &ToolOutput, text: &str) -> Option<String> {
    let mode = input.get("mode").and_then(Value::as_str).unwrap_or("grep");
    if !matches!(
        (mode, output.title.as_deref()),
        ("grep", Some("agentgrep grep")) | ("find", Some("agentgrep find"))
    ) || text.contains("[edit anchor ")
    {
        return None;
    }
    let paths_only = input.get("paths_only").and_then(Value::as_bool) == Some(true);
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.len() < 12 {
        return None;
    }
    if paths_only
        && lines
            .iter()
            .all(|line| !line.starts_with(char::is_whitespace) && line.len() <= 512)
    {
        return Some(format!(
            "{} paths in this output. Showing 8.\n{}",
            lines.len(),
            lines[..8].join("\n")
        ));
    }
    if !lines
        .iter()
        .take(8)
        .any(|line| line.trim_start().starts_with("query:"))
    {
        return None;
    }
    if mode == "grep" {
        let mut rows = 0;
        let mut shown = 0;
        let mut file = None;
        let mut examples = String::new();
        for &line in lines.iter().skip(2) {
            if !line.starts_with(char::is_whitespace) {
                file = Some(line);
            }
            let Some(rest) = line.trim_start().strip_prefix("- @ ") else {
                continue;
            };
            if !rest
                .split_whitespace()
                .next()
                .is_some_and(|n| n.bytes().all(|c| c.is_ascii_digit()))
            {
                continue;
            }
            rows += 1;
            if shown < 6
                && line.len() <= 512
                && let Some(path) = file.take()
            {
                examples.push_str(path);
                examples.push('\n');
                examples.push_str(line);
                examples.push('\n');
                shown += 1;
            }
        }
        if rows < 8 || shown == 0 || !lines[1].starts_with("matches: ") {
            return None;
        }
        return Some(format!(
            "{}\n{}\n{rows} rendered match lines in the original. Showing {shown} examples. Search coverage may be incomplete.\n{examples}",
            lines[0], lines[1]
        ));
    }
    let split = 12.min(lines.len() - 2);
    Some(format!(
        "{}\n{} other output lines omitted. Search coverage may be incomplete.\n{}",
        lines[..split].join("\n"),
        lines.len() - split - 2,
        lines[lines.len() - 2..].join("\n")
    ))
}

fn background(input: &Value, output: &ToolOutput, text: &str) -> Option<String> {
    let action = input.get("action")?.as_str()?;
    let metadata = output.metadata.as_ref()?;
    if action == "list" {
        return background_list(metadata, text);
    }
    let task = metadata.get("task")?;
    if !matches!(task.get("status")?.as_str(), Some("completed" | "failed"))
        || task.get("tool_name")?.as_str()? != "bash"
        || task.get("outcome_unknown")?.as_bool()?
    {
        return None;
    }
    let exit = task.get("exit_code")?.as_i64()?;
    if matches!(exit, 124 | 130 | 137 | 143) {
        return None;
    }
    let digest = match action {
        "output" if metadata.get("truncated")?.as_bool() == Some(false) => {
            diagnostics(text, false)?
        }
        "wait"
            if matches!(
                metadata.get("wait_reason")?.as_str(),
                Some("finished" | "already_finished")
            ) && metadata.pointer("/output_preview/truncated")?.as_bool() == Some(false) =>
        {
            let (header, body) = text.split_once("\nOutput preview:\n```text\n")?;
            let preview = body.strip_suffix("```\n")?;
            format!(
                "{header}\nOutput preview:\n{}",
                diagnostics(preview, false)?
            )
        }
        _ => return None,
    };
    Some(format!("Exit code: {exit}\n{digest}"))
}

fn background_list(metadata: &Value, text: &str) -> Option<String> {
    let tasks = metadata.get("tasks")?.as_array()?;
    let total = tasks.len();
    if total < 12
        || metadata.get("count")?.as_u64()? != total as u64
        || tasks.iter().any(|task| {
            !matches!(
                task.get("status").and_then(Value::as_str),
                Some("running" | "completed" | "failed" | "superseded" | "interrupted")
            ) || task.get("outcome_unknown").and_then(Value::as_bool) != Some(false)
        })
    {
        return None;
    }
    let mut lines = text.lines();
    let header = lines.next()?;
    if !header.starts_with("Background Tasks (") || lines.next()? != "" {
        return None;
    }
    let columns = lines.next()?;
    let separator = lines.next()?;
    let entries: Vec<_> = lines.by_ref().take(total).collect();
    if !columns.starts_with("TASK_ID")
        || !separator.bytes().all(|byte| byte == b'-')
        || entries.len() != total
    {
        return None;
    }
    let mut kept = Vec::new();
    for (row, task) in entries.into_iter().zip(tasks) {
        let id = task.get("task_id")?.as_str()?;
        if row.split_whitespace().next() != Some(id) {
            return None;
        }
        if kept.len() < 6 || task.get("status")?.as_str() == Some("running") {
            kept.push(row);
        }
    }
    let mut digest = format!(
        "{total} background tasks. Showing {} entries, including every running task.\n{header}\n{columns}\n{}",
        kept.len(),
        kept.join("\n")
    );
    for line in lines {
        digest.push('\n');
        digest.push_str(line);
    }
    Some(digest)
}

fn batch(input: &Value, output: &ToolOutput, text: &str) -> Option<String> {
    let calls = input.get("tool_calls")?.as_array()?;
    let ledger = codemode_ledger::output_summary("batch", output)?;
    if calls.is_empty()
        || ledger.status != jcode_session_types::CodemodeStatus::Success
        || !calls.iter().all(|call| {
            call.get("tool")
                .and_then(Value::as_str)
                .map(jcode_tool_types::resolve_tool_name)
                == Some("bash")
        })
    {
        return None;
    }
    let (body, footer) = text.rsplit_once("\n\nCompleted: ")?;
    if footer != format!("{} succeeded, 0 failed", calls.len()) {
        return None;
    }
    let mut summarized = false;
    let mut digest = String::new();
    let mut rest = body;
    for index in 1..=calls.len() {
        let header = format!("--- [{index}] bash ---\n");
        rest = rest.strip_prefix(&header)?;
        let next = format!("\n\n--- [{}] bash ---\n", index + 1);
        let split = if index == calls.len() {
            rest.len()
        } else {
            rest.find(&next)?
        };
        let section = &rest[..split];
        let summary = diagnostics(section, false);
        summarized |= summary.is_some();
        digest.push_str(&header);
        digest.push_str(summary.as_deref().unwrap_or(section));
        digest.push_str("\n\n");
        rest = rest.get(split + 2..).unwrap_or("");
    }
    digest.push_str("Completed: ");
    digest.push_str(footer);
    summarized.then_some(digest)
}

fn codemode(output: &ToolOutput, text: &str, original: &str) -> Option<String> {
    let summary = codemode_ledger::output_summary("codemode", output)?;
    if summary.status != jcode_session_types::CodemodeStatus::Success
        || summary.calls.iter().any(|call| {
            matches!(
                call.status,
                jcode_session_types::CodemodeCallStatus::Interrupted
                    | jcode_session_types::CodemodeCallStatus::Running
            )
        })
    {
        return None;
    }
    let boundary = summary.report_body_bytes?;
    let original_body = original.get(..boundary)?;
    let prefix = if original_body.starts_with("console:\n") {
        "console:\n"
    } else {
        "result:\n"
    };
    let body = text.strip_prefix(prefix)?;
    let body_bytes = if text.len() == original.len() {
        boundary.checked_sub(prefix.len())?
    } else {
        crate::message::strip_ansi_escape_sequences(original_body)
            .len()
            .checked_sub(prefix.len())?
    };
    let (body, footer) = body.split_at_checked(body_bytes)?;
    if body.lines().any(|line| line.trim().starts_with("```"))
        || body
            .lines()
            .any(|line| matches!(line.trim(), "{" | "[" | "}" | "]"))
    {
        return None;
    }
    Some(format!("{prefix}{}\n{footer}", diagnostics(body, false)?))
}

#[cfg(test)]
#[path = "native_context_tests.rs"]
mod tests;
