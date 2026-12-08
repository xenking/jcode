//! Real daemon socket: `get_prompt_previews` returns bounded, text-only owner
//! prompts by the same ordinal as paged `prompt_offset`s.
use super::*;
use crate::server::Server;
use serde_json::json;

const TURNS: usize = 600;

struct NoProvider;

#[async_trait]
impl Provider for NoProvider {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        anyhow::bail!("previews never call the provider")
    }
    fn name(&self) -> &str {
        "prompt-previews"
    }
    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(Self)
    }
}

#[tokio::test]
async fn prompt_previews_over_socket_are_bounded_text_only_and_session_scoped() {
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let session_id = "session_prompt_preview_fixture";
    let text = |text: String| ContentBlock::Text {
        text,
        cache_control: None,
    };
    let mut session = crate::session::Session::create_with_id(session_id.into(), None, None);
    // Ordinal 0: a huge body. Ordinal 1: an image block and an inline data
    // URI. Service rows between turns must not take an ordinal.
    session.add_message(
        crate::message::Role::User,
        vec![text(format!(
            "huge request {}",
            "x ".repeat(2 * 1024 * 1024)
        ))],
    );
    session.add_message(
        crate::message::Role::User,
        vec![
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: "iVBORw0KGgo".repeat(10_000),
            },
            text(format!(
                "look at data:image/png;base64,{} please<system-reminder>internal</system-reminder>",
                "QUJD".repeat(5_000)
            )),
        ],
    );
    session.add_message(
        crate::message::Role::User,
        vec![text(
            "You have 2 incomplete todos. Continue working, or update the todo tool.".into(),
        )],
    );
    session.add_message(
        crate::message::Role::User,
        vec![text("**Background task** `abc` finished".into())],
    );
    for i in 2..TURNS {
        session.add_message(
            crate::message::Role::User,
            vec![text(format!("old request {i}"))],
        );
        session.add_message(
            crate::message::Role::Assistant,
            vec![text(format!("answer {i} {}", "y".repeat(4096)))],
        );
    }
    session.save().unwrap();

    let socket = home._runtime.path().join("previews.sock");
    let server = Server::new_with_paths(
        Arc::new(NoProvider),
        socket.clone(),
        home._runtime.path().join("previews-debug.sock"),
    );
    let runtime = server.runtime();
    let daemon = runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());
    let (reader, mut writer) = crate::transport::Stream::connect(&socket)
        .await
        .unwrap()
        .into_split();
    let mut reader = BufReader::new(reader);
    async fn send(writer: &mut crate::transport::WriteHalf, message: serde_json::Value) {
        writer
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }
    /// The matching event and the byte length of its frame.
    async fn until(
        reader: &mut BufReader<crate::transport::ReadHalf>,
        predicate: impl Fn(&ServerEvent) -> bool,
    ) -> (ServerEvent, usize) {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                let Ok(event) = serde_json::from_str::<ServerEvent>(&line) else {
                    continue;
                };
                if predicate(&event) {
                    return (event, line.len());
                }
            }
        })
        .await
        .expect("socket event timeout")
    }
    send(
        &mut writer,
        json!({"type":"subscribe","id":1,"target_session_id":session_id,"working_dir":home._home.path(),"continue_on_disconnect":true}),
    )
    .await;
    until(&mut reader, |e| matches!(e, ServerEvent::Done { id: 1 })).await;

    // An over-large window is capped; the frame stays small.
    send(
        &mut writer,
        json!({"type":"get_prompt_previews","id":10,"session_id":session_id,"from":0,"limit":100_000}),
    )
    .await;
    let (event, bytes) = until(&mut reader, |e| {
        matches!(
            e,
            ServerEvent::PromptPreviews { id: 10, .. } | ServerEvent::Error { id: 10, .. }
        )
    })
    .await;
    let ServerEvent::PromptPreviews {
        session_id: got,
        total,
        previews,
        ..
    } = event
    else {
        panic!("expected previews, got {event:?}")
    };
    assert_eq!(got, session_id);
    assert_eq!(total, TURNS);
    assert_eq!(previews.len(), crate::protocol::MAX_PROMPT_PREVIEWS);
    assert!(bytes < 256 * 1024, "frame is {bytes} bytes");
    // First marker: the huge body is cut, not shipped.
    assert_eq!(previews[0].ordinal, 0);
    assert!(previews[0].text.starts_with("huge request x x"));
    assert!(previews[0].truncated);
    assert!(previews[0].text.chars().count() <= crate::protocol::PROMPT_PREVIEW_CHARS + 1);
    // Encoded attachments and service blocks are stripped.
    let attached = &previews[1].text;
    assert!(
        attached.contains("look at [attachment] please"),
        "{attached}"
    );
    assert!(!attached.contains("QUJD") && !attached.contains("iVBOR"));
    assert!(!attached.contains("internal"));
    // Service rows took no ordinal.
    assert_eq!(previews[2].text, "old request 2");

    // Middle and last markers.
    for (id, ordinal) in [(11, TURNS / 2), (12, TURNS - 1)] {
        send(
            &mut writer,
            json!({"type":"get_prompt_previews","id":id,"session_id":session_id,"from":ordinal,"limit":1}),
        )
        .await;
        let (event, _) = until(
            &mut reader,
            |e| matches!(e, ServerEvent::PromptPreviews { id: got, .. } if *got == id),
        )
        .await;
        let ServerEvent::PromptPreviews { previews, .. } = event else {
            unreachable!()
        };
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].ordinal, ordinal);
        assert_eq!(previews[0].text, format!("old request {ordinal}"));
    }

    // The ordinal matches the paged history's prompt_offset for the same row,
    // so clicking a marker opens the request its card showed.
    send(
        &mut writer,
        json!({"type":"get_history_page","id":13,"before":null,"limit":2}),
    )
    .await;
    let (event, _) = until(&mut reader, |e| {
        matches!(e, ServerEvent::HistoryPage { id: 13, .. })
    })
    .await;
    let ServerEvent::HistoryPage { fragments, .. } = event else {
        unreachable!()
    };
    let user_row = fragments
        .iter()
        .map(|fragment| {
            serde_json::from_str::<serde_json::Value>(fragment["text"].as_str().unwrap()).unwrap()
        })
        .find(|record| record["message"]["role"] == "user")
        .expect("the newest page holds the last request");
    assert_eq!(user_row["prompt_offset"], TURNS - 1);
    assert_eq!(
        user_row["message"]["content"],
        format!("old request {}", TURNS - 1)
    );

    // Another session's prompts are never served on this attachment.
    send(
        &mut writer,
        json!({"type":"get_prompt_previews","id":14,"session_id":"session_other","from":0,"limit":10}),
    )
    .await;
    let (event, _) = until(&mut reader, |e| {
        matches!(
            e,
            ServerEvent::PromptPreviews { id: 14, .. } | ServerEvent::Error { id: 14, .. }
        )
    })
    .await;
    assert!(matches!(event, ServerEvent::Error { .. }), "{event:?}");

    daemon.abort();
}
