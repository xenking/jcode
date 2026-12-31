//! End-to-end continuation coverage through the ordinary daemon socket protocol.
use super::*;
use serde_json::json;
use std::sync::atomic::AtomicUsize;

#[derive(Clone, Default)]
struct ContinuationProvider {
    calls: Arc<AtomicUsize>,
    continuation_started: Arc<tokio::sync::Notify>,
    release_continuation: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl Provider for ContinuationProvider {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 1 {
            self.continuation_started.notify_one();
            self.release_continuation.notified().await;
        }
        Ok(Box::pin(stream::iter([
            Ok(StreamEvent::TextDelta(format!("model turn {}", call + 1))),
            Ok(StreamEvent::MessageEnd {
                stop_reason: Some("end_turn".into()),
            }),
        ])))
    }

    fn name(&self) -> &str {
        "daemon-continuation-socket-test"
    }

    fn supports_compaction(&self) -> bool {
        false
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

async fn send(writer: &mut crate::transport::WriteHalf, value: serde_json::Value) {
    writer
        .write_all(format!("{value}\n").as_bytes())
        .await
        .unwrap();
}

async fn receive(reader: &mut BufReader<crate::transport::ReadHalf>) -> ServerEvent {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).await.unwrap() > 0);
        serde_json::from_str(&line).unwrap()
    })
    .await
    .expect("daemon socket event timeout")
}

#[cfg(unix)]
#[tokio::test]
async fn reopened_worker_budget_is_owner_adjustable_and_still_enforced() {
    use jcode_base::worker_budget::{admit_tool, register_spawn};
    use jcode_session_types::{SpawnGrant, SpawnLimits};

    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let project = home._home.path();
    let mut worker = crate::session::Session::create(None, Some("Budget fixture".into()));
    worker.apply_workspace(crate::session::Workspace {
        working_dir: Some(project.to_string_lossy().into_owned()),
        ..worker.workspace()
    });
    worker.save().unwrap();
    let id = worker.id();
    register_spawn(
        id,
        Some(&SpawnGrant {
            limits: SpawnLimits {
                tool_calls: Some(1),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .unwrap();
    admit_tool(id, false).unwrap();
    assert!(admit_tool(id, false).is_err());

    for restart in [false, true] {
        let provider = ContinuationProvider {
            calls: Arc::new(AtomicUsize::new(0)),
            continuation_started: Arc::new(tokio::sync::Notify::new()),
            release_continuation: Arc::new(tokio::sync::Notify::new()),
        };
        let socket = home
            ._runtime
            .path()
            .join(if restart { "b.sock" } else { "a.sock" });
        let server = crate::server::Server::new_with_paths(
            Arc::new(provider.clone()),
            socket.clone(),
            home._runtime.path().join("debug.sock"),
        );
        let runtime = server.runtime();
        let daemon =
            runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());
        let (read, mut write) = crate::transport::Stream::connect(&socket)
            .await
            .unwrap()
            .into_split();
        let mut read = BufReader::new(read);
        send(&mut write, json!({"type":"subscribe","id":1,"target_session_id":if restart { Some(id) } else { None },"working_dir":project})).await;
        while !matches!(receive(&mut read).await, ServerEvent::Done { id: 1 }) {}
        if !restart {
            let reply = budget_command(&mut read, &mut write, &[]).await;
            assert_eq!(reply, json!({"budget":null}));
            send(&mut write, json!({"type":"runtime_command","id":3,"command":"worker_budget","args":["extend", "tool_calls=2", id]})).await;
            loop {
                match receive(&mut read).await {
                    ServerEvent::Error { id: 3, .. } => break,
                    ServerEvent::RuntimeCommandResult { id: 3, .. } => {
                        panic!("foreign worker extension accepted")
                    }
                    _ => {}
                }
            }
            assert!(admit_tool(id, false).is_err());

            send(
                &mut write,
                json!({"type":"resume_session","id":4,"session_id":id}),
            )
            .await;
            while !matches!(receive(&mut read).await, ServerEvent::Done { id: 4 }) {}
            let reply = budget_command(&mut read, &mut write, &[]).await;
            assert_eq!(reply["budget"]["tool_calls"], json!({"used":1,"limit":1}));
            let reply = budget_command(&mut read, &mut write, &["extend", "tool_calls=2"]).await;
            assert_eq!(reply["budget"]["tool_calls"], json!({"used":1,"limit":3}));
        } else {
            let reply = budget_command(&mut read, &mut write, &[]).await;
            assert_eq!(reply["budget"]["tool_calls"], json!({"used":1,"limit":3}));
            admit_tool(id, false).unwrap();
            admit_tool(id, false).unwrap();
            assert!(
                admit_tool(id, false)
                    .unwrap_err()
                    .to_string()
                    .contains("tool_calls 3/3")
            );
        }
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
        drop((read, write));
        runtime.shutdown().await;
        daemon.await.unwrap();
    }
}

#[cfg(unix)]
async fn budget_command(
    read: &mut BufReader<crate::transport::ReadHalf>,
    write: &mut crate::transport::WriteHalf,
    args: &[&str],
) -> serde_json::Value {
    send(
        write,
        json!({"type":"runtime_command","id":2,"command":"worker_budget","args":args}),
    )
    .await;
    loop {
        match receive(read).await {
            ServerEvent::RuntimeCommandResult { id: 2, data, .. } => return data,
            ServerEvent::Error { id: 2, message, .. } => {
                panic!("worker_budget command failed: {message}")
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn ordinary_socket_finishes_before_its_batched_todo_reminder() {
    continuation_socket_workflow(false).await;
}

#[tokio::test]
async fn second_socket_can_disable_auto_poke_during_a_continuation() {
    continuation_socket_workflow(true).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_compact_acknowledges_before_active_turn_releases_agent() {
    use jcode_sdk::{ApiEvent, ConnectOptions, JcodeClient};

    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let provider = ContinuationProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        continuation_started: Arc::new(tokio::sync::Notify::new()),
        release_continuation: Arc::new(tokio::sync::Notify::new()),
    };
    let daemon_socket = home._runtime.path().join("compact-daemon.sock");
    let api_socket = home._runtime.path().join("compact-api.sock");
    let server = crate::server::Server::new_with_paths(
        Arc::new(provider.clone()),
        daemon_socket.clone(),
        home._runtime.path().join("compact-debug.sock"),
    );
    let runtime = server.runtime();
    let daemon =
        runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&daemon_socket).unwrap());
    let bridge = tokio::spawn(jcode_harness_api_server::run_bridge(
        api_socket.clone(),
        daemon_socket,
    ));
    let wait = Duration::from_secs(5);
    tokio::time::timeout(wait, async {
        while !api_socket.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("bridge did not start");

    let project = home._home.path().to_string_lossy().into_owned();
    let worker = tokio::task::spawn_blocking(move || {
        let client = JcodeClient::connect(ConnectOptions {
            socket_path: Some(api_socket),
            client_name: "desktop-compact-test".into(),
            request_timeout: Some(wait),
            ensure_runtime: false,
            ..Default::default()
        })
        .unwrap();
        let session = client.create_session(Some(project)).unwrap();
        let events = client.events(Some(&session.session_id));
        client
            .send_message(&session.session_id, "first turn", vec![], None)
            .unwrap();
        while !matches!(
            events.next_timeout(wait).expect("first turn timeout"),
            ApiEvent::TurnDone { .. }
        ) {}
        client
            .send_message(&session.session_id, "held turn", vec![], None)
            .unwrap();
        tokio::runtime::Handle::current().block_on(async {
            tokio::time::timeout(wait, provider.continuation_started.notified())
                .await
                .expect("held turn did not start");
        });

        let ack = client.compact(&session.session_id);
        provider.release_continuation.notify_one();
        assert_eq!(
            ack.expect("/compact must acknowledge while the turn is still held"),
            "Context compaction queued."
        );
        loop {
            if let ApiEvent::BackgroundProgress {
                task_id,
                summary,
                done: true,
                ..
            } = events
                .next_timeout(wait)
                .expect("compaction failure event timeout")
                && task_id == "context-compaction"
            {
                assert!(
                    summary.contains("Manual compaction is not available"),
                    "{summary}"
                );
                break;
            }
        }
    })
    .await;
    bridge.abort();
    runtime.shutdown().await;
    daemon.await.unwrap();
    worker.unwrap();
}

async fn continuation_socket_workflow(disable_from_observer: bool) {
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let provider = ContinuationProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        continuation_started: Arc::new(tokio::sync::Notify::new()),
        release_continuation: Arc::new(tokio::sync::Notify::new()),
    };
    let sessions: SessionAgents =
        Arc::new(crate::server::SessionManager::from_agents(HashMap::new()));
    let (connect, context) = daemon_connections_with_state(
        provider.clone(),
        sessions.clone(),
        Default::default(),
        Default::default(),
    );
    let (task, mut reader, mut writer) = connect();
    send(
        &mut writer,
        json!({"type":"subscribe","id":1,"working_dir":home._home.path()}),
    )
    .await;
    while !matches!(receive(&mut reader).await, ServerEvent::Done { id: 1 }) {}
    let session_id = sessions.snapshot().await.keys().next().unwrap().clone();
    let mut observer = if disable_from_observer {
        let (task, mut reader, mut writer) = connect();
        send(&mut writer, json!({"type":"subscribe","id":10,"target_session_id":session_id,"working_dir":home._home.path()})).await;
        while !matches!(receive(&mut reader).await, ServerEvent::Done { id: 10 }) {}
        Some((task, reader, writer))
    } else {
        None
    };
    crate::todo::save_todos(
        &session_id,
        &[crate::todo::TodoItem {
            id: "unfinished".into(),
            content: "Finish the ordinary client task".into(),
            status: "pending".into(),
            priority: "high".into(),
            ..Default::default()
        }],
    )
    .unwrap();
    send(
        &mut writer,
        json!({"type":"message","id":2,"content":"work on the pending task"}),
    )
    .await;
    loop {
        let event = receive(&mut reader).await;
        assert!(
            !matches!(event, ServerEvent::Error { .. }),
            "unexpected error: {event:?}"
        );
        if matches!(event, ServerEvent::Done { id: 2 }) {
            break;
        }
    }
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        1,
        "normal response finishes before the reminder"
    );
    use crate::server::reminders;
    let due = reminders::deadline(&session_id).expect("todo reminder persisted");
    assert!(!reminders::flush_at(&session_id, &sessions, &context, due - 1).await);
    tokio::time::timeout(Duration::from_secs(10), async {
        // Done can reach the socket before the actor releases the publication pin.
        crate::turn_activity::global()
            .wait_until_idle(&session_id)
            .await;
        assert!(reminders::flush_at(&session_id, &sessions, &context, due).await);
        provider.continuation_started.notified().await;
    })
    .await
    .expect("the batched reminder starts a separate turn");

    if let Some((_, observer_reader, observer_writer)) = observer.as_mut() {
        for (id, args, enabled) in [(11, json!([]), true), (12, json!(["off"]), false)] {
            send(
                observer_writer,
                json!({"type":"runtime_command","id":id,"command":"poke","args":args}),
            )
            .await;
            loop {
                match receive(observer_reader).await {
                    ServerEvent::Error {
                        id: got, message, ..
                    } if got == id => {
                        panic!("control rejected while busy: {message}");
                    }
                    ServerEvent::RuntimeCommandResult { id: got, data, .. } if got == id => {
                        assert_eq!(data["poke_enabled"], enabled);
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    }
    provider.release_continuation.notify_one();
    let mut wake_rows = 0;
    loop {
        let event = receive(&mut reader).await;
        let event = match event {
            ServerEvent::TurnEvent { event, .. } => *event,
            event => event,
        };
        match event {
            ServerEvent::Error { message, .. } => panic!("unexpected error: {message}"),
            ServerEvent::SoftInterruptInjected {
                display_role: Some(role),
                ..
            } if jcode_session_types::WakeKinds::from_display_role(&role).is_some() => {
                wake_rows += 1
            }
            ServerEvent::Done { id: 0 } => break,
            _ => {}
        }
    }
    assert_eq!(wake_rows, 1);
    let expected = 1 + usize::from(crate::todo::followup::INCOMPLETE_TODO_MAX_ATTEMPTS);
    assert_eq!(provider.calls.load(Ordering::SeqCst), expected);
    if disable_from_observer {
        assert_eq!(reminders::deadline(&session_id), None);
    }
    // An ordered protocol barrier detects queued duplicate terminals without
    // relying on a sleep or racing the daemon's final event publication.
    send(&mut writer, json!({"type":"get_history","id":3})).await;
    loop {
        let event = receive(&mut reader).await;
        assert!(
            !matches!(event, ServerEvent::Done { id: 2 }),
            "duplicate final Done"
        );
        if matches!(event, ServerEvent::History { id: 3, .. }) {
            break;
        }
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), expected);
    task.abort();
    let _ = task.await;
    if let Some((task, _, _)) = observer {
        task.abort();
        let _ = task.await;
    }
}

use crate::server::live_turn::LiveTurnSwarmContext;

type TestConnection = (
    tokio::task::JoinHandle<Result<()>>,
    BufReader<crate::transport::ReadHalf>,
    crate::transport::WriteHalf,
);

fn daemon_connections_with_state(
    provider: impl Provider + Clone + 'static,
    sessions: SessionAgents,
    client_connections: Arc<RwLock<HashMap<String, ClientConnectionInfo>>>,
    swarm_members: Arc<RwLock<HashMap<String, SwarmMember>>>,
) -> (impl Fn() -> TestConnection, LiveTurnSwarmContext) {
    let global_session_id = Arc::new(RwLock::new(String::new()));
    let client_count = Arc::new(RwLock::new(0usize));
    let swarms_by_id = Arc::new(RwLock::new(HashMap::new()));
    let shared_context = Arc::new(RwLock::new(HashMap::new()));
    let swarm_plans = Arc::new(RwLock::new(HashMap::new()));
    let swarm_coordinators = Arc::new(RwLock::new(HashMap::new()));
    let file_touch = FileTouchService::new();
    let channel_subscriptions = Arc::new(RwLock::new(HashMap::new()));
    let channel_subscriptions_by_session = Arc::new(RwLock::new(HashMap::new()));
    let client_debug_state = Arc::new(RwLock::new(ClientDebugState::default()));
    let (debug_response_tx, _) = broadcast::channel(8);
    let event_history = Arc::new(RwLock::new(std::collections::VecDeque::new()));
    let event_counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (swarm_event_tx, _) = broadcast::channel(8);
    let shutdown_signals = Arc::new(RwLock::new(HashMap::new()));
    let soft_interrupt_queues: SessionInterruptQueues = Arc::new(RwLock::new(HashMap::new()));
    let mcp_pool = Arc::new(crate::mcp::SharedMcpPool::from_default_config());
    let context = LiveTurnSwarmContext::new(
        &swarm_members,
        &swarms_by_id,
        &event_history,
        &event_counter,
        &swarm_event_tx,
    );
    let connect = move || {
        let (server, client) = crate::transport::Stream::pair().unwrap();
        let task = tokio::spawn(handle_client(
            server,
            ClientEnv {
                sessions: sessions.clone(),
                provider_template: Arc::new(provider.clone()),
                global_session_id: global_session_id.clone(),
                client_count: client_count.clone(),
                client_connections: client_connections.clone(),
                swarm_members: swarm_members.clone(),
                swarms_by_id: swarms_by_id.clone(),
                shared_context: shared_context.clone(),
                swarm_plans: swarm_plans.clone(),
                swarm_coordinators: swarm_coordinators.clone(),
                file_touch: file_touch.clone(),
                channel_subscriptions: channel_subscriptions.clone(),
                channel_subscriptions_by_session: channel_subscriptions_by_session.clone(),
                client_debug_state: client_debug_state.clone(),
                client_debug_response_tx: debug_response_tx.clone(),
                event_history: event_history.clone(),
                event_counter: event_counter.clone(),
                swarm_event_tx: swarm_event_tx.clone(),
                server_name: "jcode-test".into(),
                server_icon: "test".into(),
                mcp_pool: mcp_pool.clone(),
                shutdown_signals: shutdown_signals.clone(),
                soft_interrupt_queues: soft_interrupt_queues.clone(),
                await_members_runtime: AwaitMembersRuntime::default(),
                swarm_mutation_runtime: SwarmMutationRuntime::default(),
            },
            None,
        ));
        let (reader, writer) = client.into_split();
        (task, BufReader::new(reader), writer)
    };
    (connect, context)
}

async fn receive_session_id(reader: &mut BufReader<crate::transport::ReadHalf>) -> String {
    loop {
        match receive(reader).await {
            ServerEvent::SessionId { session_id } => return session_id,
            ServerEvent::Error { message, .. } => panic!("unexpected error: {message}"),
            _ => {}
        }
    }
}

#[path = "client_lifecycle_tests/hosted_reopen.rs"]
mod hosted_reopen;

#[path = "client_lifecycle_tests/mobile_close.rs"]
mod mobile_close;

#[path = "client_lifecycle_tests/video_delivery.rs"]
mod video_delivery;
