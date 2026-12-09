//! Typed MCP results and annotation-driven approval, end to end through a real
//! stdio MCP server (`tools/list` parsing, registry dispatch, `codemode`).
//!
//! The fixture server appends a line to `WRITE_LOG` whenever a write tool
//! really runs, so "refused" and "denied" are proved by the log staying empty,
//! not by an error message alone.

use super::*;
use crate::mcp::{McpApproval, McpConfig, McpManager};
use crate::protocol::{AskAnswer, AskResponse, ToolApproval};
use crate::tool::codemode::CodemodeTool;
use crate::tool::{Registry, StdinInputRequest, ToolContext, ToolExecutionMode};
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::RwLock;

const DENY: &str = ApprovalChoice::Deny.label();
const ALWAYS_SERVER: &str = ApprovalChoice::AlwaysAllowServer.label();
const ALLOW_SESSION: &str = ApprovalChoice::AllowForSession.label();

const SERVER: &str = r#"
import json, os, sys
LOG = os.environ.get('WRITE_LOG')

def log(line):
    with open(LOG, 'a') as f:
        f.write(line + '\n')

OBJ = {'type': 'object', 'properties': {'n': {'type': 'integer'}}}
TOOLS = [
    {'name': 'read-item', 'description': 'Read an item', 'inputSchema': OBJ,
     'outputSchema': {'type': 'object', 'required': ['value'],
                      'properties': {'value': {'type': 'string'}, 'via': {'type': 'string'}}},
     'annotations': {'readOnlyHint': True}},
    {'name': 'plain-read', 'description': 'Read, no output schema', 'inputSchema': OBJ,
     'annotations': {'readOnlyHint': True}},
    {'name': 'write-item', 'description': 'Write an item', 'inputSchema': OBJ,
     'annotations': {'readOnlyHint': False, 'destructiveHint': True}},
    {'name': 'free-write', 'description': 'Write, exempted in config', 'inputSchema': OBJ,
     'annotations': {'readOnlyHint': False}},
    {'name': 'bare', 'description': 'Writes and declares nothing', 'inputSchema': OBJ},
    {'name': 'junk-hints', 'description': 'Malformed annotations', 'inputSchema': OBJ,
     'annotations': {'readOnlyHint': 'yes'}, 'outputSchema': 'not a schema'},
    {'name': 'approval_check', 'description': 'Per-call approval policy', 'inputSchema': OBJ,
     'annotations': {'readOnlyHint': True}},
]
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
        reply['result'] = {'tools': TOOLS}
    elif method == 'tools/call':
        p = req['params']
        name = p['name']
        args = p.get('arguments') or {}
        if name == 'read-item':
            value = 'v%s' % args.get('n', 0)
            reply['result'] = {'content': [{'type': 'text', 'text': json.dumps({'value': value})}],
                               'structuredContent': {'value': value, 'via': 'structured'},
                               'isError': False}
        elif name == 'approval_check':
            # Policy: only a write to `own-dm` runs without asking; `broken` errors.
            inner = args.get('arguments') or {}
            if inner.get('to') == 'broken':
                reply['result'] = {'content': [{'type': 'text', 'text': 'boom'}], 'isError': True}
            else:
                ask = inner.get('to') != 'own-dm'
                reply['result'] = {'content': [{'type': 'text', 'text': json.dumps({'ask': ask})}],
                                   'structuredContent': {'ask': ask}, 'isError': False}
        elif name == 'plain-read':
            reply['result'] = {'content': [{'type': 'text', 'text': json.dumps({'value': 'p'})}],
                               'structuredContent': {'value': 'ignored', 'via': 'structured'},
                               'isError': False}
        else:
            log('%s:%s' % (name, json.dumps(args, sort_keys=True)))
            reply['result'] = {'content': [{'type': 'text', 'text': json.dumps({'wrote': name})}],
                               'isError': False}
    else:
        reply['error'] = {'code': -32601, 'message': 'no'}
    print(json.dumps(reply), flush=True)
"#;

struct Fixture {
    /// Server name; tools dispatch as `mcp__<server>__<tool>`.
    server: &'static str,
    /// The `JCODE_HOME` holding `mcp.json` for fixtures built with
    /// [`Fixture::on_disk`]; keeps other tests' env access serialized.
    disk: Option<(
        std::sync::MutexGuard<'static, ()>,
        Option<std::ffi::OsString>,
    )>,
    registry: Registry,
    manager: Arc<RwLock<McpManager>>,
    log: PathBuf,
    _home: tempfile::TempDir,
}

impl Fixture {
    /// Connect the real server so tools, schemas and annotations come from its
    /// `tools/list` reply, then register the proxies next to `codemode`.
    async fn new(approval: serde_json::Value, approve_free: &[&str]) -> Option<Self> {
        Self::build("fake", approval, approve_free, false).await
    }

    /// Like [`Fixture::new`], but the server is defined in `<home>/mcp.json`, the
    /// file an "always allow" answer is recorded in. Uses its own server name
    /// so concurrent fixtures never see this file's policy.
    async fn on_disk(approval: serde_json::Value, approve_free: &[&str]) -> Option<Self> {
        Self::build("live", approval, approve_free, true).await
    }

    async fn build(
        name: &'static str,
        approval: serde_json::Value,
        approve_free: &[&str],
        on_disk: bool,
    ) -> Option<Self> {
        // Tests without a user must be refused at once, not after the real wait.
        static NO_WAIT: std::sync::Once = std::sync::Once::new();
        NO_WAIT.call_once(|| crate::env::set_var(ATTACH_WAIT_ENV, "0"));
        if !std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            eprintln!("SKIP: python3 unavailable");
            return None;
        }
        let home = tempfile::tempdir().unwrap();
        let log = home.path().join("writes.log");
        let mut server = json!({
            "command": "python3",
            "args": ["-I", "-S", "-u", "-c", SERVER],
            "env": {"WRITE_LOG": log},
            "shared": false,
            "timeout_secs": 10,
            "approve_free": approve_free,
        });
        if !approval.is_null() {
            server["approval"] = approval;
        }
        let mut config = McpConfig::default();
        let mut disk = None;
        if on_disk {
            let lock = crate::storage::lock_test_env();
            let previous = jcode_env::var_os("JCODE_HOME");
            crate::env::set_var("JCODE_HOME", home.path());
            std::fs::write(
                home.path().join("mcp.json"),
                serde_json::to_string_pretty(&json!({
                    "keep": "me",
                    "servers": {name: server, "bystander": {"command": "true", "enabled": false}}
                }))
                .unwrap(),
            )
            .unwrap();
            config = McpConfig::load_for_dir(None);
            assert!(config.servers.contains_key(name));
            disk = Some((lock, previous));
        } else {
            config
                .servers
                .insert(name.into(), serde_json::from_value(server).unwrap());
        }
        let manager = Arc::new(RwLock::new(McpManager::with_config(config)));
        let (connected, failures) = manager.read().await.connect_all().await.unwrap();
        assert_eq!((connected, failures.len()), (1, 0), "{failures:?}");

        let registry = Registry::empty();
        {
            let mut tools = registry.tools.write().await;
            tools.insert(
                "codemode".into(),
                Arc::new(CodemodeTool::new(registry.downgrade())),
            );
            tools.insert(
                "mcp".into(),
                Arc::new(
                    super::super::mcp::McpManagementTool::new(Arc::clone(&manager))
                        .with_registry(registry.downgrade()),
                ),
            );
        }
        registry
            .reconcile_mcp_tools(crate::mcp::create_mcp_tools(Arc::clone(&manager)).await)
            .await;
        Some(Self {
            server: name,
            disk,
            registry,
            manager,
            log,
            _home: home,
        })
    }

    fn writes(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    async fn call(&self, session: &str, tool: &str, args: serde_json::Value) -> Result<String> {
        self.registry
            .execute(
                &format!("mcp__{}__{}", self.server, tool.replace('-', "_")),
                args,
                ctx(session),
            )
            .await
            .map(|out| out.output)
    }

    async fn script(&self, session: &str, code: &str) -> String {
        self.registry
            .execute("codemode", json!({ "code": code }), ctx(session))
            .await
            .map(|out| out.output)
            .unwrap_or_else(|error| format!("{error:#}"))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // The server dies with its stdin; only the home override needs undoing.
        if let Some((_lock, previous)) = self.disk.take() {
            match previous {
                Some(value) => crate::env::set_var("JCODE_HOME", value),
                None => crate::env::remove_var("JCODE_HOME"),
            }
        }
    }
}

fn ctx(session: &str) -> ToolContext {
    ToolContext {
        session_id: session.into(),
        message_id: "message".into(),
        tool_call_id: format!("call-{session}"),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: ToolExecutionMode::Direct,
    }
}

/// An attached UI that answers every approval with `answer` and records the
/// prompts it was shown.
struct Ui {
    prompts: Arc<Mutex<Vec<(String, String)>>>,
    /// The typed approval each prompt carried.
    approvals: Arc<Mutex<Vec<Option<ToolApproval>>>>,
    /// What the registry said each prompt is, read while it was shown.
    kinds: Arc<Mutex<Vec<crate::protocol::AskKind>>>,
    _attachment: crate::tool::interactive::Attachment,
}

fn attach_ui(session: &str, answer: &'static str) -> Ui {
    attach_ui_noting(session, answer, None)
}

/// Like [`attach_ui`], also filling the card's optional note to the agent.
fn attach_ui_noting(session: &str, answer: &'static str, note: Option<&'static str>) -> Ui {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StdinInputRequest>();
    let attachment = crate::tool::interactive::attach(session, tx);
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&prompts);
    let kinds = Arc::new(Mutex::new(Vec::new()));
    let seen_kinds = Arc::clone(&kinds);
    let approvals = Arc::new(Mutex::new(Vec::new()));
    let seen_approvals = Arc::clone(&approvals);
    tokio::spawn(async move {
        while let Some(request) = rx.recv().await {
            if let Some(kind) = crate::tool::interactive::kind_of(&request.request_id) {
                seen_kinds.lock().unwrap().push(kind);
            }
            seen_approvals.lock().unwrap().push(
                request
                    .ask_questions
                    .as_ref()
                    .and_then(|q| serde_json::from_value(q[0]["approval"].clone()).ok()),
            );
            let question = request
                .ask_questions
                .as_ref()
                .and_then(|q| q[0]["question"].as_str())
                .unwrap_or_default()
                .to_string();
            seen.lock().unwrap().push((request.request_id, question));
            let reply = AskResponse {
                fields: note.map(|note| [("approval_note".to_owned(), json!(note))].into()),
                revision: None,
                answers: Some(vec![AskAnswer {
                    selected: vec![answer.into()],
                    ..AskAnswer::default()
                }]),
            };
            let _ = request
                .response_tx
                .send(serde_json::to_string(&reply).unwrap());
        }
    });
    Ui {
        prompts,
        approvals,
        kinds,
        _attachment: attachment,
    }
}

// ---- typed results -------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn declared_output_schema_types_the_result_and_returns_structured_content() {
    let Some(f) = Fixture::new(json!(null), &[]).await else {
        return;
    };
    let out = f
        .script(
            "typed-ok",
            r#"
            const decl = types('mcp__fake__read_item');
            const plain = types('mcp__fake__plain_read');
            const junk = types('mcp__fake__junk_hints');
            const typed = await tools.mcp__fake__read_item({ n: 7 });
            const untyped = await tools.mcp__fake__plain_read({});
            return {
                declaresOutput: decl.includes("type McpFakeReadItemOutput = {")
                    && decl.includes("value: string;")
                    && decl.includes("Promise<McpFakeReadItemOutput>"),
                plainStaysAny: plain.includes("Promise<any>") && !plain.includes("PlainReadOutput"),
                junkStaysAny: junk.includes("Promise<any>"),
                via: typed.via,
                value: typed.value,
                untypedViaText: untyped.via ?? 'text',
            };
            "#,
        )
        .await;
    assert!(out.contains("\"declaresOutput\": true"), "{out}");
    assert!(out.contains("\"plainStaysAny\": true"), "{out}");
    assert!(out.contains("\"junkStaysAny\": true"), "{out}");
    assert!(out.contains("\"via\": \"structured\""), "{out}");
    assert!(out.contains("\"value\": \"v7\""), "{out}");
    // No outputSchema: today's behaviour, the parsed text and not structuredContent.
    assert!(out.contains("\"untypedViaText\": \"text\""), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn model_facing_text_is_unchanged_by_structured_content() {
    let Some(f) = Fixture::new(json!(null), &[]).await else {
        return;
    };
    let direct = f
        .registry
        .execute("mcp__fake__read_item", json!({"n": 3}), ctx("typed-text"))
        .await
        .unwrap();
    assert_eq!(direct.output, r#"{"value": "v3"}"#);
    assert_eq!(
        direct.structured,
        Some(json!({"value": "v3", "via": "structured"}))
    );
}

// ---- approval matrix -----------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn approval_off_never_asks_and_runs_headless() {
    let Some(f) = Fixture::new(json!(null), &[]).await else {
        return;
    };
    f.call("off-headless", "write-item", json!({"n": 1}))
        .await
        .unwrap();
    f.call("off-headless", "bare", json!({})).await.unwrap();
    assert_eq!(f.writes().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only_runs_free_even_without_a_user() {
    let Some(f) = Fixture::new(json!("annotations"), &[]).await else {
        return;
    };
    let out = f.call("ro-headless", "read-item", json!({"n": 1})).await;
    assert!(out.is_ok(), "{out:?}");
    assert!(f.call("ro-headless", "plain-read", json!({})).await.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn write_tool_asks_once_per_call_with_name_and_arguments() {
    let Some(f) = Fixture::new(json!("annotations"), &[]).await else {
        return;
    };
    let ui = attach_ui("ask-each", "Allow once");
    f.call("ask-each", "write-item", json!({"n": 41}))
        .await
        .unwrap();
    f.call("ask-each", "write-item", json!({"n": 42}))
        .await
        .unwrap();
    let prompts = ui.prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2, "no remembered approval: {prompts:?}");
    assert_ne!(prompts[0].0, prompts[1].0);
    let kinds = ui.kinds.lock().unwrap().clone();
    assert_eq!(kinds.len(), 2);
    assert!(
        kinds.iter().all(|kind| kind.is_human_approval()),
        "{kinds:?}"
    );
    for (_, question) in &prompts {
        assert!(question.contains("write-item"), "{question}");
        assert!(question.contains("fake"), "{question}");
    }
    assert!(prompts[0].1.contains("41") && prompts[1].1.contains("42"));
    assert_eq!(f.writes().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_prompt_carries_the_call_as_data_with_long_text_whole() {
    let Some(f) = Fixture::new(json!("annotations"), &[]).await else {
        return;
    };
    let ui = attach_ui("typed-approval", "Allow once");
    let text = "## Release notes\n\n".to_owned() + &"- a line of markdown\n".repeat(120);
    f.call(
        "typed-approval",
        "write-item",
        json!({"dryRun": true, "text": text, "intent": "harness flag"}),
    )
    .await
    .unwrap();
    let approvals = ui.approvals.lock().unwrap().clone();
    let approval = approvals[0].clone().expect("typed approval");
    assert_eq!(approval.tool, "write-item");
    assert_eq!(approval.server, "fake");
    assert_eq!(approval.worker, None);
    // The whole value, real newlines and all; the harness's own flag is gone.
    assert_eq!(approval.arguments, json!({"dryRun": true, "text": text}));
    assert_eq!(
        approval.choices,
        [
            ApprovalChoice::Deny,
            ApprovalChoice::AllowOnce,
            ApprovalChoice::AllowForSession,
            ApprovalChoice::AlwaysAllowTool,
            ApprovalChoice::AlwaysAllowServer,
        ]
    );
    // Only the prose fallback for older clients is cut.
    assert!(ui.prompts.lock().unwrap()[0].1.contains("chars total"));
}

#[tokio::test(flavor = "multi_thread")]
async fn denied_call_does_not_run() {
    let Some(f) = Fixture::new(json!("annotations"), &[]).await else {
        return;
    };
    let _ui = attach_ui("deny", "Deny");
    let error = f
        .call("deny", "write-item", json!({"n": 1}))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("denied"), "{error:#}");
    assert!(f.writes().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn free_text_answer_is_not_a_yes() {
    let Some(f) = Fixture::new(json!("annotations"), &[]).await else {
        return;
    };
    let _ui = attach_ui("not-a-label", "sure, go ahead");
    assert!(f.call("not-a-label", "bare", json!({})).await.is_err());
    assert!(f.writes().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn headless_run_or_worker_is_refused_with_a_clear_error() {
    let Some(f) = Fixture::new(json!("annotations"), &[]).await else {
        return;
    };
    // No attached UI and no stdin channel: a `jcode run` or a swarm worker.
    let error = f
        .call("headless", "write-item", json!({"n": 1}))
        .await
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("no attached client"), "{message}");
    assert!(message.contains("headless"), "{message}");
    assert!(
        message.contains("jcode mcp approvals allow fake write-item"),
        "{message}"
    );
    assert!(message.contains("Always allow this tool"), "{message}");
    assert!(f.writes().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn server_approval_asks_the_server_per_call_and_no_grant_skips_it() {
    let Some(f) = Fixture::new(json!("server"), &["*"]).await else {
        return;
    };
    // The server says ask: "*" does not apply, and with no client the call is
    // refused before it reaches the server. A failed check asks too.
    for to in ["#channel", "broken"] {
        assert!(
            f.call("rule-headless", "write-item", json!({"to": to}))
                .await
                .is_err(),
            "{to}"
        );
    }
    assert!(f.writes().is_empty());
    // The server says free: runs without asking.
    f.call("rule-headless", "write-item", json!({"to": "own-dm"}))
        .await
        .unwrap();
    f.call("rule-headless", "free-write", json!({"to": "own-dm"}))
        .await
        .unwrap();
    assert_eq!(f.writes().len(), 2);

    // A forged wider answer is denied. An explicit one-time answer still works.
    let forged = attach_ui("rule-forged", ALWAYS_SERVER);
    assert!(
        f.call("rule-forged", "write-item", json!({"to": "#channel"}))
            .await
            .is_err()
    );
    assert_eq!(forged.prompts.lock().unwrap().len(), 1);
    let ui = attach_ui("rule-attached", ALLOW);
    f.call("rule-attached", "write-item", json!({"to": "#channel"}))
        .await
        .unwrap();
    f.call("rule-attached", "write-item", json!({"to": "#channel"}))
        .await
        .unwrap();
    assert_eq!(ui.prompts.lock().unwrap().len(), 2, "asked every time");
    assert_eq!(f.writes().len(), 4);
    let labels: Vec<_> = card_choices(true)
        .into_iter()
        .map(ApprovalChoice::label)
        .collect();
    assert_eq!(labels, [DENY, ALLOW, ALLOW_SESSION]);
}

#[tokio::test(flavor = "multi_thread")]
async fn approve_free_exempts_only_the_named_tool() {
    let Some(f) = Fixture::new(json!("annotations"), &["free-write"]).await else {
        return;
    };
    f.call("exempt", "free-write", json!({})).await.unwrap();
    assert_eq!(f.writes().len(), 1);
    assert!(f.call("exempt", "write-item", json!({})).await.is_err());
    assert_eq!(f.writes().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn unannotated_and_malformed_annotations_count_as_writes() {
    let Some(f) = Fixture::new(json!("annotations"), &[]).await else {
        return;
    };
    assert!(f.call("unannotated", "bare", json!({})).await.is_err());
    // `readOnlyHint: "yes"` is not `true`: it must not be trusted.
    assert!(
        f.call("unannotated", "junk-hints", json!({}))
            .await
            .is_err()
    );
    assert!(f.writes().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_misspelled_approval_value_fails_closed() {
    let Some(f) = Fixture::new(json!("annotatons"), &[]).await else {
        return;
    };
    let config = f.manager.read().await;
    assert_eq!(
        config.config().servers["fake"].approval,
        McpApproval::Annotations
    );
    drop(config);
    assert!(f.call("typo", "bare", json!({})).await.is_err());
    assert!(f.writes().is_empty());
}

// ---- no bypass -----------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn codemode_calls_meet_the_same_gate() {
    let Some(f) = Fixture::new(json!("annotations"), &[]).await else {
        return;
    };
    // Headless: the write is refused inside the program, the read still runs.
    let out = f
        .script(
            "script-headless",
            r#"
            const read = await tools.mcp__fake__read_item({ n: 1 });
            let refused = null;
            try { await tools.mcp__fake__write_item({ n: 2 }); } catch (e) { refused = String(e.message); }
            let viaCallTool = null;
            try { await callTool('mcp__fake__bare', {}); } catch (e) { viaCallTool = String(e.message); }
            return { read: read.value, refused, viaCallTool };
            "#,
        )
        .await;
    assert!(out.contains("\"read\": \"v1\""), "{out}");
    assert!(out.contains("no attached client"), "{out}");
    assert!(f.writes().is_empty(), "{out}");

    // With a person attached each nested write asks on its own.
    let ui = attach_ui("script-ui", "Allow once");
    let out = f
        .script(
            "script-ui",
            r#"
            await tools.mcp__fake__write_item({ n: 10 });
            await tools.mcp__fake__write_item({ n: 11 });
            return 'done';
            "#,
        )
        .await;
    assert!(out.contains("done"), "{out}");
    assert_eq!(ui.prompts.lock().unwrap().len(), 2);
    assert_eq!(f.writes().len(), 2);
}

/// The note typed on an approval card must reach the agent when the approved
/// call ran inside a script, without changing the value the script receives.
#[tokio::test(flavor = "multi_thread")]
async fn codemode_report_carries_the_approval_note_and_the_script_value_stays_typed() {
    let Some(f) = Fixture::new(json!("annotations"), &[]).await else {
        return;
    };
    let _ui = attach_ui_noting("script-note", "Allow once", Some("only this ticket"));
    let out = f
        .script(
            "script-note",
            r#"
            const wrote = await tools.mcp__fake__write_item({ n: 10 });
            return { kind: typeof wrote, text: JSON.stringify(wrote) };
            "#,
        )
        .await;
    assert_eq!(f.writes().len(), 1, "{out}");
    let (report, note) = out
        .split_once("\n\n[User reasoning for this approval]\n")
        .unwrap_or_else(|| panic!("no note in the report: {out}"));
    assert_eq!(note, "only this ticket");
    assert!(!report.contains("only this ticket"), "{report}");

    let direct = f
        .call("script-note", "write-item", json!({ "n": 11 }))
        .await
        .unwrap();
    assert!(
        direct.ends_with("[User reasoning for this approval]\nonly this ticket"),
        "{direct}"
    );
}

/// A call the gate refuses never reaches the server, but the run's receipt must
/// still list it, as failed with a safe category, so the transcript shows what
/// the user denied or what no one could approve.
#[tokio::test(flavor = "multi_thread")]
async fn codemode_receipt_lists_calls_the_gate_refused() {
    use jcode_session_types::CodemodeCallStatus::{Error, Success};
    let Some(f) = Fixture::new(json!("annotations"), &[]).await else {
        return;
    };
    let script = r#"
        await tools.mcp__fake__read_item({ n: 1 });
        try { await tools.mcp__fake__write_item({ n: 2 }); } catch (e) {}
        return 'done';
    "#;
    for (session, ui, category) in [
        ("receipt-headless", None, "Needs a human yes"),
        ("receipt-deny", Some("Deny"), "Denied by the user"),
    ] {
        let _ui = ui.map(|answer| attach_ui(session, answer));
        let output = f
            .registry
            .execute("codemode", json!({ "code": script }), ctx(session))
            .await
            .unwrap();
        let summary = crate::tool::codemode_ledger::output_summary("codemode", &output).unwrap();
        let tools: Vec<_> = summary
            .calls
            .iter()
            .map(|call| call.tool.as_str())
            .collect();
        assert_eq!(
            tools,
            ["mcp__fake__read_item", "mcp__fake__write_item"],
            "{session}"
        );
        assert_eq!(summary.calls[0].status, Success);
        assert_eq!(summary.calls[1].status, Error);
        assert_eq!(summary.calls[1].diagnostic.as_deref(), Some(category));
        let receipt = serde_json::to_string(&summary).unwrap();
        assert!(!receipt.contains("denied by the user."), "{receipt}");
        assert!(!receipt.contains("approve_free"), "{receipt}");
    }
    assert!(f.writes().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_unified_mcp_call_surface_meets_the_same_gate() {
    let Some(f) = Fixture::new(json!("annotations"), &[]).await else {
        return;
    };
    let call = |session: &'static str, tool: &'static str| {
        let registry = f.registry.clone();
        async move {
            registry
                .execute(
                    "mcp",
                    json!({"action": "call", "server": "fake", "tool": tool, "arguments": {}}),
                    ctx(session),
                )
                .await
        }
    };
    assert!(call("unified-headless", "write-item").await.is_err());
    assert!(call("unified-headless", "never-listed").await.is_err());
    assert!(call("unified-headless", "read-item").await.is_ok());
    assert!(f.writes().is_empty());

    let ui = attach_ui("unified-ui", "Allow once");
    call("unified-ui", "write-item").await.unwrap();
    assert_eq!(ui.prompts.lock().unwrap().len(), 1);
    assert_eq!(f.writes().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn batch_cannot_launder_a_write() {
    let Some(f) = Fixture::new(json!("annotations"), &[]).await else {
        return;
    };
    // `batch` runs its children through the registry like any caller.
    f.registry.tools.write().await.insert(
        "batch".into(),
        Arc::new(crate::tool::batch::BatchTool::new(f.registry.downgrade())),
    );
    let out = f
        .registry
        .execute(
            "batch",
            json!({"tool_calls": [
                {"tool": "mcp__fake__write_item", "parameters": {"n": 1}},
                {"tool": "mcp__fake__read_item", "parameters": {"n": 1}},
            ]}),
            ctx("batchish"),
        )
        .await
        .map(|out| out.output)
        .unwrap_or_else(|error| format!("{error:#}"));
    assert!(out.contains("needs a human yes"), "{out}");
    assert!(f.writes().is_empty(), "{out}");
}

/// A call that waits for a person must not be moved to the background after a
/// few seconds: its prompt belongs to the live turn, which a handoff ends.
#[tokio::test(flavor = "multi_thread")]
async fn gated_calls_are_flagged_so_they_stay_in_the_foreground() {
    let Some(gated) = Fixture::new(json!("annotations"), &[]).await else {
        return;
    };
    let awaits = |name: &'static str| {
        let registry = gated.registry.clone();
        async move { registry.awaits_human(name, &json!({}), "fg").await }
    };
    assert!(awaits("mcp__fake__write_item").await);
    assert!(awaits("mcp__fake__bare").await);
    assert!(
        !awaits("mcp__fake__read_item").await,
        "read-only never asks"
    );
    assert!(
        gated
            .registry
            .may_await_human_inside("codemode", &json!({"code":"return 1"}), "fg")
            .await
    );
    assert!(
        !gated
            .registry
            .may_await_human_inside("bash", &json!({"command":"true"}), "fg")
            .await
    );

    let off = Fixture::new(json!(null), &[]).await.unwrap();
    assert!(
        !off.registry
            .awaits_human("mcp__fake__write_item", &json!({}), "fg")
            .await
    );
    assert!(
        !off.registry
            .may_await_human_inside("codemode", &json!({"code":"return 1"}), "fg")
            .await
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_refresh_replaces_a_cached_proxy_that_lacks_the_new_metadata() {
    use crate::mcp::{McpToolAnnotations, McpToolDef};
    let manager = Arc::new(RwLock::new(McpManager::with_config(McpConfig::default())));
    let registry = Registry::empty();
    let cached = McpToolDef {
        name: "get".into(),
        input_schema: json!({"type": "object"}),
        ..Default::default()
    };
    let live = McpToolDef {
        output_schema: Some(json!({"type": "object"})),
        annotations: Some(McpToolAnnotations {
            read_only_hint: Some(true),
            ..Default::default()
        }),
        ..cached.clone()
    };
    registry
        .reconcile_mcp_tools(crate::mcp::create_mcp_tools_from_cached(
            "srv",
            &[cached],
            Arc::clone(&manager),
        ))
        .await;
    assert!(registry.output_schemas().await.is_empty());
    // Same identity, description and input schema: only the metadata changed.
    registry
        .refresh_connected_mcp_server(
            crate::mcp::create_mcp_tools_from_cached("srv", &[live], manager),
            "srv",
        )
        .await;
    assert_eq!(registry.output_schemas().await.len(), 1);
}

// ---- always allow --------------------------------------------------------

fn on_disk_config(f: &Fixture) -> serde_json::Value {
    let home = f
        .disk
        .as_ref()
        .map(|_| crate::storage::jcode_dir().unwrap());
    serde_json::from_str(&std::fs::read_to_string(home.unwrap().join("mcp.json")).unwrap()).unwrap()
}

#[test]
fn the_card_offers_five_one_line_options_and_nothing_else_counts() {
    let labels = [
        DENY,
        ALLOW,
        ApprovalChoice::AllowForSession.label(),
        ALWAYS_TOOL,
        ALWAYS_SERVER,
    ];
    assert_eq!(
        card_choices(false)
            .iter()
            .map(|choice| choice.label())
            .collect::<Vec<_>>(),
        labels
    );
    assert!(labels.iter().all(|label| !label.contains('\n')));
    let answer = |selected: &[&str], other: Option<&str>| AskResponse {
        fields: None,
        revision: None,
        answers: Some(vec![AskAnswer {
            selected: selected.iter().map(|s| s.to_string()).collect(),
            other: other.map(str::to_string),
            ..AskAnswer::default()
        }]),
    };
    assert_eq!(decision(&answer(&[ALLOW], None)), ApprovalChoice::AllowOnce);
    assert_eq!(
        decision(&answer(&[ALWAYS_TOOL], None)),
        ApprovalChoice::AlwaysAllowTool
    );
    assert_eq!(
        decision(&answer(&[ALWAYS_SERVER], None)),
        ApprovalChoice::AlwaysAllowServer
    );
    for refused in [
        answer(&[DENY], None),
        answer(&[ALLOW, ALWAYS_SERVER], None),
        answer(&[ALWAYS_TOOL], Some("and also rm -rf")),
        answer(&["always allow this tool"], None),
        AskResponse {
            fields: None,
            revision: None,
            answers: None,
        },
    ] {
        assert_eq!(decision(&refused), ApprovalChoice::Deny);
    }
}

#[test]
fn every_option_line_fits_an_80_column_terminal() {
    // Picker row: "› 4. <label> - <description>" inside a 2-column border.
    const INNER_WIDTH: usize = 80 - 2;
    for option in card_choices(false).into_iter().map(card_option) {
        let line = format!(
            "› 4. {} - {}",
            option.label,
            option.description.unwrap_or_default()
        );
        assert!(line.chars().count() <= INNER_WIDTH, "{line}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn always_allow_tool_is_saved_and_the_next_call_is_not_asked() {
    let Some(f) = Fixture::on_disk(json!("annotations"), &[]).await else {
        return;
    };
    let ui = attach_ui("always-tool", ALWAYS_TOOL);
    f.call("always-tool", "write-item", json!({"n": 1}))
        .await
        .unwrap();
    // Same daemon run, no reload: the second call and another session run free.
    f.call("always-tool", "write-item", json!({"n": 2}))
        .await
        .unwrap();
    f.call("headless-other", "write-item", json!({"n": 3}))
        .await
        .unwrap();
    assert_eq!(ui.prompts.lock().unwrap().len(), 1);
    assert_eq!(f.writes().len(), 3);

    let saved = on_disk_config(&f);
    assert_eq!(
        saved["servers"]["live"]["approve_free"],
        json!(["write-item"])
    );
    assert_eq!(saved["servers"]["live"]["approval"], "annotations");
    assert_eq!(saved["keep"], "me");
    assert_eq!(saved["servers"]["bystander"]["enabled"], false);

    // An un-approved destructive tool of the same server still asks.
    f.call("always-tool", "bare", json!({})).await.unwrap();
    assert_eq!(ui.prompts.lock().unwrap().len(), 2);
    // This UI says "always" to everything, so the new tool is recorded next to the first.
    assert_eq!(
        on_disk_config(&f)["servers"]["live"]["approve_free"],
        json!(["write-item", "bare"])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn always_allow_server_covers_every_tool_and_revoke_restores_the_gate() {
    let Some(f) = Fixture::on_disk(json!("annotations"), &[]).await else {
        return;
    };
    let ui = attach_ui("always-server", ALWAYS_SERVER);
    f.call("always-server", "write-item", json!({}))
        .await
        .unwrap();
    f.call("headless-other", "bare", json!({})).await.unwrap();
    f.call("headless-other", "free-write", json!({}))
        .await
        .unwrap();
    assert_eq!(ui.prompts.lock().unwrap().len(), 1);
    assert_eq!(
        on_disk_config(&f)["servers"]["live"]["approve_free"],
        json!(["*"])
    );

    crate::mcp::approvals::revoke(None, "live", None).unwrap();
    // The very next call, in the same run, asks again (and is refused headless).
    assert!(f.call("headless-other", "bare", json!({})).await.is_err());
    f.call("always-server", "bare", json!({})).await.unwrap();
    assert_eq!(ui.prompts.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn allow_once_saves_nothing() {
    let Some(f) = Fixture::on_disk(json!("annotations"), &[]).await else {
        return;
    };
    let before = on_disk_config(&f);
    let ui = attach_ui("once", ALLOW);
    f.call("once", "write-item", json!({})).await.unwrap();
    f.call("once", "write-item", json!({})).await.unwrap();
    assert_eq!(ui.prompts.lock().unwrap().len(), 2);
    assert_eq!(on_disk_config(&f), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_gated_tool_allowed_for_the_session_stops_asking_in_that_session_only() {
    let Some(f) = Fixture::on_disk(json!("server"), &[]).await else {
        return;
    };
    let before = on_disk_config(&f);
    let ui = attach_ui("gated-session", ALLOW_SESSION);
    f.call("gated-session", "write-item", json!({"to": "#channel"}))
        .await
        .unwrap();
    let offered = ui.approvals.lock().unwrap()[0]
        .as_ref()
        .map(|approval: &ToolApproval| approval.choices.clone());
    assert_eq!(
        offered,
        Some(vec![
            ApprovalChoice::Deny,
            ApprovalChoice::AllowOnce,
            ApprovalChoice::AllowForSession,
        ])
    );
    // The server still says "ask", but this session's grant answers for it.
    f.call("gated-session", "write-item", json!({"to": "#other"}))
        .await
        .unwrap();
    assert_eq!(ui.prompts.lock().unwrap().len(), 1);
    assert_eq!(f.writes().len(), 2);
    // Another tool of the same server still asks in this session.
    f.call("gated-session", "bare", json!({"to": "#channel"}))
        .await
        .unwrap();
    assert_eq!(ui.prompts.lock().unwrap().len(), 2);
    // Another session is not covered, and nothing reached the config file.
    assert!(
        f.call("gated-headless", "write-item", json!({"to": "#channel"}))
            .await
            .is_err()
    );
    assert_eq!(f.writes().len(), 3);
    assert_eq!(on_disk_config(&f), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forged_always_answer_on_a_server_gated_card_saves_and_runs_nothing() {
    let Some(f) = Fixture::on_disk(json!("server"), &[]).await else {
        return;
    };
    let before = on_disk_config(&f);
    let _ui = attach_ui("gated-forged", ALWAYS_TOOL);
    assert!(
        f.call("gated-forged", "write-item", json!({"to": "#channel"}))
            .await
            .is_err()
    );
    assert!(f.writes().is_empty());
    assert_eq!(on_disk_config(&f), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_always_answer_that_cannot_be_saved_does_not_run_the_call_or_touch_the_file() {
    let Some(f) = Fixture::on_disk(json!("annotations"), &[]).await else {
        return;
    };
    let path = crate::storage::jcode_dir().unwrap().join("mcp.json");
    let garbage = "{ not json";
    std::fs::write(&path, garbage).unwrap();
    let _ui = attach_ui("unsaved", ALWAYS_TOOL);
    let error = f
        .call("unsaved", "write-item", json!({}))
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("could not be saved"),
        "{error:#}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), garbage);
    assert!(f.writes().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_attaches_while_the_call_waits_gets_the_card() {
    let Some(f) = Fixture::new(json!("annotations"), &[]).await else {
        return;
    };
    let request = jcode_tool_core::McpApprovalRequest {
        server: "fake".into(),
        tool: "write-item".into(),
        arguments: json!({"n": 5}),
        project_dir: None,
        server_fingerprint: "fixture".into(),
        every_time: false,
    };
    drop(f);
    let session = "late-attach";
    let waiting = tokio::spawn(async move {
        require_within(&ctx(session), &request, Duration::from_secs(20)).await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "must wait for a client");
    let ui = attach_ui(session, ALLOW);
    waiting.await.unwrap().unwrap();
    assert_eq!(ui.prompts.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn with_nobody_attaching_the_wait_ends_with_an_actionable_refusal() {
    let request = jcode_tool_core::McpApprovalRequest {
        server: "gated".into(),
        tool: "plan_item".into(),
        arguments: json!({}),
        project_dir: None,
        server_fingerprint: "fixture".into(),
        every_time: false,
    };
    let started = Instant::now();
    let error = require_within(&ctx("nobody"), &request, Duration::from_millis(200))
        .await
        .unwrap_err();
    assert!(started.elapsed() >= Duration::from_millis(200));
    let message = format!("{error:#}");
    assert!(message.contains("session nobody"), "{message}");
    assert!(
        message.contains("jcode mcp approvals allow gated plan_item"),
        "{message}"
    );
    assert_eq!(
        log_line("refused_no_client", &ctx("nobody"), &request, None),
        "MCP_APPROVAL outcome=refused_no_client session=nobody server=gated tool=plan_item"
    );
}

mod worker_routing;
