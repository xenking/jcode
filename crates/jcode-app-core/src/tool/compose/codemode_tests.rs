use super::*;
use crate::tool::Registry;
use std::collections::HashSet;

#[test]
fn description_is_compact_and_preserves_execution_contract() {
    let registry = Registry::empty();
    let tool = CodemodeTool::new(registry.downgrade());
    let description = tool.to_definition().description;
    for clause in [
        "async function body",
        "await/return",
        "large or repeated searches",
        "filter tools.agentgrep results",
        "tools.<name>(args)",
        "callTool(name, args)",
        "failures throw",
        "Promise.all",
        "listTools(filter?)",
        "describeTool(name)",
        "store(key, value)",
        "load(key)",
        "storedKeys()",
        "console.log",
        "No direct filesystem, network, timers, or modules",
        "64 MB heap, 30 min, 2000 tool calls",
    ] {
        assert!(description.contains(clause), "Missing contract: {clause}");
    }
    // Typed MCP results are only found if the description says where MCP tools
    // live, so this carries one sentence more than it used to.
    assert!(description.len() <= 1400);
}

/// The description is the only steering a model gets when it reads the tool
/// list, so it must name the work shapes where one script beats many calls and
/// say which tool wins for each shape. Measured over three days, models that
/// were only told the mechanics used `codemode` in 0.14% of tool calls.
#[test]
fn description_steers_toward_scripts_over_many_single_calls() {
    let registry = Registry::empty();
    let tool = CodemodeTool::new(registry.downgrade());
    let description = tool.to_definition().description;
    for clause in [
        "Reach for it when work needs several calls",
        "dependent chains",
        "loops over a previous result",
        "5+ calls",
        "summarized",
        "Prefer it over repeated single calls or `batch`",
        "`batch` for 1-10 independent calls",
        "`bash` for shell work",
    ] {
        assert!(description.contains(clause), "Missing steer: {clause}");
    }
    // The steering must come before the mechanics: a model that stops reading
    // early still has to learn when the tool is worth a turn.
    let steer_at = description.find("Reach for it when").unwrap();
    let mechanics_at = description.find("Supply an async function body").unwrap();
    assert!(steer_at < mechanics_at);
}

#[test]
fn corrupt_store_is_not_overwritten_by_a_fresh_script() {
    let _guard = crate::storage::lock_test_env();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let session = format!("codemode-corrupt-{}", uuid::Uuid::new_v4());
        let path = store_path(&session).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{broken").unwrap();
        let registry = registry().await;
        let result = registry
            .execute(
                "codemode",
                json!({"code":"store('replacement', 1); return 1;"}),
                ctx(&session),
            )
            .await;
        let after = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(result.is_err());
        assert_eq!(after, "{broken");
    });
}

#[derive(Default)]
struct JsonTool(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl Tool for JsonTool {
    fn name(&self) -> &str {
        "lookup"
    }

    fn description(&self) -> &str {
        "Return structured data for an id\nMore detail."
    }

    fn parameters_schema(&self) -> Value {
        json!({"type": "object", "properties": {"id": {"type": "number"}}})
    }

    async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolOutput> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if input["lost"] == true {
            return Err(crate::tool::remote_exec::UnknownToolOutcome::new("test").into());
        }
        let id = input["id"].as_i64().unwrap_or_default();
        Ok(ToolOutput::new(
            json!({ "id": id, "square": id * id }).to_string(),
        ))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caught_javascript_error_cannot_hide_lost_dispatch() {
    let registry = registry().await;
    let counter = Arc::new(JsonTool::default());
    registry.register("lookup".into(), counter.clone()).await;
    let error = registry
        .execute(
            "codemode",
            json!({"code": r#"
                try { await tools.lookup({lost:true}); } catch (_) {}
                try { await tools.lookup({id:2}); } catch (_) {}
                return 'done';
            "#}),
            ctx("codemode-lost-receipt"),
        )
        .await
        .err()
        .unwrap();
    assert!(
        error.is::<crate::tool::remote_exec::UnknownToolOutcome>(),
        "{error:#}"
    );
    assert_eq!(counter.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}

struct ParallelTool {
    started: tokio::sync::Barrier,
    finished: AtomicUsize,
}

#[async_trait::async_trait]
impl Tool for ParallelTool {
    fn name(&self) -> &str {
        "parallel"
    }

    fn description(&self) -> &str {
        "Reject one call while sibling receipts are pending"
    }

    fn parameters_schema(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, input: Value, _: ToolContext) -> Result<ToolOutput> {
        self.started.wait().await;
        if input["id"] == 0 {
            anyhow::bail!("invalid workspace override");
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        self.finished.fetch_add(1, Ordering::SeqCst);
        if input["lost"] == true {
            return Err(crate::tool::remote_exec::UnknownToolOutcome::new("test").into());
        }
        Ok(ToolOutput::new("done"))
    }
}

#[tokio::test]
async fn parallel_rejection_drains_siblings_and_preserves_real_receipt_loss() {
    let registry = registry().await;
    for lost in [false, true] {
        let tool = Arc::new(ParallelTool {
            started: tokio::sync::Barrier::new(5),
            finished: AtomicUsize::new(0),
        });
        registry.register("parallel".into(), tool.clone()).await;
        let code = format!(
            "return Promise.all([0,1,2,3,4].map(id => tools.parallel({{id, lost: {lost} && id === 1}})));"
        );
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            registry.execute("codemode", json!({"code":code}), ctx("codemode-parallel")),
        )
        .await
        .expect("parallel calls should settle");
        if lost {
            let error = result.unwrap_err();
            assert!(error.is::<crate::tool::remote_exec::UnknownToolOutcome>());
        } else {
            let report = result.expect("ordinary rejection is not a lost receipt");
            assert!(
                report.output.contains("invalid workspace override"),
                "{report:?}"
            );
        }
        assert_eq!(tool.finished.load(Ordering::SeqCst), 4);
    }
}

struct TextTool;

#[async_trait::async_trait]
impl Tool for TextTool {
    fn name(&self) -> &str {
        "shout"
    }

    fn description(&self) -> &str {
        "Uppercase text"
    }

    fn parameters_schema(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolOutput> {
        Ok(ToolOutput::new(
            input["text"].as_str().unwrap_or_default().to_uppercase(),
        ))
    }
}

fn ctx(session: &str) -> ToolContext {
    ToolContext {
        session_id: session.to_string(),
        message_id: "message".to_string(),
        tool_call_id: "codemode-call".to_string(),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: super::super::ToolExecutionMode::Direct,
    }
}

async fn registry() -> Registry {
    let registry = Registry::empty();
    let mut tools = registry.tools.write().await;
    tools.insert("lookup".to_string(), Arc::new(JsonTool::default()));
    tools.insert("shout".to_string(), Arc::new(TextTool));
    tools.insert(
        "codemode".to_string(),
        Arc::new(CodemodeTool::new(registry.downgrade())),
    );
    drop(tools);
    registry
}

#[tokio::test]
async fn codemode_ledger_projects_only_dispatched_calls_after_partial_wrapper_failure() {
    struct SwarmProbe(Arc<AtomicUsize>);
    #[async_trait]
    impl Tool for SwarmProbe {
        fn name(&self) -> &str {
            "swarm"
        }
        fn description(&self) -> &str {
            "test tool"
        }
        fn parameters_schema(&self) -> Value {
            json!({"type":"object"})
        }
        async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolOutput> {
            self.0.fetch_add(1, Ordering::Relaxed);
            if input["to_session"] == "fish" {
                tokio::task::yield_now().await;
                Ok(ToolOutput::new("NESTED_RESULT_SECRET"))
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "NESTED_ERROR_SECRET",
                )
                .into())
            }
        }
    }

    use jcode_session_types::{CodemodeCallStatus, CodemodeDirection};
    let registry = registry().await;
    let effects = Arc::new(AtomicUsize::new(0));
    registry
        .tools
        .write()
        .await
        .insert("swarm".into(), Arc::new(SwarmProbe(effects.clone())));
    let output = registry.execute("codemode", json!({"code":r#"
        const name = ['sw', 'arm'].join('');
        if (false) await tools.swarm({action:'broadcast', message:'not dispatched'});
        await Promise.allSettled([
            callTool(name, {action:'send', to_session:'fish', message:'Test api_key=fixture-credential'}),
            callTool(name, {action:'message', to_session:'TARGET_SECRET', message:'NESTED_INPUT_SECRET'}),
            callTool(name, 7),
            callTool('unknown_tool', {}),
        ]);
        throw Error('wrapper failed');
    "#}), ctx("session_fox_1234567890123_deadbeef")).await.unwrap();
    assert_eq!(effects.load(Ordering::Relaxed), 2);
    let summary = codemode_ledger::output_summary("codemode", &output).unwrap();
    assert_eq!(summary.status, CodemodeStatus::Error);
    assert_eq!(summary.calls.len(), 2);
    assert_eq!(summary.calls[0].tool, "swarm");
    assert_eq!(summary.calls[0].action.as_deref(), Some("message"));
    assert_eq!(summary.calls[0].actor.as_deref(), Some("fox"));
    assert_eq!(summary.calls[0].target.as_deref(), Some("fish"));
    assert_eq!(
        summary.calls[0].direction,
        Some(CodemodeDirection::Outbound)
    );
    assert_eq!(summary.calls[0].status, CodemodeCallStatus::Success);
    assert_eq!(
        summary.calls[0].preview.as_deref(),
        Some("Test api_key=[REDACTED_SECRET]")
    );
    assert!(summary.calls[0].diagnostic.is_none());
    assert_eq!(summary.calls[1].status, CodemodeCallStatus::Error);
    assert_eq!(summary.calls[1].target, None);
    assert!(summary.calls[1].preview.is_none());
    assert_eq!(
        summary.calls[1].diagnostic.as_deref(),
        Some("Permission denied")
    );
    let metadata = serde_json::to_string(&summary).unwrap();
    for secret in [
        "NESTED_INPUT_SECRET",
        "NESTED_RESULT_SECRET",
        "NESTED_ERROR_SECRET",
        "TARGET_SECRET",
        "fixture-credential",
    ] {
        assert!(!metadata.contains(secret));
    }
    assert!(!metadata.contains("unknown_tool"));
    assert!(output.output.contains("wrapper failed"));
    assert!(!output.output.contains("NESTED_RESULT_SECRET"));
    let (body, footer) = output.output.split_at(summary.report_body_bytes.unwrap());
    assert!(body.contains("wrapper failed"));
    assert!(footer.starts_with("\ncalls:\n"));
}

#[test]
fn report_body_bytes_preserves_utf8_and_footer_like_user_text() {
    let fake_footer = "Hello 🧪\n\ncalls:\n  #1 swarm ok 3ms 5B\n\n[1 tool call, 0.0s]";
    let out = jcode_codemode::RunOutput {
        result: Some(json!(fake_footer)),
        tool_calls: 1,
        ..Default::default()
    };
    let report = render_report_with_body(&out).0;
    assert_eq!(
        &report.text[..report.body_bytes],
        format!("result:\n{fake_footer}\n")
    );
    assert_eq!(&report.text[report.body_bytes..], "\n[1 tool call, 0.0s]");
}

#[tokio::test]
async fn budget_keeps_agentgrep_argument_repair_after_large_console_output() {
    let registry = registry().await;
    registry
        .register(
            "agentgrep".into(),
            Arc::new(super::super::agentgrep::AgentGrepTool::new()),
        )
        .await;
    let mut context = ctx("codemode-agentgrep-argument");
    context.working_dir = Some(std::env::current_dir().unwrap());
    let output = registry.execute("codemode", json!({
        "max_output_tokens": 512,
        "code": "console.log('🦀'.repeat(5000)); await tools.agentgrep({mode:'trace', terms:['not-a-dsl-term']});"
    }), context).await.unwrap().output;
    assert!(output.len() <= 2048, "{} bytes", output.len());
    assert!(
        output.contains("error: Error: agentgrep:") && output.contains("parameter `terms`"),
        "{output}"
    );
    assert!(output.contains("await tools.agentgrep({mode: 'trace', terms: ['subject:auth_status', 'relation:rendered']})"), "{output}");
    assert!(
        output.contains("agentgrep failed") || output.contains("1 failed"),
        "{output}"
    );
}

#[tokio::test]
async fn nested_argument_errors_show_field_and_one_runnable_example() {
    let registry = registry().await;
    registry
        .register(
            "agentgrep".into(),
            Arc::new(super::super::agentgrep::AgentGrepTool::new()),
        )
        .await;
    registry
        .register("read".into(), Arc::new(super::super::read::ReadTool::new()))
        .await;
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("Cargo.toml"), "# TODO\n").unwrap();
    let mut context = ctx("codemode-argument-examples");
    context.working_dir = Some(fixture.path().to_path_buf());
    let output = registry.execute("codemode", json!({"code": r#"
        const cases = [
          [() => tools.agentgrep({query: ['TODO']}), 'agentgrep', 'query'],
          [() => tools.read({file_path: 'Cargo.toml', limit: 'ten'}), 'read', 'limit'],
        ];
        const recovered = [];
        for (const [run, tool, field] of cases) {
          try { await run(); throw new Error('accepted malformed arguments'); }
          catch (error) {
            const message = error.message;
            if (!message.startsWith(tool + ':') || !message.includes('JSON pointer "/' + field + '"')) throw error;
            const examples = message.match(/Example: (.*)/g);
            if (examples?.length !== 1) throw error;
            const result = await eval('(async () => ' + examples[0].slice(9) + ')()');
            recovered.push([tool, String(result).includes('TODO')]);
          }
        }
        return JSON.stringify(recovered);
    "#}), context).await.unwrap().output;
    assert!(
        output.contains(r#"[["agentgrep",true],["read",true]]"#),
        "{output}"
    );
    assert!(output.contains("[4 tool calls"), "{output}");
}

#[tokio::test(flavor = "multi_thread")]
async fn codemode_exposes_only_unified_mcp_and_can_search() {
    let registry = registry().await;
    let manager = Arc::new(tokio::sync::RwLock::new(
        crate::mcp::McpManager::with_config(Default::default()),
    ));
    registry
        .register(
            "mcp".into(),
            Arc::new(
                super::super::mcp::McpManagementTool::new(manager.clone())
                    .with_registry(registry.downgrade()),
            ),
        )
        .await;
    registry
        .register(
            "mcp_search".into(),
            Arc::new(
                super::super::mcp::McpSearchTool::new(manager.clone())
                    .with_registry(registry.downgrade()),
            ),
        )
        .await;
    registry
        .register(
            "mcp_call".into(),
            Arc::new(
                super::super::mcp::McpCallTool::new(manager).with_registry(registry.downgrade()),
            ),
        )
        .await;
    let out = registry
        .execute(
            "codemode",
            json!({"code": r#"
        const names = listTools().map(t => t.name).filter(n => n.startsWith('mcp'));
        const found = await tools.mcp({action: 'search'});
        return {names, found};
    "#}),
            ctx("codemode-unified-mcp"),
        )
        .await
        .unwrap();
    assert!(out.output.contains("\"mcp\""), "{}", out.output);
    assert!(!out.output.contains("mcp_search"), "{}", out.output);
    assert!(!out.output.contains("mcp_call"), "{}", out.output);
    assert!(out.output.contains("\"found\": []"), "{}", out.output);
}

#[tokio::test(flavor = "multi_thread")]
async fn script_composes_registry_tools() {
    let registry = registry().await;
    let out = registry
        .execute(
            "codemode",
            json!({
                "code": r#"
                    const rows = await Promise.all([1, 2, 3].map((id) => tools.lookup({ id })));
                    const loud = await tools.shout({ text: "done" });
                    console.log("rows", rows.length);
                    return { total: rows.reduce((s, r) => s + r.square, 0), loud };
                "#
            }),
            ctx("codemode-compose-test"),
        )
        .await
        .expect("codemode runs");
    assert!(out.output.contains("\"total\": 14"), "{}", out.output);
    assert!(out.output.contains("\"loud\": \"DONE\""), "{}", out.output);
    assert!(out.output.contains("console:\nrows 3"), "{}", out.output);
    assert!(out.output.contains("[4 tool calls"), "{}", out.output);
}

#[tokio::test(flavor = "multi_thread")]
async fn typescript_script_runs_through_the_tool() {
    let registry = registry().await;
    // The shape `types()` prints, plus the annotations a model writes after
    // reading it: this has to reach the registry's tools, not just the parser.
    let out = registry
        .execute(
            "codemode",
            json!({
                "code": r#"
                    type LookupInput = { id: number };
                    interface LookupResult { square: number }

                    declare const tools: {
                      lookup(args: LookupInput): Promise<LookupResult>;
                      shout(args: { text: string }): Promise<any>;
                    };

                    const ids: number[] = [1, 2, 3];
                    const rows = await Promise.all(
                      ids.map((id: number) => tools.lookup({ id } as LookupInput)),
                    );
                    const total = rows.reduce((s: number, r: LookupResult) => s + r.square, 0);
                    const loud = await tools.shout<{ text: string }>({ text: "done" });
                    return { total, loud } satisfies Record<string, unknown>;
                "#
            }),
            ctx("codemode-typescript-test"),
        )
        .await
        .expect("codemode runs TypeScript");
    assert!(out.output.contains("\"total\": 14"), "{}", out.output);
    assert!(out.output.contains("\"loud\": \"DONE\""), "{}", out.output);
}

#[tokio::test(flavor = "multi_thread")]
async fn script_cannot_call_itself_or_batch() {
    let registry = registry().await;
    let out = registry
        .execute(
            "codemode",
            json!({ "code": "return listTools().map((t) => t.name);" }),
            ctx("codemode-exclusion-test"),
        )
        .await
        .expect("codemode runs");
    assert!(out.output.contains("lookup"), "{}", out.output);
    assert!(!out.output.contains("\"codemode\""), "{}", out.output);

    let err = registry
        .execute(
            "codemode",
            json!({ "code": "return await tools.codemode({ code: 'return 1' });" }),
            ctx("codemode-exclusion-test"),
        )
        .await;
    let text = match err {
        Ok(out) => out.output,
        Err(err) => err.to_string(),
    };
    assert!(text.contains("unknown tool 'codemode'"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn session_policy_applies_inside_scripts() {
    let session = "codemode-policy-test";
    crate::tool::set_session_tool_policy(session, None, HashSet::from(["shout".to_string()]));
    let registry = registry().await;
    let out = registry
        .execute(
            "codemode",
            json!({ "code": "return [listTools().map((t) => t.name), 'shout' in tools];" }),
            ctx(session),
        )
        .await;
    crate::tool::clear_session_tool_policy(session);
    let out = out.expect("codemode runs");
    assert!(!out.output.contains("\"shout\""), "{}", out.output);
    assert!(out.output.contains("false"), "{}", out.output);
}

#[tokio::test(flavor = "multi_thread")]
async fn uncaught_errors_without_side_effects_are_tool_errors() {
    let registry = registry().await;
    let err = registry
        .execute(
            "codemode",
            json!({ "code": "throw new Error('broken script')" }),
            ctx("codemode-error-test"),
        )
        .await
        .expect_err("pure failure is a tool error");
    assert!(err.to_string().contains("broken script"), "{err}");
}

#[test]
fn report_explains_console_limit_even_if_first_line_was_dropped() {
    let out = jcode_codemode::RunOutput {
        logs_truncated: true,
        ..Default::default()
    };
    let report = render_report(&out);
    assert!(
        report.contains("65536") && report.contains("console") && report.contains("smaller"),
        "{report}"
    );
}

#[test]
fn report_renders_strings_raw_and_lists_store_keys() {
    let mut store = Map::new();
    store.insert("k".into(), json!(1));
    let out = jcode_codemode::RunOutput {
        result: Some(json!("plain text")),
        tool_calls: 1,
        store,
        ..Default::default()
    };
    let report = render_report(&out);
    assert!(report.starts_with("result:\nplain text\n"), "{report}");
    assert!(report.contains("[1 tool call, "), "{report}");
    assert!(report.contains("stored: k]"), "{report}");
}

/// Nested calls go through `Registry::execute`, so the user's pre_tool gate
/// sees (and can block) each call by its real tool name. Codemode adds no
/// authority: a blocked call is a thrown error plus a `failed` receipt.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[allow(
    clippy::await_holding_lock,
    reason = "test must serialize process environment for its entire async lifetime"
)]
async fn pre_tool_hook_gates_each_nested_call() {
    use std::os::unix::fs::PermissionsExt;
    let _guard = crate::storage::lock_test_env();
    let _allow_hooks = jcode_base::hooks::TestHooksGuard::allow();
    let temp = tempfile::TempDir::new().unwrap();
    let policy = temp.path().join("policy.sh");
    let seen = temp.path().join("seen.log");
    std::fs::write(
        &policy,
        format!(
            "#!/bin/sh\ninput=$(cat)\necho \"$JCODE_HOOK_SESSION_ID $JCODE_HOOK_TOOL_NAME\" >> '{}'\ncase \"$input\" in\n  *forbidden*) echo 'shout is gated' >&2; exit 2 ;;\nesac\nexit 0\n",
            seen.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&policy, std::fs::Permissions::from_mode(0o755)).unwrap();
    let prev = jcode_env::var_os("JCODE_HOOK_PRE_TOOL");
    crate::env::set_var("JCODE_HOOK_PRE_TOOL", policy.to_string_lossy().to_string());
    crate::config::invalidate_config_cache();

    let registry = registry().await;
    let out = registry
        .execute(
            "codemode",
            json!({ "code": r#"
                const a = await tools.shout({ text: "fine" });
                let b;
                try { b = await tools.shout({ text: "forb" + "idden" }); } catch (e) { b = "blocked: " + e.message; }
                return { a, b };
            "# }),
            ctx("codemode-hook-gate"),
        )
        .await;

    match prev {
        Some(value) => crate::env::set_var("JCODE_HOOK_PRE_TOOL", value),
        None => crate::env::remove_var("JCODE_HOOK_PRE_TOOL"),
    }
    crate::config::invalidate_config_cache();

    let out = out.expect("codemode runs").output;
    assert!(out.contains("\"a\": \"FINE\""), "{out}");
    assert!(out.contains("blocked: shout:"), "{out}");
    assert!(out.contains("shout is gated"), "{out}");
    assert!(out.contains("#1 shout ok"), "{out}");
    assert!(out.contains("#2 shout failed"), "{out}");
    let seen = std::fs::read_to_string(seen).unwrap();
    // The gate saw the codemode call itself plus both nested calls, each by
    // its real tool name.
    let mine: Vec<&str> = seen
        .lines()
        .filter_map(|l| l.strip_prefix("codemode-hook-gate "))
        .collect();
    assert_eq!(mine, vec!["codemode", "shout", "shout"], "{seen}");
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_report_is_bounded_and_spilled() {
    let registry = registry().await;
    let out = registry
        .execute(
            "codemode",
            json!({ "code": "return 'x'.repeat(200000);" }),
            ctx("codemode-spill"),
        )
        .await
        .unwrap()
        .output;
    assert!(out.len() < 1000, "{}", out.len());
    assert!(out.contains("Result stored (200000 bytes)"), "{out}");
}

// Minimal MCP stdio server (newline-delimited JSON-RPC).
const MCP_SERVER: &str = r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    method = req.get('method')
    if method == 'shutdown':
        break
    if 'id' not in req:
        continue
    reply = {'jsonrpc': '2.0', 'id': req['id']}
    if method == 'initialize':
        reply['result'] = {'protocolVersion': '2024-11-05', 'capabilities': {'tools': {}},
                           'serverInfo': {'name': 'fake', 'version': '1'}}
    elif method == 'tools/list':
        reply['result'] = {'tools': [
            {'name': 'add', 'description': 'Add two numbers',
             'inputSchema': {'type': 'object', 'required': ['a', 'b'],
                             'properties': {'a': {'type': 'number'}, 'b': {'type': 'number'}}}},
            {'name': 'list-items', 'description': 'List items',
             'inputSchema': {'type': 'object', 'properties': {'n': {'type': 'integer'}}}}]}
    elif method == 'tools/call':
        p = req['params']; args = p.get('arguments') or {}
        if p['name'] == 'add':
            text = json.dumps({'sum': args['a'] + args['b']})
        else:
            text = json.dumps([{'id': i, 'big': 'y' * 1000} for i in range(args.get('n', 3))])
        reply['result'] = {'content': [{'type': 'text', 'text': text}], 'isError': False}
    else:
        reply['error'] = {'code': -32601, 'message': 'no'}
    print(json.dumps(reply), flush=True)
"#;

/// End to end through a real MCP stdio server: tools come from the cached
/// catalog (no connection until first call, i.e. lazy), appear with typed
/// declarations, and a script composes them with Promise.all while the bulky
/// intermediate data never reaches the report.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_fake_server_end_to_end() {
    if !std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("SKIP: python3 unavailable");
        return;
    }
    let server: crate::mcp::McpServerConfig = serde_json::from_value(json!({
        "command": "python3",
        "args": ["-I", "-S", "-u", "-c", MCP_SERVER],
        "shared": false,
        "timeout_secs": 10,
    }))
    .unwrap();
    let mut config = crate::mcp::McpConfig::default();
    config.servers.insert("fake".into(), server);
    let manager = Arc::new(tokio::sync::RwLock::new(
        crate::mcp::McpManager::with_config(config),
    ));
    let catalog: Vec<(String, crate::mcp::McpToolDef)> = vec![
        (
            "fake".into(),
            crate::mcp::McpToolDef {
                name: "add".into(),
                description: Some("Add two numbers".into()),
                input_schema: json!({"type": "object", "required": ["a", "b"],
                    "properties": {"a": {"type": "number"}, "b": {"type": "number"}}}),
                ..Default::default()
            },
        ),
        (
            "fake".into(),
            crate::mcp::McpToolDef {
                name: "list-items".into(),
                description: Some("List items".into()),
                input_schema: json!({"type": "object", "properties": {"n": {"type": "integer"}}}),
                ..Default::default()
            },
        ),
    ];
    let registry = registry().await;
    registry
        .reconcile_mcp_tools(crate::mcp::create_mcp_tools_from_cached_many(
            &catalog,
            manager.clone(),
        ))
        .await;
    assert!(
        !manager.read().await.has_connections().await,
        "schema must be lazy"
    );

    let out = registry
        .execute(
            "codemode",
            json!({ "code": r#"
                const names = listTools('mcp__fake').map(t => t.name).sort();
                const decl = types('mcp__fake');
                const [items, s1, s2] = await Promise.all([
                    tools.mcp__fake__list_items({ n: 50 }),
                    tools.mcp__fake__add({ a: 2, b: 3 }),
                    tools.mcp__fake__add({ a: 10, b: 20 }),
                ]);
                const local = await tools.lookup({ id: s1.sum });
                return {
                    names,
                    typed: decl.includes("mcp__fake__add(args: McpFakeAddInput)") && decl.includes("a: number;"),
                    count: items.length,
                    total: s1.sum + s2.sum,
                    square: local.square,
                };
            "# }),
            ctx("codemode-mcp-e2e"),
        )
        .await
        .expect("codemode runs")
        .output;
    manager.read().await.disconnect_all().await;
    assert!(out.contains("\"typed\": true"), "{out}");
    assert!(out.contains("\"count\": 50"), "{out}");
    assert!(out.contains("\"total\": 35"), "{out}");
    assert!(out.contains("\"square\": 25"), "{out}");
    assert!(out.contains("mcp__fake__add ok"), "{out}");
    assert!(out.contains("[4 tool calls"), "{out}");
    // 50KB of item payload stayed inside the VM.
    assert!(!out.contains("yyyyyyyyyy"), "{out}");
    assert!(out.len() < 4_000, "{}", out.len());
}

struct LateMcpTool;

#[async_trait::async_trait]
impl Tool for LateMcpTool {
    fn name(&self) -> &str {
        "ping"
    }

    fn mcp_identity(&self) -> Option<(&str, &str)> {
        Some(("late", "ping"))
    }

    fn description(&self) -> &str {
        "Ping"
    }

    fn parameters_schema(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _input: Value, _ctx: ToolContext) -> Result<ToolOutput> {
        Ok(ToolOutput::new("pong"))
    }
}

/// A server that was never listed has nothing cached, so its tools only exist
/// once its first connection finishes. A script that starts in that window
/// waits for it instead of reporting an empty catalog.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_waits_for_a_never_listed_server_that_is_still_connecting() {
    let registry = registry().await;
    registry.mark_mcp_connecting(["late".to_string()]);
    let publisher = registry.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        publisher
            .refresh_connected_mcp_server(
                vec![("mcp__late__ping".into(), Arc::new(LateMcpTool))],
                "late",
            )
            .await;
        publisher.mark_mcp_settled("late");
    });
    let started = std::time::Instant::now();
    let out = registry
        .execute(
            "codemode",
            json!({ "code": "return [listTools('mcp__late').length, await tools.mcp__late__ping({})];" }),
            ctx("cold-server"),
        )
        .await
        .unwrap()
        .output;
    assert!(out.contains('1') && out.contains("pong"), "{out}");
    assert!(started.elapsed() >= Duration::from_millis(250));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_fails_to_connect_does_not_stall_scripts() {
    let registry = registry().await;
    registry.mark_mcp_connecting(["down".to_string()]);
    let publisher = registry.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        publisher.mark_mcp_settled("down");
    });
    let started = std::time::Instant::now();
    let out = registry
        .execute(
            "codemode",
            json!({ "code": "return listTools('mcp__down').length;" }),
            ctx("down-server"),
        )
        .await
        .unwrap()
        .output;
    assert!(out.contains('0'), "{out}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_warm_session_never_waits() {
    let registry = registry().await;
    // Cached tools are already advertised, so a connecting server with tools
    // is not "cold".
    registry
        .reconcile_mcp_tools(vec![("mcp__late__ping".into(), Arc::new(LateMcpTool))])
        .await;
    registry.mark_mcp_connecting(["late".to_string()]);
    let started = std::time::Instant::now();
    registry
        .wait_for_cold_mcp_servers(Duration::from_secs(30))
        .await;
    assert!(started.elapsed() < Duration::from_secs(1));
}

/// The report budget only sizes model-visible output. Out-of-range values run
/// at the nearest bound instead of rejecting the script.
#[tokio::test]
async fn out_of_range_output_budget_is_clamped_not_rejected() {
    let registry = registry().await;
    let code = "console.log('🦀'.repeat(5000)); return 'done';";
    let floor = registry
        .execute(
            "codemode",
            json!({"max_output_tokens": 400, "code": code}),
            ctx("codemode-budget-floor"),
        )
        .await
        .expect("a low budget runs at the minimum")
        .output;
    assert!(floor.len() <= 2048, "{} bytes", floor.len());
    for tokens in [-5, 0] {
        let clamped = registry
            .execute(
                "codemode",
                json!({"max_output_tokens": tokens, "code": code}),
                ctx("codemode-budget-negative"),
            )
            .await
            .expect("a non-positive budget runs at the minimum")
            .output;
        assert!(clamped.len() <= 2048, "{tokens}: {} bytes", clamped.len());
    }
    registry
        .execute(
            "codemode",
            json!({"max_output_tokens": 1_000_000, "code": "return 'ok';"}),
            ctx("codemode-budget-ceiling"),
        )
        .await
        .expect("a high budget runs at the maximum");
    let wrong_type = registry
        .execute(
            "codemode",
            json!({"max_output_tokens": "many", "code": "return 'ok';"}),
            ctx("codemode-budget-type"),
        )
        .await;
    assert!(
        wrong_type.is_err(),
        "a non-integer budget is still rejected"
    );
}
