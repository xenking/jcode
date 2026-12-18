//! Harness API `close_session` behavior against a real daemon and bridge.
#![cfg(unix)]

use crate::test_support::*;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

type Reader = tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>;

async fn send(writer: &mut tokio::net::unix::OwnedWriteHalf, frame: Value) -> Result<()> {
    writer.write_all(format!("{frame}\n").as_bytes()).await?;
    Ok(())
}

async fn next(reader: &mut Reader) -> Result<Value> {
    let line = timeout(Duration::from_secs(15), reader.next_line())
        .await
        .context("harness frame deadline")??
        .context("harness disconnected")?;
    Ok(serde_json::from_str(&line)?)
}

async fn until(reader: &mut Reader, want: impl Fn(&Value) -> bool) -> Result<Value> {
    loop {
        let frame = next(reader).await?;
        if want(&frame) {
            return Ok(frame);
        }
    }
}

async fn reply_to(reader: &mut Reader, id: u64) -> Result<Value> {
    until(reader, |frame| frame["reply_to"] == id).await
}

async fn connect_api(
    api_socket: &std::path::Path,
) -> Result<(tokio::net::unix::OwnedWriteHalf, Reader)> {
    let socket = timeout(Duration::from_secs(10), async {
        loop {
            match UnixStream::connect(api_socket).await {
                Ok(socket) => break socket,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await?;
    let (read, mut write) = socket.into_split();
    let mut reader = BufReader::new(read).lines();
    send(
        &mut write,
        json!({"v":1,"id":1,"req":"hello","min_version":1,"max_version":1,"client":"close-session-test"}),
    )
    .await?;
    let hello = until(&mut reader, |frame| frame["ev"] == "hello_ok").await?;
    assert!(
        hello["capabilities"]
            .as_array()
            .is_some_and(|caps| caps.contains(&json!("session_close")))
    );
    Ok((write, reader))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn close_session_stops_tool_drops_queue_and_reattaches() -> Result<()> {
    let _env = setup_test_env()?;
    let runtime = tempfile::Builder::new().prefix("jc-close-").tempdir()?;
    let daemon_socket = runtime.path().join("daemon.sock");
    let debug_socket = runtime.path().join("debug.sock");
    let api_socket = runtime.path().join("api.sock");
    let marker = runtime.path().join("tool-marker");
    let mock = Arc::new(MockProvider::new());
    mock.queue_response(vec![
        StreamEvent::TextDelta("running a slow tool".into()),
        StreamEvent::ToolUseStart {
            id: "slow-1".into(),
            name: "bash".into(),
        },
        StreamEvent::ToolInputDelta(
            json!({
                "command": format!("echo started > {}; sleep 2; echo finished >> {}", marker.display(), marker.display())
            })
            .to_string(),
        ),
        StreamEvent::ToolUseEnd,
        StreamEvent::MessageEnd {
            stop_reason: Some("tool_use".into()),
        },
    ]);
    mock.queue_response(vec![
        StreamEvent::TextDelta("after reopen".into()),
        StreamEvent::MessageEnd {
            stop_reason: Some("end_turn".into()),
        },
    ]);
    mock.queue_response(vec![
        StreamEvent::TextDelta("fresh after close".into()),
        StreamEvent::MessageEnd {
            stop_reason: Some("end_turn".into()),
        },
    ]);
    let server = server::Server::new_with_paths(
        mock.clone() as Arc<dyn Provider>,
        daemon_socket.clone(),
        debug_socket.clone(),
    );
    let daemon = tokio::spawn(async move { server.run().await });
    let bridge = tokio::spawn(jcode_harness_api_server::run_bridge(
        api_socket.clone(),
        daemon_socket.clone(),
    ));
    let result = async {
        wait_for_server_ready(&daemon_socket, &debug_socket).await?;
        let (mut writer, mut reader) = connect_api(&api_socket).await?;
        send(
            &mut writer,
            json!({"v":1,"id":2,"req":"create_session","working_dir":runtime.path()}),
        )
        .await?;
        let attached = until(&mut reader, |frame| frame["ev"] == "attached").await?;
        let session = attached["session"]["session_id"].as_str().context("session id")?.to_owned();

        // Unknown id: same error as attach_session gives.
        send(
            &mut writer,
            json!({"v":1,"id":3,"req":"close_session","session_id":"missing-close-session"}),
        )
        .await?;
        let close_unknown = reply_to(&mut reader, 3).await?;
        assert_eq!(close_unknown["ev"], "error");
        assert_eq!(close_unknown["code"], "unknown_session");
        let (mut writer_b, mut reader_b) = connect_api(&api_socket).await?;
        send(
            &mut writer_b,
            json!({"v":1,"id":2,"req":"attach_session","session_id":"missing-close-session"}),
        )
        .await?;
        let attach_unknown = reply_to(&mut reader_b, 2).await?;
        assert_eq!(attach_unknown["ev"], "error");
        assert_eq!(attach_unknown["code"], "unknown_session");
        assert_eq!(close_unknown["message"], attach_unknown["message"]);
        drop(writer_b);

        // Start a turn that runs a slow tool, then queue two more prompts.
        send(
            &mut writer,
            json!({"v":1,"id":10,"req":"queue_prompt","session_id":session,"client_id":"turn-1","content":"run slow tool","mode":"after_yield"}),
        )
        .await?;
        assert_eq!(reply_to(&mut reader, 10).await?["ev"], "ok");
        until(&mut reader, |frame| frame["ev"] == "tool_start" && frame["name"] == "bash").await?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.exists() {
            assert!(Instant::now() < deadline, "slow tool never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for (id, client_id, content) in [
            (11u64, "queued-1", "queued one"),
            (12, "queued-2", "queued two"),
        ] {
            send(
                &mut writer,
                json!({"v":1,"id":id,"req":"queue_prompt","session_id":session,"client_id":client_id,"content":content,"mode":"after_yield"}),
            )
            .await?;
            assert_eq!(reply_to(&mut reader, id).await?["ev"], "ok");
        }

        let started = Instant::now();
        send(
            &mut writer,
            json!({"v":1,"id":20,"req":"close_session","session_id":session}),
        )
        .await?;
        let closed = reply_to(&mut reader, 20).await?;
        assert_eq!(closed["ev"], "session_closed", "close reply: {closed}");
        assert_eq!(closed["session_id"], session);
        assert_eq!(closed["dropped_queued_prompts"], 2);
        assert!(started.elapsed() < Duration::from_secs(5), "close waited for the slow tool");

        // The tool was cancelled, no queued prompt or summary model call started.
        tokio::time::sleep(Duration::from_millis(2300)).await;
        let marker_text = std::fs::read_to_string(&marker).unwrap_or_default();
        assert!(marker_text.contains("started"), "tool never started: {marker_text:?}");
        assert!(!marker_text.contains("finished"), "slow tool survived close: {marker_text:?}");
        assert_eq!(
            mock.captured_models.lock().unwrap().len(),
            1,
            "close started a model call"
        );
        let state = debug_run_command(debug_socket.clone(), "state", Some(&session)).await;
        assert!(
            state.as_ref().is_err_and(|error| error.to_string().contains("Unknown session_id")),
            "session is still loaded after close: {state:?}"
        );

        // Closing an already closed session succeeds with the same reply.
        send(
            &mut writer,
            json!({"v":1,"id":21,"req":"close_session","session_id":session}),
        )
        .await?;
        let closed_again = reply_to(&mut reader, 21).await?;
        assert_eq!(closed_again["ev"], "session_closed");
        assert_eq!(closed_again["session_id"], session);
        assert_eq!(closed_again["dropped_queued_prompts"], 0);

        // A prompt after close is refused and starts no turn.
        send(
            &mut writer,
            json!({"v":1,"id":22,"req":"queue_prompt","session_id":session,"client_id":"after-close","content":"must be refused","mode":"after_yield"}),
        )
        .await?;
        let refused = reply_to(&mut reader, 22).await?;
        assert_eq!(refused["ev"], "error", "prompt after close: {refused}");
        assert_eq!(refused["code"], "unknown_session");
        assert_eq!(mock.captured_models.lock().unwrap().len(), 1);

        // Attaching reopens the persisted history, and the session runs again.
        send(
            &mut writer,
            json!({"v":1,"id":30,"req":"attach_session","session_id":session}),
        )
        .await?;
        let reattached = until(&mut reader, |frame| frame["reply_to"] == 30).await?;
        assert_eq!(reattached["ev"], "attached", "attach after close: {reattached}");
        send(
            &mut writer,
            json!({"v":1,"id":31,"req":"queue_prompt","session_id":session,"client_id":"after-reopen","content":"reopened prompt","mode":"after_yield"}),
        )
        .await?;
        assert_eq!(reply_to(&mut reader, 31).await?["ev"], "ok");
        let mut saw_text = false;
        loop {
            let frame = next(&mut reader).await?;
            if frame["ev"] == "text_delta" && frame["text"] == "after reopen" {
                saw_text = true;
            }
            if frame["ev"] == "turn_done" {
                break;
            }
        }
        assert!(saw_text, "reopened session did not run its turn");
        send(
            &mut writer,
            json!({"v":1,"id":32,"req":"get_history","session_id":session}),
        )
        .await?;
        let history = reply_to(&mut reader, 32).await?;
        let text = history.to_string();
        assert!(text.contains("run slow tool"), "history lost the first prompt: {text}");
        assert!(text.contains("reopened prompt"), "history lost the reopened prompt: {text}");
        assert_eq!(mock.captured_models.lock().unwrap().len(), 2);

        // The same connection can create a fresh session after closing its own.
        send(
            &mut writer,
            json!({"v":1,"id":33,"req":"close_session","session_id":session}),
        )
        .await?;
        assert_eq!(reply_to(&mut reader, 33).await?["ev"], "session_closed");
        send(
            &mut writer,
            json!({"v":1,"id":34,"req":"create_session","working_dir":runtime.path()}),
        )
        .await?;
        let fresh = until(&mut reader, |frame| frame["reply_to"] == 34).await?;
        assert_eq!(fresh["ev"], "attached", "create after close: {fresh}");
        let fresh_id = fresh["session"]["session_id"].as_str().context("fresh session id")?;
        assert_ne!(fresh_id, session);
        send(
            &mut writer,
            json!({"v":1,"id":35,"req":"queue_prompt","session_id":fresh_id,"client_id":"fresh-prompt","content":"fresh prompt","mode":"after_yield"}),
        )
        .await?;
        assert_eq!(reply_to(&mut reader, 35).await?["ev"], "ok");
        let mut saw_fresh = false;
        loop {
            let frame = next(&mut reader).await?;
            if frame["ev"] == "text_delta" && frame["text"] == "fresh after close" {
                saw_fresh = true;
            }
            if frame["ev"] == "turn_done" {
                break;
            }
        }
        assert!(saw_fresh, "fresh session did not run its turn");
        assert_eq!(mock.captured_models.lock().unwrap().len(), 3);
        Ok(())
    }
    .await;
    bridge.abort();
    daemon.abort();
    let _ = bridge.await;
    let _ = daemon.await;
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn close_from_another_connection_releases_the_owner() -> Result<()> {
    let _env = setup_test_env()?;
    let runtime = tempfile::Builder::new().prefix("jc-close-ext-").tempdir()?;
    let daemon_socket = runtime.path().join("daemon.sock");
    let debug_socket = runtime.path().join("debug.sock");
    let api_socket = runtime.path().join("api.sock");
    let mock = Arc::new(MockProvider::new());
    mock.queue_response(vec![
        StreamEvent::TextDelta("after external close".into()),
        StreamEvent::MessageEnd {
            stop_reason: Some("end_turn".into()),
        },
    ]);
    let server = server::Server::new_with_paths(
        mock.clone() as Arc<dyn Provider>,
        daemon_socket.clone(),
        debug_socket.clone(),
    );
    let daemon = tokio::spawn(async move { server.run().await });
    let bridge = tokio::spawn(jcode_harness_api_server::run_bridge(
        api_socket.clone(),
        daemon_socket.clone(),
    ));
    let result = async {
        wait_for_server_ready(&daemon_socket, &debug_socket).await?;
        let (mut owner_writer, mut owner_reader) = connect_api(&api_socket).await?;
        send(
            &mut owner_writer,
            json!({"v":1,"id":2,"req":"create_session","working_dir":runtime.path()}),
        )
        .await?;
        let attached = until(&mut owner_reader, |frame| frame["ev"] == "attached").await?;
        let session = attached["session"]["session_id"].as_str().context("session id")?.to_owned();
        let (mut closer_writer, mut closer_reader) = connect_api(&api_socket).await?;
        send(
            &mut closer_writer,
            json!({"v":1,"id":2,"req":"create_session","working_dir":runtime.path()}),
        )
        .await?;
        assert_eq!(
            until(&mut closer_reader, |frame| frame["reply_to"] == 2).await?["ev"],
            "attached"
        );
        send(
            &mut closer_writer,
            json!({"v":1,"id":3,"req":"close_session","session_id":session}),
        )
        .await?;
        let closed = reply_to(&mut closer_reader, 3).await?;
        assert_eq!(closed["ev"], "session_closed", "external close: {closed}");
        assert_eq!(closed["session_id"], session);

        let (mut writer, mut reader) = connect_api(&api_socket).await?;
        send(
            &mut writer,
            json!({"v":1,"id":2,"req":"attach_session","session_id":session}),
        )
        .await?;
        let reattached = until(&mut reader, |frame| frame["reply_to"] == 2).await?;
        assert_eq!(reattached["ev"], "attached", "reattach after external close: {reattached}");
        send(
            &mut writer,
            json!({"v":1,"id":3,"req":"queue_prompt","session_id":session,"client_id":"external-reopen","content":"run after external close","mode":"after_yield"}),
        )
        .await?;
        assert_eq!(reply_to(&mut reader, 3).await?["ev"], "ok");
        let mut saw = false;
        loop {
            let frame = next(&mut reader).await?;
            if frame["ev"] == "text_delta" && frame["text"] == "after external close" {
                saw = true;
            }
            if frame["ev"] == "turn_done" {
                break;
            }
        }
        assert!(saw, "reattached session did not run");
        Ok(())
    }
    .await;
    bridge.abort();
    daemon.abort();
    let _ = bridge.await;
    let _ = daemon.await;
    result
}
