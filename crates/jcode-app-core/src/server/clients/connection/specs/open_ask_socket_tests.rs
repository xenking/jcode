use super::*;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{Semaphore, mpsc};

const CALL: &str = "open-decision";
const NOTE: &str = "socket answer note";
const REPLAY_NOTICE: &str = "[Open decision card before-exec answered]";

#[derive(Clone)]
struct OpenDecisionProvider {
    calls: Arc<AtomicUsize>,
    observed: mpsc::UnboundedSender<String>,
    pause_second: bool,
    release: Arc<Semaphore>,
}

#[async_trait]
impl Provider for OpenDecisionProvider {
    async fn complete(
        &self,
        messages: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        let text = messages
            .iter()
            .flat_map(|msg| &msg.content)
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let _ = self.observed.send(text);
        let count = self.calls.fetch_add(1, Ordering::SeqCst);
        let events = if count == 0 {
            vec![
                StreamEvent::ToolUseStart { id: CALL.into(), name: "ask".into() },
                StreamEvent::ToolInputDelta(r#"{"action":"open","questions":[{"question":"Which?","options":[{"label":"A"},{"label":"B"}]}]}"#.into()),
                StreamEvent::ToolUseEnd,
                StreamEvent::MessageEnd { stop_reason: Some("tool_use".into()) },
            ]
        } else {
            if count == 1 && self.pause_second {
                self.release.acquire().await.unwrap().forget();
            }
            vec![
                StreamEvent::TextDelta("Provider received its request.".into()),
                StreamEvent::MessageEnd {
                    stop_reason: Some("end_turn".into()),
                },
            ]
        };
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }

    fn name(&self) -> &str {
        "open-decision-provider"
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

async fn send(writer: &mut crate::transport::WriteHalf, message: serde_json::Value) {
    writer
        .write_all(format!("{message}\n").as_bytes())
        .await
        .unwrap();
}

async fn event(
    reader: &mut BufReader<crate::transport::ReadHalf>,
    step: &str,
    predicate: impl Fn(&ServerEvent) -> bool,
) -> ServerEvent {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut line = String::new();
            assert_ne!(
                reader.read_line(&mut line).await.unwrap(),
                0,
                "{step}: disconnected"
            );
            let value = serde_json::from_str(&line).unwrap();
            if predicate(&value) {
                return value;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{step}: timed out"))
}

async fn open_decision_delivery(busy: bool, replay_committed: bool) {
    use crate::server::Server;
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let session_id = if replay_committed {
        "session_recovered_busy_open_decision"
    } else if busy {
        "session_midturn_open_decision"
    } else {
        "session_idle_open_decision"
    };
    let mut session = crate::session::Session::create_with_id(session_id.into(), None, None);
    session.add_message(
        crate::message::Role::User,
        vec![ContentBlock::Text {
            text: "Existing session.".into(),
            cache_control: None,
        }],
    );
    let replay_path = replay_committed.then(|| {
        let record =
            crate::protocol::AskRecord::new(Vec::new(), crate::protocol::AskResponse::declined());
        let delivery =
            crate::wake_store::persist_decision(session_id, "before-exec", &record).unwrap();
        session.add_message(
            crate::message::Role::User,
            vec![ContentBlock::Text {
                text: REPLAY_NOTICE.into(),
                cache_control: None,
            }],
        );
        session.rename_last_message(format!("queued:{}", json!([delivery])));
        crate::wake_store::wake_path(&delivery).unwrap()
    });
    session.save().unwrap();
    let (tx, mut requests) = mpsc::unbounded_channel();
    let provider = Arc::new(OpenDecisionProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        observed: tx,
        pause_second: busy,
        release: Arc::new(Semaphore::new(0)),
    });
    let socket = home._runtime.path().join("open-ask.sock");
    let server = Server::new_with_paths(
        provider.clone(),
        socket.clone(),
        home._runtime.path().join("open-debug.sock"),
    );
    let runtime = server.runtime();
    server.spawn_background_tasks(std::time::Instant::now(), None);
    let daemon = runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());
    let (reader, mut writer) = crate::transport::Stream::connect(&socket)
        .await
        .unwrap()
        .into_split();
    let mut reader = BufReader::new(reader);
    send(&mut writer, json!({"type":"subscribe","id":1,"target_session_id":session_id,"working_dir":home._home.path(),"continue_on_disconnect":true})).await;
    let ServerEvent::SessionId { session_id } = event(&mut reader, "session identity", |e| {
        matches!(e, ServerEvent::SessionId { .. })
    })
    .await
    else {
        unreachable!()
    };
    let session_id = session_id.as_str();
    event(&mut reader, "subscribe", |e| {
        matches!(e, ServerEvent::Done { id: 1 })
    })
    .await;
    send(
        &mut writer,
        json!({"type":"message","id":2,"content":"Ask me to choose without waiting."}),
    )
    .await;
    let ServerEvent::AskUserRequest {
        request_id,
        revision,
        ..
    } = event(&mut reader, "open ask", |e| {
        matches!(e, ServerEvent::AskUserRequest { .. })
    })
    .await
    else {
        unreachable!()
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        for _ in 0..2 {
            requests.recv().await.unwrap();
        }
    })
    .await
    .expect("two initial provider requests");
    if let Some(path) = replay_path {
        crate::server::live_turn::deferred_wake::resume_deferred_wakes(&server.handles);
        tokio::time::timeout(Duration::from_secs(5), async {
            while path.exists()
                && !crate::incoming_message::bound_queue(session_id).is_some_and(|queue| {
                    queue
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|item| item.content.contains(REPLAY_NOTICE))
                })
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("recovered wake must be handled while its original turn is still busy");
    }
    if !busy {
        event(&mut reader, "first turn done", |e| {
            matches!(e, ServerEvent::Done { id: 2 })
        })
        .await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while crate::turn_cancel_registry::has_active_turn(session_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("initial turn must release the reservation");
    }
    send(&mut writer, json!({"type":"ask_user_response","id":3,"request_id":request_id,"response":{"revision":revision,"answers":[{"selected":["B"],"comments":{"B":NOTE}}]}})).await;
    event(&mut reader, "answer accepted", |e| {
        matches!(e, ServerEvent::Done { id: 3 })
    })
    .await;
    if busy {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let queues = server.handles.soft_interrupt_queues.read().await;
                if queues.get(session_id).is_some_and(|queue| {
                    queue
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|pending| pending.content.contains(NOTE))
                }) {
                    break;
                }
                drop(queues);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("busy agent must queue the answer while its provider is still running");
        provider.release.add_permits(1);
    }
    let delivered = tokio::time::timeout(Duration::from_secs(10), requests.recv())
        .await
        .expect("answer must reach provider without another prompt")
        .unwrap();
    assert!(
        delivered.contains(NOTE) && delivered.contains("Which? -> B"),
        "{delivered}"
    );
    if replay_committed {
        assert_eq!(delivered.matches(REPLAY_NOTICE).count(), 1, "{delivered}");
    }

    let answer = crate::tool::interactive::wait(session_id, "verify-wait", request_id)
        .await
        .unwrap()
        .response;
    assert_eq!(answer.answers.as_ref().unwrap()[0].comments["B"], NOTE);
    send(
        &mut writer,
        json!({"type":"get_history_page","id":4,"limit":128}),
    )
    .await;
    let ServerEvent::HistoryPage { fragments, .. } = event(&mut reader, "history page", |e| {
        matches!(e, ServerEvent::HistoryPage { id: 4, .. })
    })
    .await
    else {
        unreachable!()
    };
    let restored = fragments
        .iter()
        .map(|fragment| {
            serde_json::from_str::<serde_json::Value>(fragment["text"].as_str().unwrap()).unwrap()
        })
        .find_map(|row| {
            let tool = &row["message"]["tool"];
            (tool["id"].as_str() == Some(CALL)).then(|| {
                serde_json::from_value::<jcode_harness_api::HistoryTool>(tool.clone()).unwrap()
            })
        })
        .expect("open row was missing from the history page");
    assert_eq!(
        restored
            .ask
            .expect("typed answer was missing from the history page")
            .response,
        answer
    );
    runtime.shutdown().await;
    daemon.await.unwrap();
}

#[tokio::test]
async fn socket_open_ask_reply_wakes_idle_and_survives_restore() {
    open_decision_delivery(false, false).await;
}

#[tokio::test]
async fn socket_open_ask_reply_is_injected_at_busy_turn_boundary() {
    open_decision_delivery(true, false).await;
}

#[tokio::test]
async fn socket_open_ask_reload_replay_does_not_repeat_a_committed_answer() {
    open_decision_delivery(true, true).await;
}
