use super::*;
use crate::message::{ContentBlock, Role};
use crate::session::{Session, render_messages, tool_result_for_display};
use crate::tool::{Tool, ToolEffect, bash, install_creation_ceiling, register_session_tool_policy};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::json;
use std::fmt::Write as _;

// These current-thread fixtures share one process-wide home. Restore the
// environment and invalidate its cached config before releasing ownership.
struct NativeTestHome {
    env: Option<jcode_env::EnvVarGuard>,
    dir: tempfile::TempDir,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl NativeTestHome {
    fn new() -> Self {
        let lock = crate::storage::lock_test_env();
        let dir = tempfile::tempdir().unwrap();
        let env = jcode_env::EnvVarGuard::set("JCODE_HOME", dir.path());
        crate::config::invalidate_config_cache();
        Self {
            env: Some(env),
            dir,
            _lock: lock,
        }
    }
}

impl Drop for NativeTestHome {
    fn drop(&mut self) {
        drop(self.env.take());
        crate::config::invalidate_config_cache();
    }
}

const ERROR: &str = "error[E0001]: fixture failed to compile";
const LOCATION: &str = "  --> src/item_abcd.rs:50:23";
const NOTE: &str = "   = note: verification id build_abcdef";
const END: &str = "error: could not compile fixture due to 1 previous error";
const EXIT: &str = "exit code: 101";

fn build_log(lines: usize) -> String {
    let mut text = String::new();
    for index in 0..lines {
        writeln!(
            text,
            "   Compiling fixture_unit_{index:04} v0.1.0 (/tmp/fixture/{index:04})"
        )
        .unwrap();
    }
    write!(text, "{ERROR}\n{LOCATION}\n{NOTE}\n{END}\n{EXIT}\n").unwrap();
    text
}

fn context(session: &str) -> ToolContext {
    ToolContext {
        session_id: session.into(),
        message_id: "fixture-message".into(),
        tool_call_id: "fixture-call".into(),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: ToolExecutionMode::AgentTurn,
    }
}

fn receipt_handle(text: &str) -> &str {
    let (prefix, handle) = text
        .lines()
        .next()
        .unwrap()
        .split_once(" bytes): ")
        .unwrap();
    assert!(prefix.starts_with("Context digest ("));
    let handle = handle.strip_suffix(". Use read_result.").unwrap();
    assert_eq!(handle.len(), "result:".len() + 64);
    assert!(
        handle
            .strip_prefix("result:")
            .unwrap()
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
    handle
}

async fn registry() -> Registry {
    let mut registry = Registry::empty();
    registry.native_context_reader = Some(TokenFamily::OpenAi.into());
    registry
        .register("read_result".into(), Arc::clone(&result_artifact::READER))
        .await;
    registry
}

struct FixtureTool(&'static str, ToolOutput);

#[async_trait]
impl Tool for FixtureTool {
    fn name(&self) -> &str {
        self.0
    }

    fn description(&self) -> &str {
        "Return a fixture tool result."
    }

    fn effect(&self, _: &Value, _: &ToolContext) -> ToolEffect {
        ToolEffect::Pure
    }

    fn parameters_schema(&self) -> Value {
        json!({"type":"object", "additionalProperties":true})
    }

    async fn execute(&self, _: Value, _: ToolContext) -> anyhow::Result<ToolOutput> {
        Ok(self.1.clone())
    }
}

async fn execute_fixture(
    registry: &Registry,
    name: &'static str,
    input: Value,
    output: ToolOutput,
    ctx: ToolContext,
) -> ToolOutput {
    registry
        .register(name.into(), Arc::new(FixtureTool(name, output)))
        .await;
    registry.execute(name, input, ctx).await.unwrap()
}

#[tokio::test]
async fn bash_dispatch_keeps_a_persisted_receipt_and_recovers_exact_original() {
    let _home = NativeTestHome::new();
    let registry = registry().await;
    registry
        .register("bash".into(), Arc::new(bash::BashTool::new()))
        .await;

    let workspace = tempfile::tempdir().unwrap();
    let first = build_log(140).replace(ERROR, &format!("\x1b[31m{ERROR}\x1b[0m échec 🦀"));
    let second = first.replace("build_abcdef", "build_changed");
    let path = workspace.path().join("diagnostics.txt");
    let mut session = Session::create(None, None);
    session.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "Check the diagnostic log.".into(),
            cache_control: None,
        }],
    );
    let mut ctx = context(session.id());
    ctx.working_dir = Some(workspace.path().to_owned());
    let input =
        json!({"command":"cat diagnostics.txt", "intent":"Read compiler diagnostic fixture"});

    let mut baseline_ctx = ctx.clone();
    baseline_ctx.execution_mode = ToolExecutionMode::Direct;
    baseline_ctx.session_id = format!("{}-baseline", ctx.session_id);
    let mut receipts = Vec::new();
    let mut originals = Vec::new();
    for (i, fixture) in [&first, &second].into_iter().enumerate() {
        std::fs::write(&path, fixture).unwrap();
        ctx.tool_call_id = format!("fixture-call-{i}");
        baseline_ctx.tool_call_id = ctx.tool_call_id.clone();
        let original = registry
            .execute("bash", input.clone(), baseline_ctx.clone())
            .await
            .unwrap()
            .output;
        assert!(original.starts_with(fixture));
        let out = registry
            .execute("bash", input.clone(), ctx.clone())
            .await
            .unwrap();
        let handle = receipt_handle(&out.output).to_string();
        assert!(out.output.contains("Shell exit code: 0"), "{}", out.output);
        for line in [ERROR, LOCATION, END, EXIT, "échec 🦀"] {
            assert!(out.output.contains(line), "{}", out.output);
        }
        assert!(
            out.output
                .contains(if i == 0 { NOTE } else { "build_changed" })
        );
        assert!(!out.output.contains('\x1b'));
        assert!(!out.output.contains("fixture_unit_0001"));
        assert!(
            tool_result_for_display(session.id(), "bash", &input, &out.output) == original.as_str(),
            "Live display differs from stock Bash output"
        );

        let mut read_ctx = ctx.clone();
        read_ctx.tool_call_id = format!("read-fixture-{i}");
        let mut assembled = Vec::new();
        loop {
            let page = registry
                .execute(
                    "read_result",
                    json!({
                        "handle":handle,
                        "select":{"kind":"bytes","offset":assembled.len(),"limit":4001}
                    }),
                    read_ctx.clone(),
                )
                .await
                .unwrap()
                .structured
                .unwrap();
            assembled.extend(STANDARD.decode(page["data"].as_str().unwrap()).unwrap());
            if page["next_offset"].is_null() {
                break;
            }
        }
        assert!(
            assembled == original.as_bytes(),
            "Artifact bytes differ from stock Bash output"
        );

        session.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: ctx.tool_call_id.clone(),
                name: "bash".into(),
                input: input.clone(),
                thought_signature: None,
            }],
        );
        session.add_tool_result(
            vec![ContentBlock::ToolResult {
                tool_use_id: ctx.tool_call_id.clone(),
                content: out.output.clone(),
                is_error: None,
            }],
            71,
            None,
            None,
            None,
        );
        receipts.push((handle, out.output));
        originals.push(original);
    }

    assert_ne!(receipts[0].0, receipts[1].0);
    let session_id = session.id().to_owned();
    session.save_prepared().unwrap();
    drop(session);
    let reloaded = Session::load(&session_id).unwrap();
    let cards: Vec<_> = render_messages(&reloaded)
        .into_iter()
        .filter(|row| row.role == "tool")
        .collect();
    assert_eq!(cards.len(), 2);
    assert!(
        cards[0].content == originals[0],
        "First reopened card differs"
    );
    assert!(
        cards[1].content == originals[1],
        "Second reopened card differs"
    );
    assert!(reloaded.has_native_context_digests());

    let mut child = Session::create(None, None);
    child.inherit_messages(&reloaded).unwrap();
    assert!(child.has_native_context_digests());
    assert!(
        tool_result_for_display(child.id(), "bash", &input, &receipts[0].1) == originals[0],
        "Inherited display could not read the original"
    );
    assert_eq!(cards[1].tool_duration_ms, Some(71));
    let stored: Vec<_> = reloaded
        .iter_messages_from(0)
        .flat_map(|msg| msg.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => Some((tool_use_id.as_str(), content.as_str(), is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(stored[0], ("fixture-call-0", receipts[0].1.as_str(), &None));
    assert_eq!(stored[1], ("fixture-call-1", receipts[1].1.as_str(), &None));

    let artifact = crate::session::tool_result_dir(&session_id)
        .unwrap()
        .join(receipts[0].0.strip_prefix("result:").unwrap());
    let altered = originals[0].replace("failed", "passed");
    assert_eq!(originals[0].len(), altered.len());
    std::fs::write(&artifact, altered).unwrap();
    assert!(
        registry
            .execute(
                "read_result",
                json!({
                    "handle":receipts[0].0, "select":{"kind":"lines","limit":1}
                }),
                ctx.clone()
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("invalid result artifact content")
    );
    std::fs::remove_file(artifact).unwrap();
    let display = tool_result_for_display(&session_id, "bash", &input, &receipts[0].1);
    assert!(display.starts_with("Original tool output unavailable for this session."));
    assert!(display.contains(ERROR));
    assert!(!display.contains("result:"));
    assert!(
        crate::session::verified_context_original("different-session", &receipts[1].0, 64 * 1024)
            .is_err()
    );
}

#[tokio::test]
async fn unadvertised_disallowed_and_programmatic_readers_use_original() {
    let _home = NativeTestHome::new();
    let text = build_log(140);
    let out = ToolOutput::new(&text).with_structured(json!(text));
    let input = json!({"command":"cargo test"});
    let mut registry = registry().await;
    registry
        .register("bash".into(), Arc::new(FixtureTool("bash", out.clone())))
        .await;

    let ctx = context("p0-access-guard");
    let check = |value: ToolOutput| {
        assert_eq!(value.output, text);
        assert_eq!(value.structured, out.structured);
    };
    check(
        registry
            .clone()
            .execute("bash", input.clone(), ctx.clone())
            .await
            .unwrap(),
    );
    let mut direct = ctx.clone();
    direct.execution_mode = ToolExecutionMode::Direct;
    check(
        registry
            .execute("bash", input.clone(), direct)
            .await
            .unwrap(),
    );
    let child = ctx.for_subcall("1".into());
    check(
        registry
            .execute("bash", input.clone(), child)
            .await
            .unwrap(),
    );
    check(
        registry
            .execute_replay("bash", input.clone(), ctx.clone())
            .await
            .unwrap(),
    );

    let policy = register_session_tool_policy(
        &ctx.session_id,
        Some(["bash".into()].into()),
        Default::default(),
    );
    check(
        registry
            .execute("bash", input.clone(), ctx.clone())
            .await
            .unwrap(),
    );
    drop(policy);
    let policy = register_session_tool_policy(&ctx.session_id, None, ["read_result".into()].into());
    check(
        registry
            .execute("bash", input.clone(), ctx.clone())
            .await
            .unwrap(),
    );
    drop(policy);
    let policy = register_session_tool_policy(&ctx.session_id, None, Default::default());
    install_creation_ceiling(&ctx.session_id, Some(&["bash".into()]));
    check(
        registry
            .execute("bash", input.clone(), ctx.clone())
            .await
            .unwrap(),
    );
    drop(policy);

    registry.turn_scope = Some(Arc::new(jcode_serverless::gateway::ToolScope::Only(vec![
        "bash".into(),
    ])));
    check(
        registry
            .execute("bash", input.clone(), ctx.clone())
            .await
            .unwrap(),
    );
    registry.turn_scope = None;

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    sdk::configure(
        &ctx.session_id,
        "p0-sdk",
        crate::protocol::SessionToolConfig {
            custom: vec![crate::protocol::SessionToolDefinition {
                name: "read_result".into(),
                description: "Unrelated reader".into(),
                parameters: json!({"type":"object"}),
            }],
            ..Default::default()
        },
        tx,
    )
    .unwrap();
    check(
        registry
            .execute("bash", input.clone(), ctx.clone())
            .await
            .unwrap(),
    );
    sdk::remove_session(&ctx.session_id);

    registry
        .register(
            "read_result".into(),
            Arc::new(FixtureTool(
                "read_result",
                ToolOutput::new("unrelated reader"),
            )),
        )
        .await;
    check(
        registry
            .execute("bash", input.clone(), ctx.clone())
            .await
            .unwrap(),
    );
    registry
        .register("read_result".into(), Arc::clone(&result_artifact::READER))
        .await;

    let changed = registry.execute("bash", input, ctx).await.unwrap();
    assert!(changed.structured.is_none());
    receipt_handle(&changed.output);
}

#[tokio::test]
async fn failed_publication_leaves_the_stock_model_result() {
    let _home = NativeTestHome::new();
    let registry = registry().await;
    let ctx = context("p0-write-failure");
    let directory = crate::session::tool_result_dir(&ctx.session_id).unwrap();
    std::fs::create_dir_all(directory.parent().unwrap()).unwrap();
    std::fs::write(directory, "a file blocks creation").unwrap();
    let original = build_log(140);
    let result = execute_fixture(
        &registry,
        "bash",
        json!({"command":"cat diagnostics.txt"}),
        ToolOutput::new(&original),
        ctx,
    )
    .await;
    assert_eq!(result.output, original);
    assert!(result.structured.is_none());
}

#[test]
fn classifier_protects_short_distinct_incomplete_and_source_results() {
    let family = TokenFamily::OpenAi;
    let cap = result_artifact::INLINE_BYTES;
    let input = json!({"command":"cat diagnostics.txt"});
    let original = build_log(140);
    for (name, out) in [
        ("bash", ToolOutput::new(build_log(30))),
        (
            "bash",
            ToolOutput::new(&original).with_metadata(json!({"interrupted":true})),
        ),
        (
            "bash",
            ToolOutput::new(&original).with_metadata(json!({"exit_code":null})),
        ),
        (
            "bash",
            ToolOutput::new(&original).with_metadata(json!({"exit_code":124})),
        ),
        (
            "bash",
            ToolOutput::new(&original).with_structured(json!({"data":"distinct"})),
        ),
        (
            "bash",
            ToolOutput::new(format!(
                "{original}\n{line}\n",
                line = "émission🦀".repeat(1000)
            )),
        ),
        (
            "bash",
            ToolOutput::new(format!("{original}\n*** Begin Patch\n+fn change() {{}}")),
        ),
        (
            "bash",
            ToolOutput::new(format!(
                "{original}\nResult stored (123 bytes): {}",
                result_artifact::SAMPLE_HANDLE
            )),
        ),
        ("bash", ToolOutput::new("fn file_source() {}\n".repeat(450))),
        (
            "bash",
            ToolOutput::new("   Compiling incomplete_0001 v0.1.0\n".repeat(300)),
        ),
        (
            "bash",
            ToolOutput::new(
                ("2026-01-01 10:12:26 scheduled retry\n".to_owned()
                    + "2026-01-01 11:05:32 worker drained\n")
                    .repeat(120),
            ),
        ),
        ("read", ToolOutput::new(&original)),
        ("read_result", ToolOutput::new(&original)),
        ("mcp__vendor__build", ToolOutput::new(&original)),
    ] {
        assert!(
            Digest::from_output(name, &input, &out, family, cap).is_none(),
            "{name}"
        );
    }
    let known = ToolOutput::new(&original);
    assert!(Digest::from_output("bash", &input, &known, family, cap).is_some());
    assert!(Digest::from_output("bash", &input, &known, family, 60).is_none());
    let long = ToolOutput::new(build_log(450));
    let digest = Digest::from_output("bash", &input, &long, family, cap).unwrap();
    assert!(digest.body.contains(ERROR));
}

#[test]
fn search_and_wrappers_keep_exact_examples_and_completion() {
    let family = TokenFamily::OpenAi;
    let cap = result_artifact::INLINE_BYTES;
    let mut search = String::new();
    for index in 0..120 {
        writeln!(
            search,
            "src/dir_{}/lib.rs:{index}:    let result_{index} = fixture_needle;",
            index % 12
        )
        .unwrap();
    }
    let result = Digest::from_output(
        "bash",
        &json!({"command":"rg -n fixture_needle"}),
        &ToolOutput::new(search),
        family,
        cap,
    )
    .unwrap();
    assert!(result.body.contains("120 matching lines"));
    assert!(
        result
            .body
            .contains("src/dir_0/lib.rs:0:    let result_0 = fixture_needle;")
    );
    assert!(
        result
            .body
            .contains("src/dir_7/lib.rs:7:    let result_7 = fixture_needle;")
    );

    let log = build_log(120);
    let second = log.replace("item_abcd", "item_moved");
    let batch_out = format!(
        "--- [1] bash ---\n{log}\n\n--- [2] bash ---\n{second}\n\nCompleted: 2 succeeded, 0 failed"
    );
    let summary = jcode_session_types::CodemodeSummary {
        status: jcode_session_types::CodemodeStatus::Success,
        calls: vec![],
        calls_omitted: 0,
        report_body_bytes: None,
    };
    let batch = codemode_ledger::attach(ToolOutput::new(&batch_out), summary.clone());
    let batch_result = Digest::from_output(
        "batch",
        &json!({"tool_calls":[{"tool":"bash"},{"tool":"bash"}]}),
        &batch,
        family,
        cap,
    )
    .unwrap();
    assert!(batch_result.body.contains("src/item_abcd.rs:50:23"));
    assert!(batch_result.body.contains("src/item_moved.rs:50:23"));
    assert!(
        batch_result
            .body
            .contains("Completed: 2 succeeded, 0 failed")
    );
    assert!(
        Digest::from_output(
            "batch",
            &json!({"tool_calls":[{"tool":"read"},{"tool":"bash"}]}),
            &batch,
            family,
            cap
        )
        .is_none()
    );

    let report_body = format!("console:\n{log}\nresult: undefined\n");
    let footer = "\n[1 tool call, 0.1s]";
    let codemode = codemode_ledger::attach(
        ToolOutput::new(format!("{report_body}{footer}")),
        jcode_session_types::CodemodeSummary {
            report_body_bytes: Some(report_body.len()),
            ..summary
        },
    );
    let digest = Digest::from_output("codemode", &json!({}), &codemode, family, cap).unwrap();
    assert!(digest.body.contains(ERROR));
    assert!(digest.body.ends_with(footer));
    let mut spilled = codemode;
    spilled.output.push_str(&format!(
        "\nResult stored (20802 bytes): {}.",
        result_artifact::SAMPLE_HANDLE
    ));
    assert!(Digest::from_output("codemode", &json!({}), &spilled, family, cap).is_none());
}

#[tokio::test]
async fn actual_agentgrep_output_keeps_paths_match_lines_and_counts() {
    let _home = NativeTestHome::new();
    let workspace = tempfile::tempdir().unwrap();
    for index in 0..15 {
        std::fs::write(
            workspace.path().join(format!("fixture_{index:02}.rs")),
            format!("pub fn fixture_needle_{index}() {{ /* fixture */ }}\n").repeat(10),
        )
        .unwrap();
    }
    let mut ctx = context("p0-real-agentgrep");
    ctx.working_dir = Some(workspace.path().to_owned());
    let mut direct = ctx.clone();
    direct.execution_mode = ToolExecutionMode::Direct;
    let registry = registry().await;
    registry
        .register(
            "agentgrep".into(),
            Arc::new(crate::tool::agentgrep::AgentGrepTool::new()),
        )
        .await;
    let input = json!({"mode":"grep","query":"fixture_needle","path":".","max_regions":100,"intent":"Find fixture matches"});
    let original = registry
        .execute("agentgrep", input.clone(), direct)
        .await
        .unwrap();
    assert!(
        original.output.contains("fixture_00.rs"),
        "{}",
        original.output
    );
    let result = registry
        .execute("agentgrep", input.clone(), ctx.clone())
        .await
        .unwrap();
    assert!(
        result.output.starts_with("Context digest "),
        "No digest for {} bytes. First lines:\n{}",
        original.output.len(),
        original
            .output
            .lines()
            .take(20)
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(result.output.contains("fixture_00.rs"), "{}", result.output);
    assert!(result.output.contains("@ 1 pub fn"), "{}", result.output);
    assert!(
        result.output.contains("rendered match lines"),
        "{}",
        result.output
    );
    assert_eq!(
        tool_result_for_display(&ctx.session_id, "agentgrep", &input, &result.output),
        original.output
    );
}

#[tokio::test]
async fn effective_off_and_links_keep_stock_results() {
    let home = NativeTestHome::new();
    let mut registry = registry().await;
    let path = home.dir.path().join("config.toml");
    let original = build_log(130);
    let input = json!({"command":"cat diagnostics.txt"});
    let ctx = context("p0-config-modes");
    registry
        .register(
            "bash".into(),
            Arc::new(FixtureTool("bash", ToolOutput::new(&original))),
        )
        .await;
    for mode in ["off", "links", "digest", "fold"] {
        std::fs::write(
            &path,
            format!("[compaction]\nnative_context = \"{mode}\"\n"),
        )
        .unwrap();
        crate::config::invalidate_config_cache();
        let mut manager = CompactionManager::new();
        manager.set_budget_for_model(100_000, "openai", "gpt-5");
        registry.bind_native_context_reader(&manager);
        let result = registry
            .execute("bash", input.clone(), ctx.clone())
            .await
            .unwrap();
        if matches!(mode, "off" | "links") {
            assert_eq!(result.output, original);
        } else {
            receipt_handle(&result.output);
        }
    }
}

#[test]
fn background_diagnostics_require_finished_untruncated_bash_receipt() {
    let text = format!(
        "[task fixture · status: failed · exit: 101]\n\n{}",
        build_log(130)
    );
    let mut output = ToolOutput::new(text).with_metadata(json!({
        "task": {"status":"failed","tool_name":"bash","exit_code":101,"outcome_unknown":false},
        "truncated":false
    }));
    let input = json!({"action":"output"});
    let family = TokenFamily::OpenAi;
    let cap = result_artifact::INLINE_BYTES;
    let digest = Digest::from_output("bg", &input, &output, family, cap).unwrap();
    assert!(digest.body.contains("task fixture"));
    assert!(digest.body.contains(ERROR));
    assert!(digest.body.contains(EXIT));
    output.metadata.as_mut().unwrap()["truncated"] = true.into();
    assert!(Digest::from_output("bg", &input, &output, family, cap).is_none());
    output.metadata.as_mut().unwrap()["truncated"] = false.into();
    output.metadata.as_mut().unwrap()["task"]["status"] = "running".into();
    assert!(Digest::from_output("bg", &input, &output, family, cap).is_none());
}

#[test]
fn bash_search_digests_keep_exact_rows_and_report_exit_and_coverage() {
    let rows = (1..=120)
        .map(|line| format!("{line}:    let detail_{line} = \"fixture_needle 🦀\";"))
        .collect::<Vec<_>>();
    let numbered = rows.join("\n");
    let named = rows
        .iter()
        .map(|row| format!("src/Fixture_é.rs:{row}"))
        .collect::<Vec<_>>()
        .join("\n");
    let hint = "Tip: use \x60agentgrep\x60 for code search (regex, glob, paths_only).";
    for (command, text, first_row, has_path_note) in [
        ("rg recorded", &numbered, rows[0].clone(), true),
        (
            "rg -n fixture_needle src/",
            &named,
            format!("src/Fixture_é.rs:{}", rows[0]),
            false,
        ),
    ] {
        let body = format!("{text}\n\nExit code: 2\n\n{hint}");
        for output in [
            ToolOutput::new(&body).with_metadata(json!({"exit_code":2})),
            ToolOutput::new(&body),
        ] {
            let digest = Digest::from_output(
                "bash",
                &json!({"command":command}),
                &output,
                TokenFamily::OpenAi,
                result_artifact::INLINE_BYTES,
            )
            .unwrap();
            assert!(digest.body.contains("120 matching lines"));
            assert!(digest.body.contains("Shell exit code: 2"));
            assert!(digest.body.contains("Search coverage may be incomplete."));
            assert!(digest.body.lines().any(|line| line == first_row.as_str()));
            assert_eq!(
                digest.body.contains("The output omitted filenames."),
                has_path_note
            );
            assert!(digest.body.ends_with(hint));
        }
    }
}

#[test]
fn bash_path_lists_require_a_direct_command_and_complete_plain_rows() {
    let paths = (0..120)
        .map(|i| format!("crates/fixture-{i}/src/path_é_{i}.rs"))
        .collect::<Vec<_>>();
    let listing = paths.join("\n");
    let classify = |command, output: ToolOutput| {
        Digest::from_output(
            "bash",
            &json!({"command":command}),
            &output,
            TokenFamily::OpenAi,
            result_artifact::INLINE_BYTES,
        )
    };
    for command in [
        "rg --files recorded",
        "rg --hidden --files src",
        "git ls-files recorded",
        "git ls-files",
    ] {
        let output = ToolOutput::new(&listing).with_metadata(json!({"exit_code":0}));
        let digest = classify(command, output).unwrap();
        assert!(
            digest
                .body
                .contains("120 paths in this output. Showing 8 exact lines.")
        );
        for path in &paths[..8] {
            assert!(digest.body.lines().any(|line| line == path.as_str()));
        }
        assert!(!digest.body.contains(&paths[8]));
    }
    for (command, output) in [
        ("cat recorded", ToolOutput::new(&listing)),
        ("rg --files | cat", ToolOutput::new(&listing)),
        (
            "git ls-files --format='constant'",
            ToolOutput::new(&listing),
        ),
        (
            "rg --files",
            ToolOutput::new(format!("{listing}\nwarning: unreadable path")),
        ),
        (
            "rg --files",
            ToolOutput::new(format!("{listing}\n\nExit code: 2")),
        ),
        (
            "git ls-files",
            ToolOutput::new(&listing).with_metadata(json!({"truncated":true})),
        ),
    ] {
        assert!(classify(command, output).is_none(), "{command}");
    }
}

#[test]
fn bash_search_digests_reject_diagnostics_mixed_output_and_shell_pipelines() {
    let rows = (1..=120)
        .map(|line| format!("crates/fixture/src/file.rs:{line}:    pub fn sample_{line}() {{}}"))
        .collect::<Vec<_>>()
        .join("\n");
    let diagnostics = (1..=120)
        .map(|line| {
            format!("crates/fixture/src/file.rs:{line}:17: warning: inconsistent visibility")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let numbered = (1..=120)
        .map(|line| format!("{line}:    pub fn sample_{line}() {{}}"))
        .collect::<Vec<_>>()
        .join("\n");
    for (command, output) in [
        ("cat files.txt", ToolOutput::new(&rows)),
        ("rg -n sample | sed -n '1,100p'", ToolOutput::new(&numbered)),
        ("rg -n sample", ToolOutput::new(&diagnostics)),
        ("cargo check", ToolOutput::new(&diagnostics)),
        ("cat -n source.rs", ToolOutput::new(&numbered)),
        (
            "rg -n sample",
            ToolOutput::new(format!("{rows}\nrg: permission denied")),
        ),
        (
            "rg -n sample",
            ToolOutput::new(format!("{rows}\n{numbered}")),
        ),
        (
            "rg -n sample",
            ToolOutput::new(format!("{rows}\n@@ -1,2 +1,2 @@")),
        ),
        (
            "rg -n sample",
            ToolOutput::new(format!("{rows}\nExit code: 2")),
        ),
        (
            "rg -n sample",
            ToolOutput::new(format!("{rows}\n\nExit code: 130")),
        ),
        (
            "rg -n sample",
            ToolOutput::new(format!("{rows}\n\nExit code: 2"))
                .with_metadata(json!({"exit_code":0})),
        ),
    ] {
        assert!(
            Digest::from_output(
                "bash",
                &json!({"command":command}),
                &output,
                TokenFamily::OpenAi,
                result_artifact::INLINE_BYTES,
            )
            .is_none(),
            "{command}"
        );
    }
}

#[path = "native_context/binding_tests.rs"]
mod binding_tests;
