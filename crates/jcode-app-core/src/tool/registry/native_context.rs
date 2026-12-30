use super::{CompactionManager, Registry, ToolContext, ToolExecutionMode, ToolOutput};
use super::{codemode_ledger, creation_allows, remote_exec, result_artifact, sdk};
use crate::message::TokenFamily;
use jcode_message_types::token_estimate::estimate_text;
use serde_json::Value;
use std::{borrow::Cow, fmt::Write as _, sync::Arc};

const MAX_DIGEST_TOKENS: usize = 1000;
const MIN_ORIGINAL_TOKENS: usize = 750;
const MIN_SAVED_TOKENS: usize = 128;

impl Registry {
    #[doc(hidden)]
    pub fn bind_native_context_reader(&mut self, manager: &CompactionManager) {
        self.native_context_reader = manager
            .effective_config()
            .native_context
            .digest()
            .then(|| manager.token_family());
    }

    pub(super) async fn digest_native_context_result(
        &self,
        name: &str,
        input: &Value,
        ctx: &ToolContext,
        output: &mut ToolOutput,
    ) {
        let Some(family) = self.native_context_reader else {
            return;
        };
        if !matches!(name, "bash" | "bg" | "agentgrep" | "batch" | "codemode")
            || output.output.len() < 1024
        {
            return;
        }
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
            return;
        }

        let max_bytes = self.max_tool_output_bytes(false).await;
        let Some(digest) = Digest::from_output(name, input, output, family, max_bytes) else {
            return;
        };
        let original = Arc::new(std::mem::take(&mut output.output));
        let source = Arc::clone(&original);
        let session = ctx.session_id.clone();
        let published = tokio::task::spawn_blocking(move || {
            result_artifact::save_native_context_original(&session, &source)
        })
        .await;
        if let Ok(Ok(handle)) = published
            && self.native_context_reader_available(&ctx.session_id).await
        {
            output.output = digest.render(original.len(), &handle);
            output.structured = None;
            codemode_ledger::clear_report_boundary(&mut output.metadata);
        } else {
            crate::logging::debug("Could not publish a readable native context receipt");
            output.output = Arc::unwrap_or_clone(original);
        }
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
                || serde_json::from_str::<Value>(original).ok().as_ref() == Some(structured)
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
                let command = input
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let trusted_build = simple_command(command, &["cargo", "justrust"]);
                let trusted_search = simple_command(command, &["rg", "grep", "git grep"]);
                let diagnostic = diagnostics(&text, trusted_build)
                    .or_else(|| grep_lines(&text, trusted_search))?;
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
            "bg" => background(input, output, &text)?,
            "agentgrep" => agentgrep(input, output, &text)?,
            "batch" => batch(input, output, &text)?,
            "codemode" => codemode(output, &text, original)?,
            _ => return None,
        };
        let digest = Self { body };
        let sample = digest.render(original.len(), result_artifact::SAMPLE_HANDLE);
        let tokens = estimate_text(family, &sample);
        if sample.len() > max_bytes
            || tokens > MAX_DIGEST_TOKENS
            || tokens + MIN_SAVED_TOKENS > original_tokens
        {
            return None;
        }
        if original.len() > max_bytes
            && !result_artifact::plain_preview_is_larger(original, max_bytes, family, tokens)
        {
            return None;
        }
        Some(digest)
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
        writeln!(digest, "{builds} routine build progress lines omitted.").ok()?;
    }
    if passed > 0 {
        writeln!(digest, "{passed} passing test lines omitted.").ok()?;
    }
    digest.push_str(kept.trim_matches('\n'));
    Some(digest)
}

fn grep_row(line: &str) -> bool {
    let Some((path, rest)) = line.split_once(':') else {
        return false;
    };
    let Some((number, _)) = rest.split_once(':') else {
        return false;
    };
    !path.is_empty() && !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
}

fn grep_lines(text: &str, trusted_search: bool) -> Option<String> {
    let mut seen = 0;
    let mut representative = Vec::new();
    let mut paths = Vec::new();
    let hint = "Tip: use `agentgrep` for code search (regex, glob, paths_only).";
    let (output, has_hint) = text
        .strip_suffix(hint)
        .map_or((text, false), |out| (out, true));
    for line in output.lines() {
        if grep_row(line) {
            seen += 1;
            let (path, _) = line.split_once(':')?;
            if !trusted_search && !path.contains(['/', '.', '\\']) {
                return None;
            }
            if representative.len() < 8 && line.len() <= 512 && !paths.contains(&path) {
                paths.push(path);
                representative.push(line);
            }
        } else if !line.trim().is_empty() {
            return None;
        }
    }
    (seen >= 12 && !representative.is_empty() && (trusted_search || paths.len() >= 2)).then(|| {
        format!(
            "{seen} matching lines in this output. Showing {} exact lines.\n{}",
            representative.len(),
            representative.join("\n")
        ) + if has_hint {
            "\nTip: use `agentgrep` for code search (regex, glob, paths_only)."
        } else {
            ""
        }
    })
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
                writeln!(examples, "{path}\n{line}").ok()?;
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
    let mut digest = lines[..split].join("\n");
    write!(
        digest,
        "\n{} other output lines omitted. Search coverage may be incomplete.\n{}",
        lines.len() - split - 2,
        lines[lines.len() - 2..].join("\n")
    )
    .ok()?;
    Some(digest)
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
    write!(digest, "Completed: {footer}").ok()?;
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
