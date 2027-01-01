use super::{Metrics, artifacts};
use jcode_app_core::tool::{
    Registry, Tool, ToolContext, ToolEffect, ToolExecutionMode, ToolOutput,
};
use jcode_base::session::StoredMessage;
use jcode_message_types::{ContentBlock, Role};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const TOOLS: [&str; 8] = [
    "bash",
    "bg",
    "read",
    "agentgrep",
    "exec",
    "codemode",
    "batch",
    "read_result",
];
const ELIGIBLE_BYTES: usize = 1024;

#[derive(Default, Serialize)]
pub(super) struct Counters {
    #[serde(flatten)]
    pub(super) selection: Option<super::relevance::Selection>,
    #[serde(skip)]
    inputs: Sha256,
    pub input_sha256: String,
    pub dispatch_samples_ns: Vec<u128>,
    pub digest_samples_ns: Vec<u128>,
    pub inferred_by_name: BTreeMap<&'static str, usize>,
    pub tool_eligible: usize,
    pub tool_eligible_by_name: BTreeMap<&'static str, usize>,
    pub tool_offers: usize,
    pub tool_runs: usize,
    pub tool_handles: usize,
    pub verified_generated_files: usize,
    pub tool_gate_errors: usize,
    pub tool_matches_missing: usize,
    pub tool_nested_skipped: usize,
    pub tool_inherited_skipped: usize,
    pub tool_output_mismatches: usize,
    pub tool_raw_bytes: usize,
    pub tool_guarded_bytes: usize,
    pub write_ns: u128,
    pub digests: usize,
    pub digests_by_name: BTreeMap<&'static str, usize>,
    pub digest_input_bytes: usize,
    pub digest_output_bytes: usize,
    pub digest_write_ns: u128,
    pub outputs_by_name: BTreeMap<&'static str, usize>,
    pub eligible_raw_bytes: BTreeMap<&'static str, usize>,
    pub eligible_projected_bytes: BTreeMap<&'static str, usize>,
    pub error_results_bypassed: usize,
    pub metadata_unavailable: usize,
}

impl Counters {
    // Hash what reaches dispatch, including identity and order. The ephemeral
    // destination session differs between processes and is deliberately omitted.
    fn observe(
        &mut self,
        ctx: &ToolContext,
        name: &str,
        hints: &Value,
        output: &ToolOutput,
    ) -> serde_json::Result<()> {
        let offered = (&ctx.message_id, &ctx.tool_call_id, name, hints, output);
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, &offered)?;
        self.inputs.update(hash.finalize());
        Ok(())
    }

    pub fn finish(&mut self) {
        self.input_sha256 = format!("{:x}", self.inputs.finalize_reset());
    }
}

struct Offer {
    name: &'static str,
    message_id: String,
    tool_call_id: String,
    output: ToolOutput,
}

struct Stub {
    name: &'static str,
    offer: Arc<Mutex<Option<Offer>>>,
}

#[async_trait::async_trait]
impl Tool for Stub {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "Return one recorded result held in memory"
    }

    fn parameters_schema(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    fn effect(&self, _: &Value, _: &ToolContext) -> ToolEffect {
        ToolEffect::Pure
    }

    async fn execute(&self, _input: Value, context: ToolContext) -> anyhow::Result<ToolOutput> {
        let mut slot = self
            .offer
            .lock()
            .map_err(|_| anyhow::anyhow!("replay slot unavailable"))?;
        anyhow::ensure!(
            slot.as_ref().is_some_and(|offer| offer.name == self.name
                && offer.message_id == context.message_id
                && offer.tool_call_id == context.tool_call_id
                && context.execution_mode == ToolExecutionMode::AgentTurn),
            "replay offer identity mismatch"
        );
        slot.take()
            .map(|offer| offer.output)
            .ok_or_else(|| anyhow::anyhow!("replay slot empty"))
    }
}

struct Call {
    name: Option<&'static str>,
    message_id: String,
    inherited: bool,
    hints: Value,
}

// No historical script, path, arguments or user-supplied code is forwarded
// to the dispatcher. Only the classifier's finite, non-executable hints.
fn hints(name: &str, input: &Value) -> Value {
    match name {
        "bash" => {
            let cmd = input
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !cmd.contains(['\n', '\r', '|', '&', ';', '>', '<', '`', '$']) {
                if cmd.starts_with("git ls-files ") || cmd == "git ls-files" {
                    return json!({"command": "git ls-files recorded"});
                }
                if cmd.starts_with("rg ") && cmd.split_whitespace().any(|arg| arg == "--files") {
                    return json!({"command": "rg --files recorded"});
                }
                for kind in ["justrust", "cargo", "rg", "grep", "git grep"] {
                    if cmd
                        .strip_prefix(kind)
                        .is_some_and(|s| s.starts_with(char::is_whitespace))
                    {
                        return json!({"command": format!("{kind} recorded")});
                    }
                }
            }
        }
        "agentgrep" => {
            let mode = match input.get("mode").and_then(Value::as_str) {
                None | Some("grep") => "grep",
                Some("find") => "find",
                _ => "unsupported",
            };
            return json!({"mode":mode,"paths_only":input.get("paths_only").and_then(Value::as_bool).unwrap_or(false)});
        }
        "batch" => {
            if let Some(items) = input.get("tool_calls").and_then(Value::as_array)
                && items.len() <= 128
                && items
                    .iter()
                    .all(|i| i.get("tool").and_then(Value::as_str) == Some("bash"))
            {
                return json!({"tool_calls":vec![json!({"tool":"bash"});items.len()]});
            }
        }
        _ => {}
    }
    json!({})
}

pub(super) struct Dispatch {
    pub(super) registry: Registry,
    // A recorded read_result is itself replayed with an inert stub.
    recorded_reader: Registry,
    pub(super) session: String,
    offer: Arc<Mutex<Option<Offer>>>,
    calls: HashMap<String, Option<Call>>,
}

impl Dispatch {
    pub async fn new(provider: Option<&str>, model: Option<&str>) -> Self {
        let registry = Registry::empty();
        registry
            .compaction()
            .write()
            .await
            .set_active_model(provider, model);
        let recorded_reader = Registry::empty();
        recorded_reader
            .compaction()
            .write()
            .await
            .set_active_model(provider, model);
        let offer = Arc::new(Mutex::new(None));
        for name in TOOLS {
            let destination = if name == "read_result" {
                &recorded_reader
            } else {
                &registry
            };
            destination
                .register(
                    name.into(),
                    Arc::new(Stub {
                        name,
                        offer: offer.clone(),
                    }),
                )
                .await;
        }
        Self {
            registry,
            recorded_reader,
            session: format!("native-context-replay-{}", uuid::Uuid::new_v4()),
            offer,
            calls: HashMap::new(),
        }
    }

    pub async fn replay_row(
        &mut self,
        row: &StoredMessage,
        home: &Path,
        source_session: &str,
        inherited: bool,
        metrics: &mut Metrics,
        uncertain: &mut bool,
    ) -> StoredMessage {
        let mut updated = row.clone();
        for (index, block) in row.content.iter().enumerate() {
            match block {
                ContentBlock::ToolUse {
                    id, name, input, ..
                } if matches!(row.role, Role::Assistant) => {
                    self.calls
                        .entry(id.clone())
                        .and_modify(|call| *call = None)
                        .or_insert_with(|| {
                            Some(Call {
                                name: TOOLS.into_iter().find(|known| *known == name.as_str()),
                                message_id: row.id.clone(),
                                inherited,
                                hints: hints(name, input),
                            })
                        });
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    metrics.source_tool_results += 1;
                    if is_error.unwrap_or(false) {
                        // Tool-level failures do not return Ok(ToolOutput).
                        self.calls.remove(tool_use_id);
                        metrics.dispatch.error_results_bypassed += 1;
                        continue;
                    }
                    if content.starts_with("[elided tool_result ")
                        || content.contains("[Original: use read_result result:")
                    {
                        *uncertain = true;
                        metrics.loss("post_shake_transcript");
                    }
                    let Some(projected) = self
                        .project_result(
                            home,
                            source_session,
                            tool_use_id,
                            content,
                            row,
                            inherited,
                            metrics,
                        )
                        .await
                    else {
                        continue;
                    };
                    if projected != *content {
                        let ContentBlock::ToolResult { content, .. } = &mut updated.content[index]
                        else {
                            unreachable!()
                        };
                        *content = projected;
                    }
                }
                ContentBlock::Text { text, .. }
                    if text.contains("[elided code block ")
                        || text.contains("[elided xml block ") =>
                {
                    *uncertain = true;
                    metrics.loss("post_shake_transcript");
                }
                _ => {}
            }
        }
        updated
    }

    #[allow(clippy::too_many_arguments)]
    async fn project_result(
        &mut self,
        home: &Path,
        source_session: &str,
        tool_call_id: &str,
        content: &str,
        row: &StoredMessage,
        inherited: bool,
        metrics: &mut Metrics,
    ) -> Option<String> {
        let call = self.calls.get_mut(tool_call_id).and_then(Option::take);
        if inherited || call.as_ref().is_some_and(|call| call.inherited) {
            metrics.dispatch.tool_inherited_skipped += 1;
            return None;
        }
        let mut context = ToolContext {
            session_id: self.session.clone(),
            message_id: String::new(),
            tool_call_id: tool_call_id.into(),
            working_dir: None,
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: ToolExecutionMode::AgentTurn,
        };
        if context.root_invocation_id() != tool_call_id {
            metrics.dispatch.tool_nested_skipped += 1;
            return None;
        }
        let Some(call) = call else {
            metrics.dispatch.tool_matches_missing += 1;
            return None;
        };
        let started = Instant::now();
        let original = artifacts::original(&home.join("staged"), source_session, content);
        metrics.original_read_ns += started.elapsed().as_nanos();
        let raw = match original {
            artifacts::Original::Inline => Cow::Borrowed(content),
            artifacts::Original::Verified(raw) if !artifacts::looks_transformed(&raw) => {
                metrics.verified_originals += 1;
                metrics.verified_original_bytes += raw.len();
                Cow::Owned(raw)
            }
            artifacts::Original::Missing => {
                metrics.missing_originals += 1;
                metrics.loss("tool_original_missing");
                return None;
            }
            artifacts::Original::Unknown | artifacts::Original::Verified(_) => {
                metrics.unknown_originals += 1;
                metrics.loss("tool_original_unknown");
                return None;
            }
        };
        let name = call.name?;
        context.message_id = call.message_id;
        if raw.len() >= ELIGIBLE_BYTES {
            metrics.dispatch.tool_eligible += 1;
            *metrics
                .dispatch
                .tool_eligible_by_name
                .entry(name)
                .or_default() += 1;
        }

        let raw_bytes = raw.len();
        let digest = Sha256::digest(raw.as_bytes());
        let counters = &mut metrics.dispatch;
        let mut output = ToolOutput::new(raw.into_owned());
        if name == "agentgrep"
            && let Some(mode @ ("grep" | "find")) = call.hints["mode"].as_str()
        {
            output = output.with_title(format!("agentgrep {mode}"));
        }
        if matches!(name, "batch" | "codemode" | "exec")
            && let Some(ledger) = &row.codemode
        {
            output = output.with_metadata(json!({"codemode":ledger}));
        }
        // A persisted result does not attest to the original envelope. The
        // title and ledger above are partial reconstructions, never evidence
        // that interruption flags, extra structure or images were absent.
        if matches!(
            name,
            "bash" | "agentgrep" | "batch" | "codemode" | "exec" | "bg"
        ) {
            counters.metadata_unavailable += 1;
            *counters.inferred_by_name.entry(name).or_default() += 1;
        }
        if counters
            .observe(&context, name, &call.hints, &output)
            .is_err()
        {
            counters.tool_gate_errors += 1;
            metrics.fail("offer_serialization_error");
            return None;
        }
        {
            let Ok(mut slot) = self.offer.lock() else {
                counters.tool_gate_errors += 1;
                metrics.fail("offer_slot_unavailable");
                return None;
            };
            *slot = Some(Offer {
                name: if name == "exec" { "codemode" } else { name },
                message_id: context.message_id.clone(),
                tool_call_id: context.tool_call_id.clone(),
                output,
            });
        }
        counters.tool_offers += 1;
        counters.tool_raw_bytes += raw_bytes;
        let started = Instant::now();
        let registry = if name == "read_result" {
            &mut self.recorded_reader
        } else {
            &mut self.registry
        };
        if let Some(selection) = &mut counters.selection
            && let Some(intent) = selection.take(tool_call_id)
        {
            super::arm::bind_selection(registry, &context, intent).await;
        }
        let result = registry.execute(name, call.hints, context).await;
        let write_ns = started.elapsed().as_nanos();
        counters.write_ns += write_ns;
        counters.dispatch_samples_ns.push(write_ns);
        let ran = self
            .offer
            .lock()
            .is_ok_and(|mut slot| slot.take().is_none());
        counters.tool_runs += usize::from(ran);
        let output = match result {
            Ok(output) if ran => output,
            _ => {
                counters.tool_gate_errors += 1;
                metrics.loss("tool_dispatch_error");
                return None;
            }
        };
        if let Some(selection) = &mut counters.selection {
            let measurement = super::arm::measurement(registry, selection);
            selection.result(
                tool_call_id,
                name,
                raw_bytes,
                &format!("{digest:x}"),
                &output.output,
                measurement,
            );
        }
        counters.tool_guarded_bytes += output.output.len();
        counters.tool_output_mismatches += usize::from(output.output != content);
        let handle = format!("result:{digest:x}");
        *counters.outputs_by_name.entry(name).or_default() += 1;
        if raw_bytes >= ELIGIBLE_BYTES {
            *counters.eligible_raw_bytes.entry(name).or_default() += raw_bytes;
            *counters.eligible_projected_bytes.entry(name).or_default() += output.output.len();
        }
        if output.output.starts_with(&format!(
            "Context digest ({raw_bytes} bytes): {handle}. Use read_result."
        )) {
            counters.digests += 1;
            counters.digest_input_bytes += raw_bytes;
            counters.digest_output_bytes += output.output.len();
            counters.digest_write_ns += write_ns;
            counters.digest_samples_ns.push(write_ns);
            *counters.digests_by_name.entry(name).or_default() += 1;
        }
        let advertised_original = output.output.contains(&handle)
            || output
                .structured
                .as_ref()
                .and_then(|value| value.get("handle"))
                .and_then(Value::as_str)
                == Some(handle.as_str());
        let generated_receipt = format!("Result stored ({raw_bytes} bytes): {handle}");
        if advertised_original {
            counters.tool_handles += 1;
            match artifacts::original(home, &self.session, &generated_receipt) {
                artifacts::Original::Verified(_) => counters.verified_generated_files += 1,
                _ => metrics.loss("generated_result_unverified"),
            }
        } else if output.output.starts_with("Result stored (") {
            counters.tool_handles += 1;
            metrics.loss("generated_result_mismatch");
        }
        Some(output.output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_offers_bind_raw_bytes_and_hints_but_not_disposable_homes() {
        let fingerprint = |sid: &str, lines: [&str; 2], hint: &str| {
            let mut counters = Counters::default();
            for (i, line) in lines.iter().enumerate() {
                let context = ToolContext {
                    session_id: sid.into(),
                    message_id: format!("m{i}"),
                    tool_call_id: format!("c{i}"),
                    working_dir: None,
                    stdin_request_tx: None,
                    graceful_shutdown_signal: None,
                    execution_mode: ToolExecutionMode::AgentTurn,
                };
                counters
                    .observe(
                        &context,
                        "bash",
                        &json!({"command":hint}),
                        &ToolOutput::new(*line),
                    )
                    .unwrap();
            }
            counters.finish();
            counters.input_sha256
        };
        let a = fingerprint("one", ["x", "y"], "rg");
        assert_eq!(a, fingerprint("two", ["x", "y"], "rg"));
        assert_ne!(a, fingerprint("two", ["y", "x"], "rg"));
        assert_ne!(a, fingerprint("two", ["x", "y"], "git ls-files"));
    }

    #[tokio::test]
    async fn one_shot_stub_reaches_the_registry_guard_and_spills_verified_bytes() {
        let sandbox = jcode_base::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let home = sandbox.root().canonicalize().unwrap();
        let mut session =
            jcode_base::session::Session::create_with_id("session-source".into(), None, None);
        session.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "call-1".into(),
                name: "bash".into(),
                input: json!({"command": "saved input is never sent"}),
                thought_signature: None,
            }],
        );
        let raw = "synthetic output\n".repeat(1600);
        let digest = format!("{:x}", Sha256::digest(raw.as_bytes()));
        let source_artifacts = home
            .join("staged")
            .join("session-tool-results")
            .join(session.id());
        std::fs::create_dir_all(&source_artifacts).unwrap();
        std::fs::write(source_artifacts.join(&digest), &raw).unwrap();
        session.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".into(),
                content: format!("Result stored ({} bytes): result:{digest}", raw.len()),
                is_error: Some(false),
            }],
        );
        session.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "call-2".into(),
                name: "exec".into(),
                input: json!({"code": "saved input is never sent"}),
                thought_signature: None,
            }],
        );
        session.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "call-2".into(),
                content: "synthetic inline output".into(),
                is_error: None,
            }],
        );
        let mut dispatch = Dispatch::new(Some("openai"), Some("gpt-5")).await;
        let mut metrics = Metrics::default();
        let mut uncertain = false;
        let mut rows = Vec::new();
        for row in session.iter_messages() {
            rows.push(
                dispatch
                    .replay_row(
                        row,
                        &home,
                        session.id(),
                        false,
                        &mut metrics,
                        &mut uncertain,
                    )
                    .await,
            );
        }
        let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } = &rows[1].content[0]
        else {
            panic!("tool result")
        };
        assert_eq!(tool_use_id, "call-1");
        assert_eq!(*is_error, Some(false));
        assert!(content.len() < raw.len());
        assert!(
            matches!(artifacts::original(&home, &dispatch.session, content),
            artifacts::Original::Verified(recovered) if recovered == raw)
        );
        assert_eq!(metrics.dispatch.tool_offers, 2);
        assert_eq!(metrics.dispatch.tool_runs, 2);
        assert_eq!(metrics.dispatch.tool_gate_errors, 0);
        assert_eq!(metrics.dispatch.metadata_unavailable, 2);
        assert_eq!(metrics.dispatch.inferred_by_name["bash"], 1);
        assert_eq!(metrics.dispatch.dispatch_samples_ns.len(), 2);
        assert_eq!(metrics.dispatch.verified_generated_files, 1);
        dispatch
            .replay_row(
                session.last_message().unwrap(),
                &home,
                session.id(),
                false,
                &mut metrics,
                &mut uncertain,
            )
            .await;
        assert_eq!(metrics.dispatch.tool_runs, 2);
        assert_eq!(metrics.dispatch.tool_matches_missing, 1);
    }
}
