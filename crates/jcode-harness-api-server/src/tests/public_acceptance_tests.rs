use super::*;
use serde_json::json;
use std::ffi::OsString;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

#[tokio::test(flavor = "multi_thread")]
async fn stdio_stream_handshake_ping_and_eof() {
    let path = std::env::temp_dir().join(format!(
        "jcode-stdio-{}-{}.sock",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let listener = UnixListener::bind(&path).unwrap();
    let (client, bridge) = tokio::io::duplex(4096);
    let (read, write) = tokio::io::split(bridge);
    let task = tokio::spawn(run_bridge_stream(read, write, path.clone()));
    let (client_read, mut client_write) = tokio::io::split(client);
    let mut reader = BufReader::new(client_read);
    write_json_line(
        &mut client_write,
        &json!({"v":1,"id":1,"req":"hello","min_version":1,"max_version":1,"client":"stdio-test"}),
    )
    .await
    .unwrap();
    let (_daemon, _) = listener.accept().await.unwrap();
    let (probe, _) = listener.accept().await.unwrap();
    let mut probe = BufReader::new(probe);
    let mut probe_line = String::new();
    probe.read_line(&mut probe_line).await.unwrap();
    write_json_line(probe.get_mut(), &json!({"type":"pong","id":0}))
        .await
        .unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["ev"],
        "hello_ok"
    );
    write_json_line(&mut client_write, &json!({"v":1,"id":2,"req":"ping"}))
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let pong: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(pong["ev"], "pong");
    assert_eq!(pong["reply_to"], 2);
    drop(client_write);
    drop(reader);
    tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(listener);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn stdio_does_not_confirm_handshake_when_native_daemon_is_missing() {
    let (mut client, bridge) = tokio::io::duplex(4096);
    let (read, write) = tokio::io::split(bridge);
    let task = tokio::spawn(run_bridge_stream(
        read,
        write,
        PathBuf::from("/nonexistent-jcode-stdio-test/daemon.sock"),
    ));
    write_json_line(
        &mut client,
        &json!({"v":1,"id":1,"req":"hello","min_version":1,"max_version":1}),
    )
    .await
    .unwrap();
    let error = task.await.unwrap().unwrap_err();
    assert!(error.to_string().contains("connect legacy socket"));
}

struct JcodeHomeGuard(Option<OsString>);

impl Drop for JcodeHomeGuard {
    fn drop(&mut self) {
        match self.0.take() {
            Some(value) => jcode_env::set_var("JCODE_HOME", value),
            None => jcode_env::remove_var("JCODE_HOME"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn public_socket_keeps_its_attachment_after_another_sessions_state() {
    let _home_lock = jcode_base::storage::lock_test_env();
    // Unix socket paths are capped near 104 bytes; macOS TMPDIR alone is ~50.
    let root = std::path::Path::new("/tmp").join(format!(
        "jcode-api-attachment-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let previous_home = jcode_env::var_os("JCODE_HOME");
    jcode_env::set_var("JCODE_HOME", &root);
    let _home_guard = JcodeHomeGuard(previous_home);
    let sessions = root.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join("session_alpha.json"),
        json!({"working_dir": "/workspace/alpha", "messages": []}).to_string(),
    )
    .unwrap();
    let api_path = root.join("api.sock");
    let legacy_path = root.join("legacy.sock");
    let legacy_listener = UnixListener::bind(&legacy_path).unwrap();

    let fake_daemon = tokio::spawn(async move {
        let (stream, _) = legacy_listener.accept().await.unwrap();
        let (probe, _) = legacy_listener.accept().await.unwrap();
        let mut probe = BufReader::new(probe);
        let mut probe_line = String::new();
        probe.read_line(&mut probe_line).await.unwrap();
        write_json_line(
            probe.get_mut(),
            &json!({"type":"pong","id":0,"capabilities":["runtime_commands"]}),
        )
        .await
        .unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut attached_state_id = None;
        while let Some(line) = lines.next_line().await.unwrap() {
            let request: Value = serde_json::from_str(&line).unwrap();
            match request["type"].as_str() {
                Some("state") if attached_state_id.is_none() => {
                    let id = request["id"].as_u64().unwrap();
                    attached_state_id = Some(id);
                    write_json_line(
                        &mut write,
                        &json!({"type":"state", "id":id, "session_id":"session_alpha"}),
                    )
                    .await
                    .unwrap();
                }
                Some("message") => {
                    if request["content"] == "public boundary prompt" {
                        continue;
                    }
                    assert_eq!(request["content"], "hello");
                    assert_eq!(request["active_skill"], "poteto-mode");
                    return;
                }
                _ => {}
            }
            if attached_state_id.is_some() {
                write_json_line(
                    &mut write,
                    &json!({"type":"state", "id":999_999, "session_id":"session_beta"}),
                )
                .await
                .unwrap();
                attached_state_id = None;
            }
        }
        panic!("API connection closed before the message reached the attached session");
    });

    let bridge = tokio::spawn(run_bridge(api_path.clone(), legacy_path));
    let stream = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match UnixStream::connect(&api_path).await {
                Ok(stream) => break stream,
                Err(error) if bridge.is_finished() => {
                    panic!("bridge stopped before connect: {error}")
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("bridge did not start within five seconds");
    let (read, mut write) = stream.into_split();
    let mut replies = BufReader::new(read).lines();
    for request in [
        json!({"id":1, "req":"hello", "min_version":1, "max_version":1, "client":"acceptance-test"}),
        json!({"id":2, "req":"attach_session", "session_id":"session_alpha"}),
    ] {
        write_json_line(&mut write, &request).await.unwrap();
        replies
            .next_line()
            .await
            .unwrap()
            .expect("public API reply");
    }
    write_json_line(
        &mut write,
        &json!({"id":3, "req":"send_message", "session_id":"session_alpha", "content":"public boundary prompt"}),
    )
    .await
    .unwrap();

    write_json_line(
        &mut write,
        &json!({"id":4, "req":"send_skill_message", "session_id":"session_alpha", "content":"hello", "active_skill":"poteto-mode"}),
    )
    .await
    .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(2), fake_daemon)
        .await
        .expect("message should cross the API/legacy boundary")
        .unwrap();
    bridge.abort();
    let _ = std::fs::remove_dir_all(root);
}
