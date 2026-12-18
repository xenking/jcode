#![deny(unsafe_code)]

use anyhow::Result;
use jcode_harness_api::{
    API_VERSION_MAJOR, ApiEvent, ApiRequest, AskOption, AskQuestion, ClientFrame, HistoryMessage,
    ResponseStats, RoutingGateOption, ServerFrame, SessionInfo, read_frame, write_frame,
};
use jcode_mcp_bridge::BridgeConfig;
use jcode_mcp_bridge::mcp::handle_jsonrpc_message;
use jcode_mcp_bridge::state::{TaskRecord, TaskStore, sha256_hex};
use jcode_mcp_bridge::tools::{ToolEngine, classify_task_state};
use jcode_mcp_bridge::transport::ClientConnector;
use jcode_sdk::{ConnectOptions, JcodeClient, Transport};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

struct PairTransport(UnixStream);

impl Transport for PairTransport {
    fn shutdown_handle(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let sock = self.0.try_clone().ok()?;
        Some(Arc::new(move || {
            let _ = sock.shutdown(std::net::Shutdown::Both);
        }))
    }

    fn split(
        self: Box<Self>,
    ) -> jcode_sdk::Result<(Box<dyn BufRead + Send>, Box<dyn Write + Send>)> {
        let writer = self.0.try_clone().unwrap();
        Ok((Box::new(BufReader::new(self.0)), Box::new(writer)))
    }
}

#[derive(Default)]
struct FakeHarnessState {
    create_count: AtomicUsize,
    send_count: AtomicUsize,
    ask_responses: Mutex<Vec<(String, String)>>,
    routing_answers: Mutex<Vec<(String, String)>>,
    history: Mutex<Vec<HistoryMessage>>,
    status: Mutex<String>,
    emit_accept: Mutex<bool>,
    emit_done_on_send: Mutex<bool>,
    hydrate_ask: Mutex<Option<ApiEvent>>,
    hydrate_routing_gate: Mutex<Option<ApiEvent>>,
}

struct FakeConnector {
    state: Arc<FakeHarnessState>,
}

impl FakeConnector {
    fn new() -> (Self, Arc<FakeHarnessState>) {
        let state = Arc::new(FakeHarnessState {
            status: Mutex::new("idle".to_string()),
            emit_accept: Mutex::new(true),
            emit_done_on_send: Mutex::new(true),
            ..Default::default()
        });
        (
            Self {
                state: Arc::clone(&state),
            },
            state,
        )
    }
}

impl ClientConnector for FakeConnector {
    fn connect(&self) -> Result<JcodeClient> {
        let (client_sock, server_sock) = UnixStream::pair()?;
        let state = Arc::clone(&self.state);
        std::thread::spawn(move || serve_fake_connection(server_sock, state));
        let client = JcodeClient::connect_with(
            Box::new(PairTransport(client_sock)),
            ConnectOptions {
                socket_path: None,
                client_name: "test-client/0.1".to_string(),
                request_timeout: Some(Duration::from_secs(5)),
                ensure_runtime: false,
                supports_inline_html: false,
                supports_user_response: false,
                supports_applets: false,
            },
        )?;
        Ok(client)
    }
}

fn sample_session(status: &str) -> SessionInfo {
    SessionInfo {
        user_connected: false,
        edit_stats: None,
        context: None,
        session_id: "sess-test-1".to_string(),
        parent_session_id: None,
        agent_label: None,
        spawn_grant: None,
        swarm_status: None,
        working_dir: Some("/tmp".to_string()),
        title: Some("Test Session".to_string()),
        status: status.to_string(),
        transcript_bytes: Some(128),
        saved: false,
        save_label: None,
        updated_at_ms: Some(1_700_000_000_000),
        last_active_at_ms: None,
        archived: false,
        archived_at_ms: None,
    }
}

fn serve_fake_connection(sock: UnixStream, state: Arc<FakeHarnessState>) {
    let mut writer = sock.try_clone().unwrap();
    let mut reader = BufReader::new(sock);

    while let Ok(frame) = read_frame::<_, ClientFrame>(&mut reader) {
        let id = frame.id;
        match frame.request {
            ApiRequest::Hello { .. } => {
                let _ = write_frame(
                    &mut writer,
                    &ServerFrame::reply(
                        id,
                        ApiEvent::HelloOk {
                            version: API_VERSION_MAJOR,
                            server: "fake-jcode/1.0".to_string(),
                            runtime_identity: None,
                            capabilities: vec![
                                "session_tool_policy".to_string(),
                                "routing_v1".to_string(),
                                "draft_model_catalog".to_string(),
                            ],
                        },
                    ),
                );
            }
            ApiRequest::Ping => {
                let _ = write_frame(&mut writer, &ServerFrame::reply(id, ApiEvent::Pong));
            }
            ApiRequest::CreateSession { .. } => {
                state.create_count.fetch_add(1, Ordering::SeqCst);
                let status = state.status.lock().unwrap().clone();
                let _ = write_frame(
                    &mut writer,
                    &ServerFrame::reply(
                        id,
                        ApiEvent::Attached {
                            session: sample_session(&status),
                            pending_ask_ids: None,
                        },
                    ),
                );
            }
            ApiRequest::AttachSession { session_id } => {
                // Mirror real api-bridge: emits lifecycle `attached` SessionStatus before `Attached` reply.
                let _ = write_frame(
                    &mut writer,
                    &ServerFrame::event(ApiEvent::SessionStatus {
                        session_id,
                        status: "attached".to_string(),
                        pending_soft_interrupts: None,
                    }),
                );
                let status = state.status.lock().unwrap().clone();
                let ask = state.hydrate_ask.lock().unwrap().clone();
                let gate = state.hydrate_routing_gate.lock().unwrap().clone();
                let pending_ask_ids = ask.as_ref().and_then(|ev| match ev {
                    ApiEvent::AskRequest { request_id, .. } => Some(vec![request_id.clone()]),
                    _ => None,
                });
                let _ = write_frame(
                    &mut writer,
                    &ServerFrame::reply(
                        id,
                        ApiEvent::Attached {
                            session: sample_session(&status),
                            pending_ask_ids,
                        },
                    ),
                );
                if let Some(ev) = ask {
                    let _ = write_frame(&mut writer, &ServerFrame::event(ev));
                }
                if let Some(ev) = gate {
                    let _ = write_frame(&mut writer, &ServerFrame::event(ev));
                }
            }
            ApiRequest::GetHistory { session_id } => {
                let messages = state.history.lock().unwrap().clone();
                let _ = write_frame(
                    &mut writer,
                    &ServerFrame::reply(
                        id,
                        ApiEvent::History {
                            session_id,
                            messages,
                            images: Vec::new(),
                        },
                    ),
                );
            }
            ApiRequest::GetRuntimeInfo { session_id } => {
                let _ = write_frame(
                    &mut writer,
                    &ServerFrame::reply(
                        id,
                        ApiEvent::RuntimeInfo {
                            session_id,
                            provider: Some("anthropic".to_string()),
                            model: Some("claude-sonnet-4-6".to_string()),
                            reasoning_effort: Some("medium".to_string()),
                            auth_method: Some("oauth".to_string()),
                            account_label: Some("default".to_string()),
                            account_masked_email: None,
                            routes: Vec::new(),
                            speed_mode: Default::default(),
                            speed_options: Vec::new(),
                        },
                    ),
                );
            }
            ApiRequest::SendMessage {
                session_id,
                content,
                ..
            } => {
                state.send_count.fetch_add(1, Ordering::SeqCst);
                let emit_accept = *state.emit_accept.lock().unwrap();
                if !emit_accept {
                    // Simulate transport drop before acceptance.
                    break;
                }
                let _ = write_frame(
                    &mut writer,
                    &ServerFrame::event(ApiEvent::MessageAccepted {
                        session_id: session_id.clone(),
                    }),
                );
                if *state.emit_done_on_send.lock().unwrap() {
                    let mut hist = state.history.lock().unwrap();
                    hist.push(HistoryMessage {
                        id: None,
                        timestamp_ms: Some(1),
                        response_stats: None,
                        author: None,
                        role: "user".to_string(),
                        content,
                        attachments: Vec::new(),
                        tool: None,
                        ask: None,
                        memory: None,
                    });
                    hist.push(HistoryMessage {
                        id: None,
                        timestamp_ms: Some(2),
                        response_stats: Some(ResponseStats {
                            duration_secs: Some(0.1),
                            input_tokens: Some(10),
                            output_tokens: Some(5),
                            ..Default::default()
                        }),
                        author: None,
                        role: "assistant".to_string(),
                        content: "done-ok".to_string(),
                        attachments: Vec::new(),
                        tool: None,
                        ask: None,
                        memory: None,
                    });
                    drop(hist);
                    let _ = write_frame(
                        &mut writer,
                        &ServerFrame::event(ApiEvent::TurnDone {
                            session_id,
                            success: Some(true),
                            stop_reason: None,
                            pending_soft_interrupts: None,
                        }),
                    );
                }
            }
            ApiRequest::AskResponse {
                session_id,
                request_id,
                ..
            } => {
                state
                    .ask_responses
                    .lock()
                    .unwrap()
                    .push((session_id, request_id));
                let _ = write_frame(&mut writer, &ServerFrame::reply(id, ApiEvent::Ok));
            }
            ApiRequest::RoutingGateAnswer {
                session_id,
                gate_id,
                ..
            } => {
                state
                    .routing_answers
                    .lock()
                    .unwrap()
                    .push((session_id, gate_id));
                let _ = write_frame(&mut writer, &ServerFrame::reply(id, ApiEvent::Ok));
            }
            _ => {
                let _ = write_frame(&mut writer, &ServerFrame::reply(id, ApiEvent::Ok));
            }
        }
    }
}

#[test]
fn path_allowlist_enforces_canonical_containment_and_blocks_symlink_escape() {
    let tmp = TempDir::new().unwrap();
    let allowed = tmp.path().join("allowed");
    let nested = allowed.join("repo");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let symlink_escape = allowed.join("escape-link");
    std::os::unix::fs::symlink(&outside, &symlink_escape).unwrap();

    let cfg = BridgeConfig::new(
        vec![allowed.clone()],
        Some("jcode".into()),
        Some(tmp.path().join("tasks.json")),
    )
    .unwrap();

    // Valid nested path succeeds
    let ok = cfg.validate_working_dir(nested.to_str().unwrap()).unwrap();
    assert_eq!(ok, std::fs::canonicalize(&nested).unwrap());

    // Direct outside path fails
    assert!(cfg.validate_working_dir(outside.to_str().unwrap()).is_err());

    // Parent traversal escaping allowed root fails
    let traversal = allowed.join("../outside");
    assert!(
        cfg.validate_working_dir(traversal.to_str().unwrap())
            .is_err()
    );

    // Symlink inside allowed root pointing outside fails
    assert!(
        cfg.validate_working_dir(symlink_escape.to_str().unwrap())
            .is_err()
    );
}

#[test]
fn concurrent_duplicate_task_id_submits_only_once_and_persists_0600() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("work");
    std::fs::create_dir_all(&root).unwrap();
    let state_path = tmp.path().join("tasks.json");

    let cfg = BridgeConfig::new(
        vec![root.clone()],
        Some("jcode".into()),
        Some(state_path.clone()),
    )
    .unwrap();
    let (connector, fake) = FakeConnector::new();
    let engine = Arc::new(ToolEngine::new(cfg, Arc::new(connector)));

    let mut handles = Vec::new();
    for _ in 0..6 {
        let engine = Arc::clone(&engine);
        let dir = root.to_string_lossy().into_owned();
        handles.push(std::thread::spawn(move || {
            engine
                .call_tool(
                    "jcode_submit_task",
                    json!({
                        "task_id": "dup-task-1",
                        "prompt": "inspect workspace",
                        "working_dir": dir,
                        "wait_seconds": 2
                    }),
                )
                .unwrap()
        }));
    }

    let results: Vec<Value> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(fake.create_count.load(Ordering::SeqCst), 1);
    assert_eq!(fake.send_count.load(Ordering::SeqCst), 1);

    let reused_count = results
        .iter()
        .filter(|r| r["reused_existing"] == json!(true))
        .count();
    assert_eq!(reused_count, 5);
    assert!(results.iter().all(|r| r["state"] == json!("completed")));

    // State file mode is 0600
    let mode = std::fs::metadata(&state_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // Submitting same task_id with a different prompt is rejected
    let conflict = engine.call_tool(
        "jcode_submit_task",
        json!({
            "task_id": "dup-task-1",
            "prompt": "different prompt"
        }),
    );
    assert!(conflict.is_err());
}

#[test]
fn ambiguous_submit_detected_without_resubmitting() {
    let tmp = TempDir::new().unwrap();
    let state_path = tmp.path().join("tasks.json");
    let store = TaskStore::new(state_path.clone());
    let prompt = "check status";

    // Simulate a crash after recording submitted=false and before MessageAccepted.
    {
        let lock = store.lock().unwrap();
        let mut map = BTreeMap::new();
        map.insert(
            "crash-task".to_string(),
            TaskRecord {
                session_id: "sess-test-1".to_string(),
                pre_submit_msg_count: 0,
                submitted: false,
                prompt_sha256: sha256_hex(prompt),
                created_at_ms: 1_700_000_000_000,
            },
        );
        lock.save_all(&map).unwrap();
    }

    let cfg = BridgeConfig::new(vec![], Some("jcode".into()), Some(state_path)).unwrap();
    let (connector, fake) = FakeConnector::new();
    let engine = ToolEngine::new(cfg, Arc::new(connector));

    // Retry submit must report ambiguous_submit and NOT send again.
    let res = engine
        .call_tool(
            "jcode_submit_task",
            json!({
                "task_id": "crash-task",
                "prompt": prompt
            }),
        )
        .unwrap();
    assert_eq!(res["state"], json!("ambiguous_submit"));
    assert_eq!(res["submitted"], json!(false));
    assert_eq!(res["reused_existing"], json!(true));
    assert_eq!(fake.send_count.load(Ordering::SeqCst), 0);

    // Get task also reports ambiguous_submit (never silently "idle").
    let get = engine
        .call_tool("jcode_get_task", json!({ "task_id": "crash-task" }))
        .unwrap();
    assert_eq!(get["state"], json!("ambiguous_submit"));
}

#[test]
fn disconnect_before_message_accepted_leaves_submitted_false_and_reports_ambiguous() {
    let tmp = TempDir::new().unwrap();
    let state_path = tmp.path().join("tasks.json");
    let cfg = BridgeConfig::new(vec![], Some("jcode".into()), Some(state_path.clone())).unwrap();
    let (connector, fake) = FakeConnector::new();
    *fake.emit_accept.lock().unwrap() = false;
    let engine = ToolEngine::new(cfg, Arc::new(connector));

    let res = engine
        .call_tool(
            "jcode_submit_task",
            json!({
                "task_id": "drop-task",
                "prompt": "hello"
            }),
        )
        .unwrap();
    assert_eq!(res["state"], json!("ambiguous_submit"));
    assert_eq!(res["submitted"], json!(false));

    let store = TaskStore::new(state_path);
    let saved = store.get("drop-task").unwrap().unwrap();
    assert!(!saved.submitted);
}

#[test]
fn unknown_completion_when_idle_without_verified_stats() {
    let no_stats_msg = HistoryMessage {
        id: None,
        timestamp_ms: Some(1),
        response_stats: None,
        author: None,
        role: "assistant".to_string(),
        content: "partial".to_string(),
        attachments: Vec::new(),
        tool: None,
        ask: None,
        memory: None,
    };
    let state = classify_task_state(
        true,
        Some(0),
        false,
        false,
        None,
        None,
        None,
        "idle",
        Some(&[no_stats_msg]),
        false,
        Duration::ZERO,
    );
    assert_eq!(state, "unknown_completion");

    let with_stats_msg = HistoryMessage {
        id: None,
        timestamp_ms: Some(2),
        response_stats: Some(ResponseStats {
            input_tokens: Some(10),
            output_tokens: Some(5),
            ..Default::default()
        }),
        author: None,
        role: "assistant".to_string(),
        content: "final".to_string(),
        attachments: Vec::new(),
        tool: None,
        ask: None,
        memory: None,
    };
    let state_done = classify_task_state(
        true,
        Some(0),
        false,
        false,
        None,
        None,
        None,
        "idle",
        Some(&[with_stats_msg]),
        false,
        Duration::ZERO,
    );
    assert_eq!(state_done, "completed");
}

#[test]
fn waiting_user_surfaces_ask_and_routing_gate_without_auto_approving() {
    let tmp = TempDir::new().unwrap();
    let state_path = tmp.path().join("tasks.json");
    let store = TaskStore::new(state_path.clone());
    {
        let lock = store.lock().unwrap();
        let mut map = BTreeMap::new();
        map.insert(
            "gate-task".to_string(),
            TaskRecord {
                session_id: "sess-test-1".to_string(),
                pre_submit_msg_count: 0,
                submitted: true,
                prompt_sha256: sha256_hex("p"),
                created_at_ms: 1_700_000_000_000,
            },
        );
        lock.save_all(&map).unwrap();
    }

    let cfg = BridgeConfig::new(vec![], Some("jcode".into()), Some(state_path)).unwrap();
    let (connector, fake) = FakeConnector::new();
    *fake.hydrate_ask.lock().unwrap() = Some(ApiEvent::AskRequest {
        session_id: "sess-test-1".to_string(),
        request_id: "ask-42".to_string(),
        tool_call_id: "tc-1".to_string(),
        requester_label: None,
        questions: vec![AskQuestion {
            question: "Proceed?".to_string(),
            header: Some("Confirm".to_string()),
            options: vec![
                AskOption {
                    label: "Yes".to_string(),
                    description: None,
                },
                AskOption {
                    label: "No".to_string(),
                    description: None,
                },
            ],
            multi_select: false,
            allow_other: false,
            approval: None,
        }],
        kind: Default::default(),
        revision: Some(1),
        body: None,
        opened_by: None,
    });
    *fake.hydrate_routing_gate.lock().unwrap() = Some(ApiEvent::RoutingGate {
        session_id: "sess-test-1".to_string(),
        gate_id: "gate-7".to_string(),
        reason: "Quota threshold reached".to_string(),
        options: vec![RoutingGateOption::WaitUntil { resets_at: 123456 }],
        limit: None,
        wait: None,
    });

    let engine = ToolEngine::new(cfg, Arc::new(connector));
    let status = engine
        .call_tool("jcode_get_task", json!({ "task_id": "gate-task" }))
        .unwrap();
    assert_eq!(status["state"], json!("waiting_user"));
    assert_eq!(status["pending_asks"][0]["request_id"], json!("ask-42"));
    assert_eq!(
        status["pending_routing_gates"][0]["gate_id"],
        json!("gate-7")
    );
    // Never auto-approved
    assert!(fake.ask_responses.lock().unwrap().is_empty());
    assert!(fake.routing_answers.lock().unwrap().is_empty());

    // Explicit human response forwards cleanly
    let resp_ask = engine
        .call_tool(
            "jcode_respond",
            json!({
                "task_id": "gate-task",
                "kind": "ask",
                "request_id": "ask-42",
                "revision": 1,
                "answers": [{ "selected": ["Yes"] }]
            }),
        )
        .unwrap();
    assert_eq!(resp_ask["ok"], json!(true));
    assert_eq!(fake.ask_responses.lock().unwrap().len(), 1);

    let resp_gate = engine
        .call_tool(
            "jcode_respond",
            json!({
                "task_id": "gate-task",
                "kind": "routing_gate",
                "gate_id": "gate-7",
                "choice": { "kind": "wait" }
            }),
        )
        .unwrap();
    assert_eq!(resp_gate["ok"], json!(true));
    assert_eq!(fake.routing_answers.lock().unwrap().len(), 1);
}

#[test]
fn jsonrpc_mcp_initialize_and_tools_list() {
    let tmp = TempDir::new().unwrap();
    let cfg = BridgeConfig::new(
        vec![],
        Some("jcode".into()),
        Some(tmp.path().join("t.json")),
    )
    .unwrap();
    let (connector, _) = FakeConnector::new();
    let engine = ToolEngine::new(cfg, Arc::new(connector));

    let init = handle_jsonrpc_message(
        &engine,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-03-26" }
        }),
    )
    .unwrap();
    assert_eq!(init["id"], json!(1));
    assert_eq!(init["result"]["protocolVersion"], json!("2025-03-26"));
    assert_eq!(
        init["result"]["serverInfo"]["name"],
        json!("jcode-mcp-bridge")
    );

    // Notification must not emit a reply
    assert!(
        handle_jsonrpc_message(
            &engine,
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            })
        )
        .is_none()
    );

    let list = handle_jsonrpc_message(
        &engine,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }),
    )
    .unwrap();
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        vec![
            "jcode_list_sessions",
            "jcode_list_models",
            "jcode_submit_task",
            "jcode_get_task",
            "jcode_control_task",
            "jcode_respond",
        ]
    );

    let unknown = handle_jsonrpc_message(
        &engine,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "does/not/exist"
        }),
    )
    .unwrap();
    assert_eq!(unknown["error"]["code"], json!(-32601));
}
