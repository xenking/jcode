use super::*;
use serde_json::json;
use std::path::Path;

#[tokio::test]
async fn desktop_socket_capabilities_filter_live_catalog_without_rekeying_eager_tools() {
    sdk_socket_workflow(true, false, false).await;
}

pub(super) async fn send(writer: &mut crate::transport::WriteHalf, value: serde_json::Value) {
    writer
        .write_all(format!("{value}\n").as_bytes())
        .await
        .unwrap();
}
pub(super) async fn until(
    reader: &mut BufReader<crate::transport::ReadHalf>,
    predicate: impl Fn(&ServerEvent) -> bool,
) -> ServerEvent {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            let event: ServerEvent = serde_json::from_str(&line).unwrap();
            if predicate(&event) {
                return event;
            }
        }
    })
    .await
    .expect("daemon event timeout")
}

pub(super) async fn assert_history_bootstrap_and_todo_pushes(
    client_writer: &mut crate::transport::WriteHalf,
    client_reader: &mut BufReader<crate::transport::ReadHalf>,
    sessions: &SessionAgents,
    identity_capability: bool,
) {
    send(client_writer, json!({"type":"get_history","id":99})).await;
    let saw_bootstrap = std::cell::Cell::new(false);
    until(client_reader, |e| {
        if matches!(e, ServerEvent::TurnState { .. }) {
            saw_bootstrap.set(true);
        }
        matches!(e, ServerEvent::History { id: 99, .. })
    })
    .await;
    assert_eq!(
        saw_bootstrap.get(),
        identity_capability,
        "bootstrap must be negotiated"
    );
    {
        let session_id = sessions.snapshot().await.keys().next().unwrap().clone();
        let todos: Vec<crate::todo::TodoItem> = serde_json::from_value(json!([
            {"id":"pushed","content":"Pushed without a poll","priority":"high","status":"in_progress"}
        ]))
        .unwrap();
        crate::todo::save_todos(&session_id, &todos).unwrap();
        let pushed = until(client_reader, |event| {
            matches!(event, ServerEvent::Todos { .. })
        })
        .await;
        assert!(
            matches!(&pushed, ServerEvent::Todos { session_id: id, payload, pushes: true }
                if *id == session_id && payload.contains("Pushed without a poll")),
            "unexpected todo push: {pushed:?}"
        );
        // Another session's write must not reach this client. Bus events are
        // delivered in order, so a leaked push would arrive before the push
        // for the write to this session that follows it.
        crate::todo::save_todos("some-other-session", &todos).unwrap();
        let second: Vec<crate::todo::TodoItem> = serde_json::from_value(json!([
            {"id":"pushed","content":"Second push","priority":"high","status":"completed"}
        ]))
        .unwrap();
        crate::todo::save_todos(&session_id, &second).unwrap();
        let next = until(client_reader, |event| {
            matches!(event, ServerEvent::Todos { .. })
        })
        .await;
        assert!(
            matches!(&next, ServerEvent::Todos { session_id: id, payload, .. }
                if *id == session_id && payload.contains("Second push")),
            "expected only this session's second write, got: {next:?}"
        );
    }
}

pub(super) async fn assert_history_window(history_stream: crate::transport::Stream, home: &Path) {
    let (reader, mut writer) = history_stream.into_split();
    let mut reader = BufReader::new(reader);
    for recent in [None, Some(2), None, Some(3)] {
        let mut subscribe = json!({"type":"subscribe","id":101,"working_dir":home});
        if let Some(size) = recent {
            // Deliberately stale prefix state must not leak into later requests.
            subscribe["history_base"] = json!({"count":4,"fingerprint":123,"recent_messages":size});
        }
        send(&mut writer, subscribe).await;
        until(&mut reader, |e| matches!(e, ServerEvent::Done { id: 101 })).await;
        send(
            &mut writer,
            json!({"type":"resume_session","id":102,"session_id":"sdk_other_session"}),
        )
        .await;
        let event = until(&mut reader, |e| {
            matches!(e, ServerEvent::History { id: 102, .. })
        })
        .await;
        let expected = recent.map_or(8, |size| size + 1);
        let ServerEvent::History {
            messages,
            messages_base_count,
            ..
        } = event
        else {
            unreachable!()
        };
        assert_eq!(messages.len(), expected, "resume recent={recent:?}");
        assert_eq!(messages_base_count, None);
        assert_eq!(messages.last().unwrap().content, "history 7");
        until(&mut reader, |e| matches!(e, ServerEvent::Done { id: 102 })).await;
        send(&mut writer, json!({"type":"get_history","id":103})).await;
        let event = until(&mut reader, |e| {
            matches!(e, ServerEvent::History { id: 103, .. })
        })
        .await;
        let ServerEvent::History {
            messages,
            messages_base_count,
            ..
        } = event
        else {
            unreachable!()
        };
        assert_eq!(messages.len(), expected, "get_history recent={recent:?}");
        assert_eq!(messages_base_count, None);
    }
    drop(writer);
    drop(reader);
}

pub(super) async fn assert_desktop_capability_contract(
    client_writer: &mut crate::transport::WriteHalf,
    client_reader: &mut BufReader<crate::transport::ReadHalf>,
    sessions: &SessionAgents,
    terminal_provider: &TerminalSocketProvider,
    home: &Path,
) {
    let mut previous = None;
    let mut previous_tools_hash = None;
    terminal_provider.finish_first.notify_one();
    for (index, (capability, applets)) in [
        (false, None),
        (true, None),
        (false, Some(true)),
        (true, Some(false)),
        (false, None),
    ]
    .into_iter()
    .enumerate()
    {
        let id = 100 + index as u64 * 2;
        let mut request = json!({
            "type": "subscribe",
            "id": id,
            "working_dir": home,
            "supports_pdf_panels": true,
            "supports_user_response": capability,
        });
        if let Some(enabled) = applets {
            request["supports_applets"] = json!(enabled);
        }
        send(client_writer, request).await;
        until(
            client_reader,
            |e| matches!(e, ServerEvent::Done { id: done } if *done == id),
        )
        .await;
        send(client_writer, json!({"type":"list_tools","id":id + 1})).await;
        let ServerEvent::Tools { tools, .. } = until(
            client_reader,
            |e| matches!(e, ServerEvent::Tools { id: listed, .. } if *listed == id + 1),
        )
        .await
        else {
            panic!("expected tool list")
        };
        assert!(tools.iter().any(|tool| tool.name == "applet"));
        // Retired in this fork: a new session never lists it, whatever the
        // client supports. Execution keeps working for restored sessions.
        assert!(!tools.iter().any(|tool| tool.name == "user_response"));
        let catalog = serde_json::to_value(
            tools
                .into_iter()
                .filter(|tool| tool.name != "user_response")
                .collect::<Vec<_>>(),
        )
        .unwrap();
        if let Some(previous) = previous.replace(catalog.clone()) {
            assert_eq!(previous, catalog);
        }
        let agent = sessions.snapshot().await.values().next().unwrap().clone();
        let agent = agent.lock().await;
        for (name, input, supported) in [
            ("user_response", json!({"content":"# Hello"}), true),
            (
                "applet",
                json!({"action":"list"}),
                applets.unwrap_or(capability),
            ),
        ] {
            let result = agent.execute_tool(name, input).await;
            if supported {
                assert!(result.is_ok(), "{name}: {result:?}");
                if name == "user_response" {
                    let output = result.unwrap().output;
                    assert_eq!(output.contains("# Hello"), !capability, "{output}");
                }
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("no Desktop client attached")
                );
            }
        }
        drop(agent);

        let prompt_id = id + 20;
        send(
            client_writer,
            json!({"type":"message","id":prompt_id,"content":"Check the tool cache key."}),
        )
        .await;
        let ServerEvent::KvCacheRequest { tools_hash, .. } = until(client_reader, |event| {
            matches!(event, ServerEvent::KvCacheRequest { .. })
        })
        .await
        else {
            unreachable!();
        };
        if let Some(previous_tools_hash) = previous_tools_hash.replace(tools_hash) {
            assert_eq!(previous_tools_hash, tools_hash);
        }
        until(
            client_reader,
            |event| matches!(event, ServerEvent::Done { id } if *id == prompt_id),
        )
        .await;
    }
}
