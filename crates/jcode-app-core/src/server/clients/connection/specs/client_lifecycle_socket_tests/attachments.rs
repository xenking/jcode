//! Provider attachment and positioned-paste delivery over the daemon socket.

use super::*;

#[tokio::test]
async fn attachments_reach_the_provider_over_daemon_socket() {
    use serde_json::json;
    let js =
        std::iter::once("const load = async () => tools.mcp__demo__gitlab_api_get();".to_owned())
            .chain((1..15).map(|n| format!("// JS line {n}")))
            .collect::<Vec<_>>()
            .join("\n");
    let markdown = ["# Notes", "- Review this", "## 文字起こし"]
        .into_iter()
        .map(str::to_owned)
        .chain((1..=147).map(|n| format!("{n:02}:00 transcript paragraph")))
        .collect::<Vec<_>>()
        .join("\n");
    let compact = "Inspect the JS.[#paste 1]Now compare.[#paste 2]That is all.";
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let provider = TerminalSocketProvider::default();
    let socket = home._runtime.path().join("attachments.sock");
    let server = crate::server::Server::new_with_paths(
        Arc::new(provider.clone()),
        socket.clone(),
        home._runtime.path().join("attachments-debug.sock"),
    );
    let runtime = server.runtime();
    let handle = runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());
    let (reader, mut writer) = crate::transport::Stream::connect(&socket)
        .await
        .unwrap()
        .into_split();
    let mut reader = BufReader::new(reader);
    writer
        .write_all(
            format!(
                "{}\n",
                json!({"type":"subscribe","id":1,"working_dir":home._home.path()})
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        if matches!(
            serde_json::from_str::<ServerEvent>(&line).unwrap(),
            ServerEvent::Done { id: 1 }
        ) {
            break;
        }
    }
    writer
        .write_all(
            format!(
                "{}\n",
                json!({"type":"message","id":2,"content":compact,"attachments":[
                    {"type":"file","name":"example.rs","mime":"text/plain","size":3,"data":"YWJj"},
                    {"type":"file","name":"image.png","mime":"image/png","size":3,"data":"AQID"},
                    {"type":"pasted_text","text":"one\ntwo"},
                    {"type":"pasted_text","text":js,"anchor":1},
                    {"type":"pasted_text","text":markdown,"anchor":2}
                ]})
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), provider.first_started.notified())
        .await
        .unwrap();
    let messages = provider.messages.lock().unwrap().clone();
    let expected = format!(
        "Inspect the JS.\n\n[Paste #1: javascript, {} bytes]\n```javascript\n{js}\n```\n\nNow compare.\n\n[Paste #2: markdown, {} bytes]\n```markdown\n{markdown}\n```\n\nThat is all.\n\n[Attachment: example.rs (text/plain, 3 bytes)]\nabc\n\n[Attached image: image.png (image/png, 3 bytes)]\n\n[Pasted text]\none\ntwo",
        js.len(),
        markdown.len(),
    );
    assert!(
        messages[0].iter().any(|text| text.ends_with(&expected)),
        "captured provider user messages: {:?}",
        messages[0]
    );
    assert!(provider.images.lock().unwrap()[0].contains(&("image/png".into(), "AQID".into())));
    provider.finish_first.notify_one();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if matches!(
                serde_json::from_str::<ServerEvent>(&line).unwrap(),
                ServerEvent::Done { id: 2 }
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();
    writer
        .write_all(b"{\"type\":\"get_history\",\"id\":3}\n")
        .await
        .unwrap();
    let history = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if let ServerEvent::History {
                id: 3,
                session_id,
                messages,
                ..
            } = serde_json::from_str::<ServerEvent>(&line).unwrap()
            {
                break (session_id, messages);
            }
        }
    })
    .await
    .unwrap();
    let user = history
        .1
        .iter()
        .find(|message| message.role == "user")
        .unwrap();
    assert_eq!(user.content, compact);
    assert_eq!(user.attachments.len(), 5);
    assert!(
        matches!(&user.attachments[2], jcode_session_types::StoredAttachment::PastedText { text, .. } if text == "one\ntwo")
    );
    assert_eq!(
        &user.attachments[3..],
        &[
            jcode_session_types::StoredAttachment::PastedText {
                text: js,
                anchor: Some(1)
            },
            jcode_session_types::StoredAttachment::PastedText {
                text: markdown,
                anchor: Some(2)
            },
        ]
    );
    let persisted = crate::session::Session::load(&history.0).unwrap();
    assert!(persisted.iter_messages().any(|message| {
        message
            .attachment_data
            .as_ref()
            .is_some_and(|data| data.display_content == compact && data.items == user.attachments)
    }));
    drop(writer);
    drop(reader);
    runtime.shutdown().await;
    handle.await.unwrap();
}
