use super::*;
use crate::tool::{Tool, ToolContext};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message as Frame};

const MODEL: &str = "gpt-5.6-sol";
const KEY: &str = "sk-local-recall-fixture";
const RECALL: &str = "The fixture notebook is blue.";
const TOOL: &str = "fixture_lookup";
const CALL: &str = "call_fixture_lookup";

#[derive(Clone, Copy)]
enum WireFixture {
    Recall {
        index: usize,
        image: bool,
        persist: bool,
    },
    CompactedPlan,
    ParallelCalls {
        terminal_output: bool,
    },
}

fn save_plan(session_id: &str, status: &str) {
    let mut todos = vec![crate::todo::TodoItem {
        id: "lookup".into(),
        content: "Look up the record".into(),
        status: status.into(),
        ..Default::default()
    }];
    todos.extend((0..8).map(|i| crate::todo::TodoItem {
        id: format!("finished-{i}"),
        content: format!("Previously completed lookup {i}"),
        status: "completed".into(),
        ..Default::default()
    }));
    crate::todo::save_todos(session_id, &todos).unwrap();
}

struct Lookup(WireFixture);

#[async_trait]
impl Tool for Lookup {
    fn name(&self) -> &str {
        TOOL
    }
    fn description(&self) -> &str {
        "Return the fixed fixture record."
    }
    fn parameters_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn execute(&self, input: Value, context: ToolContext) -> Result<ToolOutput> {
        if matches!(self.0, WireFixture::ParallelCalls { .. }) {
            return Ok(ToolOutput::new(format!("record {}", input["record"])));
        }
        if matches!(self.0, WireFixture::CompactedPlan) {
            save_plan(&context.session_id, "completed");
        }
        let output = ToolOutput::new("fixture result");
        Ok(
            if matches!(self.0, WireFixture::Recall { image: true, .. }) {
                output.with_labeled_image(
                "image/png",
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jGD0AAAAASUVORK5CYII=",
                "fixture.png",
            )
            } else {
                output
            },
        )
    }
}

#[derive(Debug)]
struct Request {
    json: Value,
    bytes: usize,
}

impl Request {
    fn input(&self) -> &[Value] {
        self.json["input"].as_array().unwrap()
    }

    fn previous(&self) -> Option<&str> {
        self.json["previous_response_id"].as_str()
    }
}

async fn accept(listener: &TcpListener) -> WebSocketStream<TcpStream> {
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        // A background catalog probe can race the Responses upgrade.
        if let Ok(ws) = accept_async(stream).await {
            return ws;
        }
    }
}

async fn request(ws: &mut WebSocketStream<TcpStream>) -> Option<Request> {
    while let Some(Ok(frame)) = ws.next().await {
        match frame {
            Frame::Text(text) => {
                let json: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(json["type"], "response.create");
                return Some(Request {
                    json,
                    bytes: text.len(),
                });
            }
            Frame::Close(_) => return None,
            Frame::Ping(payload) => ws.send(Frame::Pong(payload)).await.unwrap(),
            other => panic!("unexpected fixture frame: {other:?}"),
        }
    }
    None
}

async fn reply(
    ws: &mut WebSocketStream<TcpStream>,
    id: &str,
    calls: &[Value],
    terminal_output: bool,
) {
    let mut events = vec![json!({"type":"response.created","response":{"id":id}})];
    if calls.is_empty() {
        events.push(json!({"type":"response.output_text.delta","delta":"fixture complete"}));
    } else {
        for (index, call) in calls.iter().enumerate() {
            let mut start = call.clone();
            start["status"] = json!("in_progress");
            start["arguments"] = json!("");
            events.push(
                json!({"type":"response.output_item.added","output_index":index,"item":start}),
            );
        }
        for (index, call) in calls.iter().enumerate().rev() {
            events
                .push(json!({"type":"response.output_item.done","output_index":index,"item":call}));
        }
    }
    events.push(
        json!({"type":"response.completed","response":{"id":id,"status":"completed",
        "output":if terminal_output { calls } else { &[] }}}),
    );
    for event in events {
        ws.send(Frame::Text(event.to_string())).await.unwrap();
    }
}

fn recall_item(item: &Value) -> bool {
    item["content"].as_array().is_some_and(|blocks| {
        blocks.iter().any(|block| {
            block["text"]
                .as_str()
                .is_some_and(|text| text.contains(RECALL))
        })
    })
}

struct Exchange {
    frames: [Request; 2],
    reused_socket: bool,
    stored_recall_count: usize,
    injections: usize,
    pending_left: bool,
}

async fn exercise(fixture: WireFixture) -> Exchange {
    exercise_turn(fixture, None, false).await
}

async fn exercise_turn(
    fixture: WireFixture,
    role: Option<crate::session::StoredDisplayRole>,
    after_tool: bool,
) -> Exchange {
    let persist = matches!(fixture, WireFixture::Recall { persist: true, .. });
    let home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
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
        ("JCODE_OPENAI_PROMPT_CACHE_KEY", "fixture-only"),
        ("JCODE_MEMORY_ENABLED", "false"),
        (
            "JCODE_PERSIST_MEMORY_INJECTIONS",
            if persist { "true" } else { "false" },
        ),
    ]);
    crate::config::invalidate_config_cache();
    let mut server = tokio::spawn(async move {
        let mut ws = accept(&listener).await;
        let first = request(&mut ws).await.expect("initial request");
        let mut calls = vec![
            json!({"type":"function_call","id":"fc_fixture","status":"completed",
            "call_id":CALL,"name":TOOL,"arguments":"{\"record\":1}"}),
        ];
        let terminal_output = if let WireFixture::ParallelCalls { terminal_output } = fixture {
            calls.push(
                json!({"type":"function_call","id":"fc_fixture_2","status":"completed",
                "call_id":"call_fixture_lookup_2","name":TOOL,"arguments":"{\"record\":2}"}),
            );
            terminal_output
        } else {
            calls[0]["arguments"] = json!("{}");
            true
        };
        reply(&mut ws, "resp_fixture_lookup", &calls, terminal_output).await;
        let (second, reused_socket) = if let Some(delta) = request(&mut ws).await {
            (delta, true)
        } else {
            ws = accept(&listener).await;
            (
                request(&mut ws).await.expect("fresh callback request"),
                false,
            )
        };
        reply(&mut ws, "resp_fixture_done", &[], true).await;
        ([first, second], reused_socket)
    });

    let scope = crate::provider::openai_catalog_scope_for_credential(false, KEY);
    crate::provider::populate_account_models_for_scope(&scope, vec![MODEL.into()]);
    crate::provider::external::register_external_provider(
        crate::provider::external::OPENAI_RUNTIME,
        || {
            Arc::new(jcode_provider_openai_runtime::OpenAIProvider::new(
                crate::auth::codex::load_credentials().expect("fixture API key"),
            ))
        },
    );
    let provider = Arc::new(crate::provider::MultiProvider::new_fast());
    assert_eq!(provider.name(), "OpenAI");

    let project = tempfile::tempdir_in(home.root()).unwrap();
    let mut session = crate::session::Session::create(None, None);
    session.apply_workspace(crate::session::Workspace {
        working_dir: Some(project.path().to_string_lossy().into_owned()),
        ..session.workspace()
    });
    session.set_system_prompt(Some("Synthetic Responses wire fixture".into()));
    session.ensure_initial_session_context_message();
    match fixture {
        WireFixture::Recall { index, .. } => {
            let existing =
                crate::provider::openai_request::build_responses_input(session.provider_messages())
                    .len();
            for n in 0..index - existing - 1 {
                let message = Message::user(&format!(
                    "Synthetic history item {n:03}: {}",
                    "abcdefgh ".repeat(16)
                ));
                session.add_message(message.role, message.content);
            }
        }
        WireFixture::CompactedPlan => {
            session.adopt_compaction(Some(crate::session::StoredCompactionState {
                summary_text: "Earlier conversation".into(),
                plan_context: Some(String::new()),
                openai_encrypted_content: None,
                snapcompact: None,
                covers_up_to_turn: 0,
                original_turn_count: 0,
                compacted_count: 0,
            }));
            save_plan(session.id(), "in_progress");
        }
        WireFixture::ParallelCalls { .. } => {}
    }
    if role.is_some() && after_tool {
        // The 06:57 shape: a notice injected right after a tool result.
        let call = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_prior".to_string(),
                name: TOOL.to_string(),
                input: json!({}),
                thought_signature: None,
            }]
            .into(),
            timestamp: None,
            tool_duration_ms: None,
        };
        let result = Message::tool_result("call_prior", "prior result", false);
        session.add_message(call.role, call.content);
        session.add_message(result.role, result.content);
    } else if role.is_some() {
        // A notification wakes the model after it answered the last human turn.
        let answer = Message::assistant_text("Synthetic answer");
        session.add_message(answer.role, answer.content);
    }
    let session_id = session.id().to_owned();
    let registry = Registry::empty();
    registry
        .register(TOOL.into(), Arc::new(Lookup(fixture)))
        .await;
    let mut agent = Agent::new_with_session(provider, registry, session, None);
    if matches!(fixture, WireFixture::Recall { .. }) {
        agent.memory_enabled = true;
        let entry = crate::memory::MemoryEntry::new(crate::memory::MemoryCategory::Fact, RECALL);
        let manager = crate::memory::MemoryManager::new().with_project_dir(project.path());
        manager.remember_project(entry.clone()).unwrap();
        let prompt =
            crate::memory::format_relevant_prompt(std::slice::from_ref(&entry), 1).unwrap();
        crate::memory::set_pending_memory_for_project(
            &session_id,
            prompt,
            1,
            vec![entry.id],
            None,
            project.path().to_str(),
        );
    }
    let (tx, mut rx) = tokio_mpsc::unbounded_channel();
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        agent
            .run_once_streaming_mpsc_with_display_role(
                "Look up the fixture record",
                vec![],
                None,
                tx,
                role,
            )
            .await
            .unwrap();
        (&mut server).await.unwrap()
    })
    .await;
    if result.is_err() {
        server.abort();
    }
    let (frames, reused_socket) = result.expect("both generation requests must finish on loopback");
    assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|event| {
        matches!(event, crate::protocol::ServerEvent::TextDelta { text, .. } if text.contains("fixture complete"))
    }));
    let pending_left =
        crate::memory::take_pending_memory_for_project(&session_id, project.path().to_str())
            .is_some();
    drop(agent);

    let mut saved = crate::session::Session::load(&session_id).unwrap();
    let injections = saved.memory_injections().len();
    if matches!(fixture, WireFixture::CompactedPlan) {
        assert_eq!(injections, 0, "a plan update is not a memory recall");
    }
    let replay = crate::provider::openai_request::build_responses_input(saved.provider_messages());
    crate::config::invalidate_config_cache();
    Exchange {
        frames,
        reused_socket,
        stored_recall_count: replay.iter().filter(|item| recall_item(item)).count(),
        injections,
        pending_left,
    }
}

#[tokio::test]
async fn parallel_responses_calls_send_both_outputs_in_order_on_the_same_socket() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    for terminal_output in [true, false] {
        let Exchange {
            frames: [first, callback],
            reused_socket,
            ..
        } = exercise(WireFixture::ParallelCalls { terminal_output }).await;
        let outputs: Vec<_> = callback
            .input()
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .map(|item| {
                (
                    item["call_id"].as_str().unwrap(),
                    item["output"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            outputs.len(),
            2,
            "both calls must execute in the same round"
        );
        assert_eq!(outputs[0].0, CALL);
        assert!(outputs[0].1.ends_with("record 1"));
        assert_eq!(outputs[1].0, "call_fixture_lookup_2");
        assert!(outputs[1].1.ends_with("record 2"));
        assert!(reused_socket);
        assert_eq!(callback.previous(), Some("resp_fixture_lookup"));
        assert_eq!(
            callback.input().len(),
            2,
            "don't replay either server-owned call"
        );
        assert_eq!(first.json["parallel_tool_calls"], true);
        assert_eq!(callback.json["parallel_tool_calls"], true);
    }
}

fn print_counts(index: usize, mode: &str, frames: &[Request]) {
    let (full, delta): (Vec<_>, Vec<_>) = frames
        .iter()
        .partition(|request| request.previous().is_none());
    let bytes = |requests: &[&Request]| requests.iter().map(|request| request.bytes).sum::<usize>();
    println!(
        "item={index} mode={mode} full_frames={} full_bytes={} deltas={} delta_bytes={}",
        full.len(),
        bytes(&full),
        delta.len(),
        bytes(&delta)
    );
}

async fn recall_wire_incident(index: usize, image: bool) {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let baseline = exercise(WireFixture::Recall {
        index,
        image,
        persist: false,
    })
    .await;
    let durable = exercise(WireFixture::Recall {
        index,
        image,
        persist: true,
    })
    .await;
    print_counts(index, "opt-out", &baseline.frames);
    print_counts(index, "durable-control", &durable.frames);
    assert_eq!(baseline.injections, 1, "recall card survives either policy");
    assert_eq!(durable.injections, 1, "recall card survives either policy");
    let [first, callback] = &baseline.frames;
    assert_eq!(first.previous(), None);
    assert_eq!(callback.previous(), None, "item {index}: recall expired");
    assert!(!baseline.reused_socket);
    assert_eq!(baseline.stored_recall_count, 0);
    assert_eq!(first.input().len(), index + 1);
    assert_eq!(callback.input().len(), index + 2 + usize::from(image));
    assert_eq!(first.input()[..index], callback.input()[..index]);
    assert!(recall_item(&first.input()[index]));
    assert!(!callback.input().iter().any(recall_item));
    assert_eq!(callback.input()[index]["call_id"], CALL);
    assert_eq!(callback.input()[index + 1]["call_id"], CALL);
    assert_eq!(callback.input()[index + 1]["type"], "function_call_output");
    for key in ["instructions", "tools", "model", "prompt_cache_key"] {
        assert_eq!(first.json[key], callback.json[key], "{key} changed");
    }

    let [first, callback] = &durable.frames;
    assert_eq!(first.previous(), None);
    assert_eq!(first.input().len(), index + 1);
    assert_eq!(
        first
            .input()
            .iter()
            .filter(|item| recall_item(item))
            .count(),
        1
    );
    assert_eq!(callback.previous(), Some("resp_fixture_lookup"));
    assert!(durable.reused_socket);
    assert_eq!(durable.stored_recall_count, 1);
    assert_eq!(callback.input().len(), 1 + usize::from(image));
    assert_eq!(callback.input()[0]["type"], "function_call_output");
    assert_eq!(callback.input()[0]["call_id"], CALL);
    assert!(!callback.input().iter().any(recall_item));
}

#[tokio::test]
async fn request_only_recall_wire_item_158() {
    recall_wire_incident(158, false).await;
}

#[tokio::test]
async fn request_only_recall_wire_item_218_with_image() {
    recall_wire_incident(218, true).await;
}

#[tokio::test]
async fn compacted_todo_plan_keeps_openai_websocket_chain_and_tool_result() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let exchange = exercise(WireFixture::CompactedPlan).await;
    let [first, callback] = &exchange.frames;
    assert!(first.input().iter().any(|item| {
        item["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("[>] Look up the record"))
    }));
    assert_eq!(callback.previous(), Some("resp_fixture_lookup"));
    assert!(exchange.reused_socket);
    assert_eq!(callback.input().len(), 2);
    let result = &callback.input()[0];
    assert_eq!(result["type"], "function_call_output");
    assert_eq!(result["call_id"], CALL);
    let output = result["output"].as_str().unwrap();
    assert_eq!(
        output
            .strip_prefix("[tool timing:")
            .and_then(|timed| timed.split_once("] "))
            .map_or(output, |(_, body)| body),
        "fixture result"
    );
    let todo_update = callback.input()[1]["content"][0]["text"].as_str().unwrap();
    assert!(todo_update.contains("## Todo plan changes"));
    // Completed work is counted, never listed. A Responses delta therefore
    // removes the newly completed row and adds only the closed count.
    assert!(todo_update.contains("+- 9 completed (not listed)\n"));
    assert!(todo_update.contains("-- [>] Look up the record\n"));
    assert!(
        !todo_update
            .lines()
            .any(|line| line.starts_with('+') && line.contains("Look up the record"))
    );
    assert!(!todo_update.contains("Previously completed lookup"));
}

fn housekeeping_roles() -> Vec<(&'static str, crate::session::StoredDisplayRole)> {
    use crate::session::StoredDisplayRole::{AutomaticWake, BackgroundTask, System};
    use jcode_session_types::{WakeKind, WakeKinds};
    let mut batch = WakeKinds::default();
    batch.insert(WakeKind::BackgroundFinished);
    batch.insert(WakeKind::TodoReminder);
    vec![
        ("worker failure notice", System),
        ("background completion", BackgroundTask),
        (
            "worker reported",
            AutomaticWake(WakeKind::WorkerReported.into()),
        ),
        (
            "todo reminder",
            AutomaticWake(WakeKind::TodoReminder.into()),
        ),
        ("batched wake", AutomaticWake(batch)),
    ]
}

/// The 2026-12-07 incident: a worker notice or a background completion woke
/// the model, consumed pending recall as a request-only tail item, and the
/// next request replayed the whole history on a new socket.
#[tokio::test]
async fn housekeeping_turns_keep_recall_pending_and_continue_the_chain() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    for (name, role) in housekeeping_roles() {
        let turn = exercise_turn(
            WireFixture::Recall {
                index: 24,
                image: false,
                persist: false,
            },
            Some(role),
            false,
        )
        .await;
        let [first, callback] = &turn.frames;
        assert!(
            !first.input().iter().any(recall_item),
            "{name}: recall must not ride a housekeeping turn"
        );
        assert_eq!(turn.injections, 0, "{name}: no recall card");
        assert!(turn.pending_left, "{name}: recall waits for a human turn");
        assert_eq!(
            callback.previous(),
            Some("resp_fixture_lookup"),
            "{name}: the response chain continues"
        );
        assert!(turn.reused_socket, "{name}: same socket");
        assert_eq!(callback.input().len(), 1, "{name}: delta only");
    }
}

/// The 17:57 incident shape: the notice follows a tool result inside a tool
/// loop, so the previous user row is a result, not a human prompt.
#[tokio::test]
async fn notice_after_a_tool_result_takes_no_recall() {
    use crate::session::StoredDisplayRole::BackgroundTask;
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let turn = exercise_turn(
        WireFixture::Recall {
            index: 24,
            image: false,
            persist: false,
        },
        Some(BackgroundTask),
        true,
    )
    .await;
    let [first, callback] = &turn.frames;
    assert!(!first.input().iter().any(recall_item));
    assert_eq!(turn.injections, 0);
    assert!(turn.pending_left);
    assert_eq!(callback.previous(), Some("resp_fixture_lookup"));
    assert!(turn.reused_socket);
}

/// Controls: a human prompt, and a Jarvis-relayed human prompt, still recall.
#[tokio::test]
async fn human_turns_still_receive_recall() {
    use crate::session::StoredDisplayRole::JarvisUser;
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    for (name, role) in [("prompt", None), ("jarvis prompt", Some(JarvisUser))] {
        let turn = exercise_turn(
            WireFixture::Recall {
                index: 24,
                image: false,
                persist: false,
            },
            role,
            false,
        )
        .await;
        let [first, callback] = &turn.frames;
        assert_eq!(
            first
                .input()
                .iter()
                .filter(|item| recall_item(item))
                .count(),
            1,
            "{name}"
        );
        assert_eq!(turn.injections, 1, "{name}");
        assert!(!turn.pending_left, "{name}: recall was consumed");
        assert_eq!(callback.previous(), None, "{name}: request-only policy");
    }
}
