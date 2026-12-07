//! Native OpenAI compaction: the Responses wire after the 2026-12-07 incident.
//!
//! A session compacted at turn 696 with an opaque `encrypted_content` payload,
//! an active todo plan and eight large `read` callbacks replayed the whole
//! prefix after every ordinary tool result. The projection moved the checkpoint
//! plan to the end of each request, so `previous_response_id` continuation saw
//! a changed prefix, opened a fresh socket and paid the full encrypted payload
//! again. These fixtures use no real model and never touch a saved user session.

use super::*;
use crate::session::StoredCompactionState;
use crate::todo::{TodoGoal, TodoItem, TodoPlan};
use crate::tool::{Tool, ToolContext};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message as Frame};

const MODEL: &str = "gpt-5.6-sol";
const KEY: &str = "sk-native-compaction-replay-fixture";
const TOOL: &str = "read";
/// The production incident carried an opaque checkpoint of 3,809,100 chars.
const ENCRYPTED_CHARS: usize = 3_809_100;
/// Each fixture read returns the same 53,760 chars as the eight incident reads.
const READ_CHARS: usize = 53_760;
/// Number of ordinary tool callbacks in the incident window.
const CALLBACKS: usize = 8;
/// The plan changes after the fourth callback, like the later incident row.
const PLAN_CHANGE_AT_CALL: usize = 4;

#[derive(Clone)]
struct RecordedRequest {
    connection: usize,
    json: Value,
}

impl RecordedRequest {
    fn input(&self) -> &[Value] {
        self.json["input"].as_array().unwrap()
    }

    fn previous(&self) -> Option<&str> {
        self.json["previous_response_id"].as_str()
    }
}

fn is_compaction(item: &Value) -> bool {
    item["type"] == "compaction"
}

fn item_text(item: &Value) -> Option<&str> {
    item["content"]
        .as_array()?
        .iter()
        .find_map(|block| block["text"].as_str())
}

fn is_checkpoint_plan(item: &Value) -> bool {
    item_text(item).is_some_and(|text| text.contains("## Plan status at the compaction checkpoint"))
}

fn is_plan_delta(item: &Value) -> bool {
    item_text(item).is_some_and(|text| {
        text.contains("## Todo plan changes") || text.contains("## Current todo plan")
    })
}

fn encrypted_fixture() -> String {
    let prefix = "gAAAAABrFmjS";
    format!("{prefix}{}", "x".repeat(ENCRYPTED_CHARS - prefix.len()))
}

fn fixture_todos(changed: bool) -> Vec<TodoItem> {
    let mut todos = (0..12)
        .map(|index| TodoItem {
            id: format!("step-{index:02}"),
            content: format!(
                "Verify native replay checkpoint {index:02} keeps every Responses input \
                 item at its original index while tool callbacks append only the new \
                 result and a plan delta"
            ),
            status: if index < 4 { "in_progress" } else { "pending" }.to_string(),
            group: Some("native compaction replay".into()),
            stage: Some(2),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    if changed {
        todos[0].status = "completed".into();
        todos[4].status = "in_progress".into();
    }
    todos
}

fn save_fixture_plan(session_id: &str, changed: bool) {
    let todos = fixture_todos(changed);
    crate::todo::save_todos(session_id, &todos).unwrap();
    crate::todo::save_plan(
        session_id,
        &TodoPlan {
            user_intention: Some(
                "Keep the compacted native checkpoint, its plan and every ordinary \
                 tool callback stable on the Responses wire across continuation and \
                 a fresh socket"
                    .into(),
            ),
            ..Default::default()
        },
    )
    .unwrap();
    crate::todo::save_goals(
        session_id,
        &[TodoGoal {
            group: Some("native compaction replay".into()),
            feedback_loop: Some(
                "The loopback fixture observes one full request followed by eight deltas \
                 with previous_response_id, then an identical prefix on a fresh socket"
                    .into(),
            ),
            ..Default::default()
        }],
    )
    .unwrap();
}

fn new_fixture_session(project: &Path) -> crate::session::Session {
    let mut session = crate::session::Session::create(None, None);
    session.apply_workspace(crate::session::Workspace {
        working_dir: Some(project.to_string_lossy().into_owned()),
        ..session.workspace()
    });
    session.set_system_prompt(Some("Synthetic native compaction replay fixture".into()));
    session.ensure_initial_session_context_message();
    for index in 0..12 {
        session.add_message(
            Role::Assistant,
            vec![ContentBlock::Text {
                text: format!("compacted assistant history {index:02}"),
                cache_control: None,
            }],
        );
    }
    session
}

struct ReadTool {
    session_id: String,
    calls: AtomicUsize,
    changed_todos: Vec<TodoItem>,
}

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        TOOL
    }

    fn description(&self) -> &str {
        "Return one fixed large fixture read."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"file_path": {"type": "string"}},
            "required": ["file_path"]
        })
    }

    async fn execute(&self, _input: Value, _context: ToolContext) -> Result<ToolOutput> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == PLAN_CHANGE_AT_CALL {
            crate::todo::save_todos(&self.session_id, &self.changed_todos).unwrap();
        }
        Ok(ToolOutput::new("r".repeat(READ_CHARS)))
    }
}

fn tool_reply(index: usize) -> Value {
    json!({
        "type": "function_call",
        "id": format!("fc_native_{index}"),
        "status": "completed",
        "call_id": format!("call_native_{index}"),
        "name": TOOL,
        "arguments": format!("{{\"file_path\":\"/fixture/{index}\"}}"),
    })
}

/// Serve Responses WebSocket requests. The first `final_at` requests get a tool
/// call; the request at `final_at` (and later) gets a final answer.
fn serve(
    listener: TcpListener,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    final_at: usize,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let next_connection = Arc::new(AtomicUsize::new(0));
        let next_request = Arc::new(AtomicUsize::new(0));
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let connection = next_connection.fetch_add(1, Ordering::SeqCst);
            let requests = requests.clone();
            let next_request = next_request.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = accept_async(tcp).await else {
                    // Model catalog probes may race the Responses upgrade.
                    return;
                };
                loop {
                    let Some(frame) = ws.next().await else {
                        break;
                    };
                    match frame {
                        Ok(Frame::Text(text)) => {
                            let json: Value = match serde_json::from_str(&text) {
                                Ok(json) => json,
                                Err(_) => continue,
                            };
                            if json["type"] != "response.create" {
                                continue;
                            }
                            let index = next_request.fetch_add(1, Ordering::SeqCst);
                            requests.lock().unwrap().push(RecordedRequest {
                                connection,
                                json: json.clone(),
                            });
                            let id = format!("resp_native_{index}");
                            let mut events = vec![json!({
                                "type": "response.created",
                                "response": {"id": id},
                            })];
                            if index < final_at {
                                let call = tool_reply(index);
                                events.push(json!({
                                    "type": "response.output_item.done",
                                    "item": call,
                                }));
                                events.push(json!({
                                    "type": "response.completed",
                                    "response": {
                                        "id": id,
                                        "status": "completed",
                                        "output": [call],
                                    }
                                }));
                            } else {
                                events.push(json!({
                                    "type": "response.output_text.delta",
                                    "delta": "native replay fixture complete",
                                }));
                                events.push(json!({
                                    "type": "response.completed",
                                    "response": {"id": id, "status": "completed", "output": []},
                                }));
                            }
                            for event in events {
                                ws.send(Frame::Text(event.to_string())).await.unwrap();
                            }
                        }
                        Ok(Frame::Ping(payload)) => {
                            ws.send(Frame::Pong(payload)).await.unwrap();
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            });
        }
    })
}

fn install_openai_runtime() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    crate::provider::external::register_external_provider(
        crate::provider::external::OPENAI_RUNTIME,
        || {
            Arc::new(jcode_provider_openai_runtime::OpenAIProvider::new(
                crate::auth::codex::load_credentials().expect("fixture API key"),
            ))
        },
    );
}

fn responses_provider() -> Arc<crate::provider::MultiProvider> {
    let scope = crate::provider::openai_catalog_scope_for_credential(false, KEY);
    crate::provider::populate_account_models_for_scope(&scope, vec![MODEL.into()]);
    let provider = Arc::new(crate::provider::MultiProvider::new_fast());
    assert_eq!(provider.name(), "OpenAI");
    provider
}

#[tokio::test]
async fn native_compaction_keeps_responses_prefix_across_callbacks_and_fresh_socket() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    install_openai_runtime();

    let project = tempfile::tempdir().unwrap();
    let encrypted = encrypted_fixture();

    // The initial plan is captured once and saved verbatim as the checkpoint.
    let mut probe = new_fixture_session(project.path());
    let session_id = probe.id().to_owned();
    save_fixture_plan(&session_id, false);
    let checkpoint_plan = crate::compaction::format_compaction_plan(&session_id).unwrap();
    assert!(
        (2_600..=3_000).contains(&checkpoint_plan.len()),
        "fixture plan must resemble the incident's 2,835-char checkpoint: {}",
        checkpoint_plan.len()
    );
    let compacted_count = probe.message_count();
    probe.adopt_compaction(Some(StoredCompactionState {
        summary_text: String::new(),
        plan_context: Some(checkpoint_plan.clone()),
        openai_encrypted_content: Some(encrypted.clone().into()),
        snapcompact: None,
        covers_up_to_turn: compacted_count,
        original_turn_count: compacted_count,
        compacted_count,
    }));

    // ── Phase A: one full request, eight ordinary tool callbacks ───────────
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let _env = super::worker_http_capture::EnvGuard::set(&[
        ("JCODE_TEST_SESSION", "1"),
        ("JCODE_RUNTIME_PROVIDER", "openai-api"),
        ("JCODE_INITIAL_PROVIDER_EXPLICIT", "1"),
        ("JCODE_ACTIVE_PROVIDER", "openai"),
        ("OPENAI_API_KEY", KEY),
        ("JCODE_OPENAI_API_BASE", &base),
        ("JCODE_OPENAI_TRANSPORT", "websocket"),
        ("JCODE_OPENAI_PREWARM", "0"),
        ("JCODE_OPENAI_MODEL", MODEL),
        ("JCODE_OPENAI_PROMPT_CACHE_KEY", "native-compaction-fixture"),
        ("JCODE_MEMORY_ENABLED", "false"),
    ]);
    crate::config::invalidate_config_cache();

    let requests = Arc::new(Mutex::new(Vec::new()));
    let server = serve(listener, requests.clone(), CALLBACKS);

    let registry = Registry::empty();
    registry
        .register(
            TOOL.into(),
            Arc::new(ReadTool {
                session_id: session_id.clone(),
                calls: AtomicUsize::new(0),
                changed_todos: fixture_todos(true),
            }),
        )
        .await;
    let mut agent = Agent::new_with_session(responses_provider(), registry, probe, None);

    let (tx, _rx) = tokio_mpsc::unbounded_channel();
    tokio::time::timeout(
        Duration::from_secs(30),
        agent.run_once_streaming_mpsc("Read the eight fixture records", vec![], None, tx),
    )
    .await
    .expect("native compaction replay turn timed out")
    .unwrap();
    agent.session.save().unwrap();
    drop(agent);
    server.abort();

    let phase_a = requests.lock().unwrap().clone();
    assert_eq!(
        phase_a.len(),
        CALLBACKS + 1,
        "fixture should issue one full request and {CALLBACKS} callbacks"
    );

    let first = &phase_a[0];
    assert_eq!(
        first.previous(),
        None,
        "first request must be a full replay"
    );
    assert!(
        is_compaction(&first.input()[0]),
        "checkpoint must lead the wire"
    );
    assert_eq!(
        first.input()[0]["encrypted_content"],
        Value::String(encrypted.clone()),
        "the real opaque checkpoint must be replayed verbatim"
    );
    let checkpoint_index = first
        .input()
        .iter()
        .position(is_checkpoint_plan)
        .expect("checkpoint plan must be on the first request");
    assert_eq!(
        first
            .input()
            .iter()
            .filter(|item| is_checkpoint_plan(item))
            .count(),
        1,
        "the checkpoint plan must appear exactly once"
    );
    assert!(
        checkpoint_index + 1 < first.input().len(),
        "the checkpoint plan must stay at its checkpoint position, not move to the end"
    );

    for (offset, request) in phase_a.iter().enumerate().skip(1) {
        let expected = format!("resp_native_{}", offset - 1);
        assert_eq!(
            request.previous(),
            Some(expected.as_str()),
            "callback {offset} must continue the previous response"
        );
        assert_eq!(
            request.connection, first.connection,
            "callback {offset} must reuse the persistent socket"
        );
        assert!(
            !request.input().iter().any(is_compaction),
            "callback {offset} must not resend the encrypted checkpoint"
        );
        let deltas = request.input();
        assert!(
            !deltas.is_empty(),
            "callback {offset} must carry the new tool result"
        );
        assert!(
            deltas
                .iter()
                .all(|item| item["type"] == "function_call_output" || is_plan_delta(item)),
            "callback {offset} carried an unexpected item: {deltas:?}"
        );
        let encoded = request.json.to_string().len();
        assert!(
            encoded < ENCRYPTED_CHARS / 2,
            "callback {offset} replayed {encoded} bytes; the stable prefix regressed"
        );
        let has_plan_delta = deltas.iter().any(is_plan_delta);
        assert_eq!(
            has_plan_delta,
            offset == CALLBACKS - 3,
            "callback {offset} plan-delta placement is wrong"
        );
    }

    let changed_plan_request = &phase_a[CALLBACKS - 3];
    let plan_delta = changed_plan_request
        .input()
        .iter()
        .find(|item| is_plan_delta(item))
        .expect("changed plan must travel as a bounded delta");
    let plan_text = item_text(plan_delta).unwrap();
    assert!(
        plan_text.len() * 2 < checkpoint_plan.len(),
        "the plan update must be a bounded delta, not a second full checkpoint \
         ({} vs {} chars)",
        plan_text.len(),
        checkpoint_plan.len()
    );

    // ── Phase B: restart on a fresh socket must rebuild the same prefix ────
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    crate::env::set_var("JCODE_OPENAI_API_BASE", &base);
    crate::config::invalidate_config_cache();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let server = serve(listener, requests.clone(), 0);

    let saved = crate::session::Session::load(&session_id).unwrap();
    let registry = Registry::empty();
    registry
        .register(
            TOOL.into(),
            Arc::new(ReadTool {
                session_id: session_id.clone(),
                calls: AtomicUsize::new(0),
                changed_todos: fixture_todos(true),
            }),
        )
        .await;
    let mut agent = Agent::new_with_session(responses_provider(), registry, saved, None);
    let (tx, _rx) = tokio_mpsc::unbounded_channel();
    tokio::time::timeout(
        Duration::from_secs(30),
        agent.run_once_streaming_mpsc("Report the fixture state", vec![], None, tx),
    )
    .await
    .expect("fresh-socket replay timed out")
    .unwrap();
    drop(agent);
    server.abort();

    let phase_b = requests.lock().unwrap().clone();
    assert_eq!(phase_b.len(), 1, "fresh socket must issue one full request");
    let fresh = &phase_b[0];
    assert_eq!(
        fresh.previous(),
        None,
        "a restarted provider has no previous response to continue"
    );
    assert!(is_compaction(&fresh.input()[0]));
    assert_eq!(
        fresh
            .input()
            .iter()
            .filter(|item| is_checkpoint_plan(item))
            .count(),
        1,
        "fresh replay must keep one checkpoint plan"
    );
    assert_eq!(
        fresh.input().iter().position(is_checkpoint_plan),
        Some(checkpoint_index),
        "fresh replay must keep the checkpoint plan at the same index"
    );
    assert!(
        fresh.input().starts_with(first.input()),
        "fresh replay must reproduce the exact pre-incident prefix"
    );
    assert!(
        fresh.input().iter().any(is_plan_delta),
        "fresh replay must include the later plan update"
    );
    assert_eq!(
        fresh
            .input()
            .iter()
            .filter(|item| is_plan_delta(item))
            .count(),
        1,
        "fresh replay must not duplicate the plan update"
    );
}
