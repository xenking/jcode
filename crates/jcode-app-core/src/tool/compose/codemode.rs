//! `codemode` tool: run model-written JavaScript in an embedded QuickJS
//! sandbox that can call any tool available to the session.
//!
//! Enabled by default (`[features] code_mode` and `[tools] codemode`, both
//! true unless turned off; `JCODE_CODEMODE=0` also disables it). See
//! `jcode-codemode` for the sandbox itself. This module is the harness side:
//! it lists the session's tools, routes calls through [`ToolHost::execute`]
//! (so session policy, hooks, and MCP routing all apply), and persists the
//! script `store()` per session between runs.

use super::codemode_ledger::{self, CallLedger, StoreError};
use super::{Tool, ToolContext, ToolHost, ToolOutput, WeakHost, result_artifact};
use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::future::BoxFuture;
use jcode_codemode::{Host, Limits, ToolError, ToolInfo, ToolResult};
use jcode_session_types::CodemodeStatus;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Tools never reachable from inside a script: itself (no recursion) and
/// `batch` (pointless inside a script that already has `Promise.all`).
const EXCLUDED: &[&str] = &["codemode", "batch"];

/// Longest a script waits for never-listed MCP servers to finish connecting.
const COLD_MCP_SERVER_WAIT: Duration = Duration::from_secs(15);
const EXECUTION_LIMIT: Duration = Duration::from_secs(30 * 60);

const MIN_OUTPUT_TOKENS: usize = 512;
const MAX_OUTPUT_TOKENS: usize = 15_000;

const DESCRIPTION: &str = "Run one JavaScript or TypeScript program that calls tools itself. Reach for it when work needs several calls: dependent chains, loops over a previous result, 5+ calls, or big outputs you only want summarized. Only your return value and console.log output reach the conversation, so intermediate data costs no context. Prefer it over repeated single calls or `batch`; use `batch` for 1-10 independent calls whose results you want verbatim, and `bash` for shell work.\n\
Supply an async function body using await/return; tools.<name>(args) or callTool(name, args) takes normal tool arguments, JSON output becomes objects, and failures throw. Use Promise.all for independent calls. Write JS or TS: types are erased, so `types()` output is safe to copy. MCP tools are tools.mcp__<server>__<tool>, typed when the server declares a result schema.\n\
For large or repeated searches, filter tools.agentgrep results here and return only relevant paths, line numbers, and matching lines.\n\
listTools(filter?) and ALL_TOOLS list names; types(filter?) and describeTool(name) give schemas. Project fields, paginate server-limited results, and return small summaries. Use read_result for result: handles or callToolWithResult for a nested value plus handle. store(key, value), load(key), storedKeys() persist JSON.\n\
Use bg to wait for or cancel long runs moved to background. No direct filesystem, network, timers, or modules. Hard limits: 64 MB heap, 30 min, 2000 tool calls.";

pub struct CodemodeTool {
    registry: WeakHost,
}

impl CodemodeTool {
    pub(super) fn new(registry: WeakHost) -> Self {
        Self { registry }
    }
}

#[derive(Deserialize)]
struct CodemodeInput {
    #[serde(alias = "script", alias = "source", alias = "js")]
    code: String,
    max_output_tokens: Option<i64>,
}

struct RegistryHost {
    registry: Arc<dyn ToolHost>,
    ctx: ToolContext,
    counter: AtomicUsize,
    uncertain: Arc<std::sync::atomic::AtomicBool>,
    ledger: Arc<CallLedger>,
    group: Arc<tokio::sync::RwLock<()>>,
    /// Time spent waiting on a person, excluded from the script's deadline.
    human_wait: Arc<jcode_codemode::PauseClock>,
    console: Arc<Mutex<Option<Result<tempfile::NamedTempFile>>>>,
    /// Notes the user attached while approving this script's calls.
    approval_notes: Arc<Mutex<Vec<String>>>,
}

impl Host for RegistryHost {
    fn pause_clock(&self) -> Option<Arc<jcode_codemode::PauseClock>> {
        Some(self.human_wait.clone())
    }

    fn spill_console(&self, retained: &[String], line: &str) {
        let mut state = self.console.lock().unwrap_or_else(|e| e.into_inner());
        let file = state.get_or_insert_with(|| {
            let mut file = result_artifact::spool(&self.ctx.session_id)?;
            for previous in retained {
                writeln!(file, "{previous}")?;
            }
            Ok(file)
        });
        if let Ok(file) = file
            && let Err(error) = writeln!(file, "{line}")
        {
            *state = Some(Err(error.into()));
        }
    }

    fn call_tool(
        &self,
        name: String,
        args: Value,
    ) -> BoxFuture<'static, Result<ToolResult, ToolError>> {
        let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        let registry = self.registry.clone();
        let ledger = self.ledger.clone();
        let group = self.group.clone();
        let human_wait = self.human_wait.clone();
        let approval_notes = self.approval_notes.clone();
        let uncertain = self.uncertain.clone();
        let sub_ctx = self.ctx.for_subcall(format!("codemode-{n}-{name}"));
        Box::pin(async move {
            if uncertain.load(Ordering::Acquire) {
                return Err("Script stopped after losing a tool receipt".into());
            }
            let args = match args {
                Value::Object(mut map) => {
                    // Keep the existing opt-in for tools with their own query defaults.
                    // The registry independently leaves nested data intact.
                    map.entry(jcode_tool_core::ACCEPT_LARGE_OUTPUT_KEY)
                        .or_insert(Value::Bool(true));
                    Value::Object(map)
                }
                other => return Err(format!("arguments must be an object, got {other}").into()),
            };
            match super::mcp_approval::HUMAN_WAIT
                .scope(
                    human_wait,
                    registry.execute_codemode_subcall(&name, args, sub_ctx, &ledger, n, &group),
                )
                .await
            {
                Ok(output)
                    if output
                        .metadata
                        .as_ref()
                        .is_some_and(|meta| meta["mcp_is_error"] == true) =>
                {
                    let error = output.structured.as_ref().map(|value| &value["error"]);
                    Err(ToolError {
                        message: error
                            .and_then(|e| e["message"].as_str())
                            .unwrap_or(&output.output)
                            .to_owned(),
                        kind: "mcp_tool_error",
                        data: error
                            .and_then(|e| e.get("data"))
                            .filter(|v| !v.is_null())
                            .cloned(),
                    })
                }
                Ok(output) => {
                    if let Some(note) = output
                        .metadata
                        .as_ref()
                        .and_then(|meta| meta[super::interactive::APPROVAL_NOTE_KEY].as_str())
                    {
                        approval_notes
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(note.to_owned());
                    }
                    Ok(ToolResult {
                        value: output
                            .structured
                            .unwrap_or_else(|| jcode_codemode::decode_tool_output(&output.output)),
                        artifact: output
                            .metadata
                            .as_ref()
                            .and_then(|meta| meta.get("result_artifact"))
                            .cloned(),
                    })
                }
                Err(err) => {
                    if err.is::<super::remote_exec::UnknownToolOutcome>() {
                        uncertain.store(true, Ordering::Release);
                    }
                    Err(crate::util::format_error_chain(&err).into())
                }
            }
        })
    }
}

/// Whether the opt-in codemode tool is enabled in config.
pub(crate) fn enabled() -> bool {
    let config = crate::config::config();
    jcode_codemode::AVAILABLE && config.features.code_mode && config.tools.codemode
}

fn store_path(session_id: &str) -> Result<PathBuf> {
    let safe: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() {
        anyhow::bail!("codemode store requires a nonempty session id");
    }
    Ok(crate::storage::jcode_dir()?
        .join("codemode")
        .join(format!("{safe}.json")))
}

fn load_store(session_id: &str) -> Result<Map<String, Value>> {
    let path = store_path(session_id)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => return Err(error).context("cannot read codemode store"),
    };
    serde_json::from_str(&text).context("invalid codemode store; refusing to overwrite it")
}

fn save_store(session_id: &str, store: &Map<String, Value>) -> Result<()> {
    let path = store_path(session_id)?;
    if store.is_empty() {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("cannot clear codemode store"),
        };
    }
    crate::storage::write_json_fast(&path, store).context("cannot persist codemode store")
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max).collect();
    format!("{cut}…")
}

struct RenderedReport {
    text: String,
    body_bytes: usize,
}

fn budget_report(
    out: &mut jcode_codemode::RunOutput,
    session: &str,
    max_bytes: usize,
    console: Option<Result<tempfile::NamedTempFile>>,
) -> Result<RenderedReport> {
    let body_bytes = max_bytes / 3;
    if let Some(console) = console {
        let descriptor = result_artifact::save_spool(session, console?)?;
        out.logs = vec![result_artifact::render(&descriptor, body_bytes)];
        out.logs_truncated = false;
    } else if out.logs.iter().map(|line| line.len() + 1).sum::<usize>() > body_bytes {
        let text = out.logs.join("\n") + "\n";
        let descriptor = result_artifact::save(session, &text, None)?;
        out.logs = vec![result_artifact::render(&descriptor, body_bytes)];
    }
    if let Some(value) = &out.result {
        let text = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
        if text.len() > body_bytes {
            let descriptor = result_artifact::save(session, &text, Some(value))?;
            out.result = Some(Value::String(result_artifact::render(
                &descriptor,
                body_bytes,
            )));
        }
    }
    let mut report = render_report_with_body(out).0;
    if report.text.len() > max_bytes {
        let descriptor = result_artifact::save(session, &report.text, None)?;
        let notice = result_artifact::render(&descriptor, max_bytes / 2);
        let diagnostics = out.error.as_deref().map_or(String::new(), |error| {
            format!(
                "error: {}\n",
                crate::util::truncate_str(error, max_bytes / 4)
            )
        });
        let body = format!("{diagnostics}{notice}\n");
        report.body_bytes = body.len();
        report.text = body + &call_count_footer(out, "");
    }
    Ok(report)
}

fn render_report_with_body(out: &jcode_codemode::RunOutput) -> (RenderedReport, usize) {
    let mut report = String::new();
    if !out.logs.is_empty() || out.logs_truncated {
        report.push_str("console:\n");
        for line in &out.logs {
            report.push_str(line);
            report.push('\n');
        }
        if out.logs_truncated {
            report.push_str(&format!(
                "...(console output exceeded the {} byte per-run limit; log less or return/store smaller results in a new run)\n",
                Limits::default().max_log_bytes
            ));
        }
        report.push('\n');
    }
    let console_bytes = report.len();
    match (&out.error, &out.result) {
        (Some(err), _) => {
            report.push_str("error: ");
            report.push_str(err);
            report.push('\n');
        }
        (None, Some(value)) => {
            report.push_str("result:\n");
            let rendered = match value {
                Value::String(s) => s.clone(),
                other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
            };
            report.push_str(&rendered);
            report.push('\n');
        }
        (None, None) => report.push_str("result: undefined\n"),
    }
    let body_bytes = report.len();
    // The budgeted error path renders short diagnostics before the console.
    let budget_body_end = if out.error.is_some() {
        console_bytes
    } else {
        body_bytes
    };
    if !out.receipts.is_empty() {
        report.push_str("\ncalls:\n");
        const SHOWN: usize = 40;
        for r in out.receipts.iter().take(SHOWN) {
            report.push_str(&format!(
                "  #{} {} {} {}ms {}B",
                r.seq,
                r.tool,
                r.status.as_str(),
                r.elapsed_ms,
                r.bytes
            ));
            if let Some(note) = &r.note {
                report.push_str(" - ");
                report.push_str(&truncate_chars(note, 160));
            }
            report.push('\n');
        }
        if out.receipts.len() > SHOWN {
            let mut counts = std::collections::BTreeMap::<&str, usize>::new();
            for r in &out.receipts[SHOWN..] {
                *counts.entry(r.status.as_str()).or_default() += 1;
            }
            let summary: Vec<String> = counts.iter().map(|(k, v)| format!("{v} {k}")).collect();
            report.push_str(&format!(
                "  ...{} more ({})\n",
                out.receipts.len() - SHOWN,
                summary.join(", ")
            ));
        }
    }
    let store_suffix = if out.store.is_empty() {
        String::new()
    } else {
        let keys: Vec<&str> = out.store.keys().map(String::as_str).take(20).collect();
        format!(", stored: {}", keys.join(", "))
    };
    report.push_str(&call_count_footer(out, &store_suffix));
    (
        RenderedReport {
            text: report,
            body_bytes,
        },
        budget_body_end,
    )
}

fn call_count_footer(out: &jcode_codemode::RunOutput, suffix: &str) -> String {
    format!(
        "\n[{} tool call{}, {:.1}s{suffix}]",
        out.tool_calls,
        if out.tool_calls == 1 { "" } else { "s" },
        out.elapsed.as_secs_f64()
    )
}

#[cfg(test)]
fn render_report(out: &jcode_codemode::RunOutput) -> String {
    render_report_with_body(out).0.text
}

#[async_trait]
impl Tool for CodemodeTool {
    fn effect(&self, _input: &Value, _ctx: &ToolContext) -> jcode_tool_core::ToolEffect {
        jcode_tool_core::ToolEffect::Unknown
    }

    fn name(&self) -> &str {
        "codemode"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["code"],
            "properties": {
                "intent": super::intent_schema_property(),
                "code": {
                    "type": "string",
                    "description": "Body of an async JavaScript function. Use await and return."
                },
                "max_output_tokens": {
                    "type": "integer",
                    "description": format!("Model-visible report budget, not a limit on data read inside the script. Clamped to {MIN_OUTPUT_TOKENS}-{MAX_OUTPUT_TOKENS}.")
                }
            }
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        let registry = self
            .registry
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("codemode registry is no longer available"))?;
        let params: CodemodeInput = serde_json::from_value(input)?;
        if params.code.trim().is_empty() {
            anyhow::bail!("code is empty");
        }
        // The budget only sizes the report, so an out-of-range value runs at
        // the nearest bound instead of costing the model a resend of the script.
        let max_output_tokens = params.max_output_tokens.map(|tokens| {
            usize::try_from(tokens.max(0))
                .unwrap_or(MAX_OUTPUT_TOKENS)
                .clamp(MIN_OUTPUT_TOKENS, MAX_OUTPUT_TOKENS)
        });

        // A server that was never listed has no cached tools to advertise and
        // connects in the background at session start. A script launched during
        // that window would otherwise find none of its tools, so wait for it
        // (bounded; a warm session returns immediately).
        registry
            .wait_for_cold_mcp_servers(COLD_MCP_SERVER_WAIT)
            .await;
        let mut output_schemas = registry.output_schemas().await;
        let tools: Vec<ToolInfo> = registry
            .definitions_for_session(&ctx.session_id)
            .await
            .into_iter()
            .filter(|def| !EXCLUDED.contains(&def.name.as_str()))
            .map(|def| ToolInfo {
                output_schema: output_schemas.remove(&def.name),
                name: def.name,
                description: def.description,
                input_schema: def.input_schema,
            })
            .collect();

        let ledger = Arc::new(CallLedger::live(&ctx.session_id, &ctx.tool_call_id));
        let console = Arc::new(Mutex::new(None));
        let approval_notes = Arc::<Mutex<Vec<String>>>::default();
        let uncertain = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let host = Arc::new(RegistryHost {
            uncertain: uncertain.clone(),
            registry,
            ctx: ctx.clone(),
            counter: AtomicUsize::new(0),
            ledger: ledger.clone(),
            group: Arc::default(),
            human_wait: Arc::default(),
            console: console.clone(),
            approval_notes: approval_notes.clone(),
        });
        let store = load_store(&ctx.session_id)?;
        let limits = Limits {
            timeout: EXECUTION_LIMIT,
            ..Limits::default()
        };
        let mut out = jcode_codemode::run(params.code, host, tools, store, limits).await;
        let store_result = save_store(&ctx.session_id, &out.store);

        crate::logging::info(&format!(
            "[tool:codemode] session={} calls={} elapsed_ms={} error={}",
            ctx.session_id,
            out.tool_calls,
            out.elapsed.as_millis(),
            out.error.as_deref().unwrap_or("none")
        ));

        let max_bytes = max_output_tokens.map_or(result_artifact::INLINE_BYTES, |tokens| {
            jcode_message_types::TokenFamily::default()
                .bytes_for_tokens(tokens)
                .min(result_artifact::INLINE_BYTES)
        });
        let console = console.lock().unwrap_or_else(|e| e.into_inner()).take();
        let RenderedReport { text: mut report, body_bytes } = budget_report(&mut out, &ctx.session_id, max_bytes, console)
            .context("script ran but its oversized output could not be stored; do not replay solely to recover it")?;
        for note in approval_notes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            super::interactive::append_approval_note(&mut report, Some(note));
        }
        let store_result = store_result.with_context(|| {
            format!("codemode executed but its store was NOT persisted:\n{report}")
        });
        if uncertain.load(Ordering::Acquire) {
            return Err(super::remote_exec::UnknownToolOutcome::new(
                "A codemode subcall lost its receipt. Do not rerun the script.",
            )
            .with_partial(codemode_ledger::attach(
                ToolOutput::new(report),
                ledger.summary(CodemodeStatus::Error),
            ))
            .into());
        }
        if let Err(error) = store_result {
            return Err(StoreError {
                error,
                summary: ledger.summary(CodemodeStatus::Error),
            }
            .into());
        }
        if out.error.is_some() && out.tool_calls == 0 && out.logs.is_empty() {
            // Nothing happened: surface as a tool error so the model retries.
            anyhow::bail!("{report}");
        }
        let status = if out.error.is_some() {
            CodemodeStatus::Error
        } else {
            CodemodeStatus::Success
        };
        let mut summary = ledger.summary(status);
        summary.report_body_bytes = Some(body_bytes);
        Ok(codemode_ledger::attach(
            ToolOutput::new(report).with_title(format!(
                "codemode: {} call{}",
                out.tool_calls,
                if out.tool_calls == 1 { "" } else { "s" }
            )),
            summary,
        ))
    }
}

#[cfg(test)]
#[path = "codemode_tests.rs"]
mod codemode_tests;
