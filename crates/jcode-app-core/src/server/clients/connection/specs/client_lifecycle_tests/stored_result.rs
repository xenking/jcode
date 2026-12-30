use super::*;
use crate::message::Role;
use jcode_sdk::api::{ApiEvent, RuntimeCommand, ToolConfiguration};
use sha2::{Digest, Sha256};
use std::fs;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_result_is_private_to_one_local_request_and_honors_session_tools() {
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let text = "private-sentinel 🦀\r\n".repeat(1200);
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    let handle = format!("result:{digest}");
    let mut session = crate::session::Session::create(None, None);
    session.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "call".into(),
            name: "codemode".into(),
            input: serde_json::json!({"code":"return 1;"}),
            thought_signature: None,
        }],
    );
    session.add_tool_result(
        vec![ContentBlock::ToolResult {
            tool_use_id: "call".into(),
            content: format!("Result stored ({} bytes): {handle}", text.len()),
            is_error: Some(false),
        }],
        1,
        None,
        None,
        None,
    );
    let sid = session.id().to_owned();
    session.save_prepared().unwrap();
    let dir = crate::session::tool_result_dir(&sid).unwrap();
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(digest), &text).unwrap();
    let daemon_socket = home._runtime.path().join("result-daemon.sock");
    let api_socket = home._runtime.path().join("result-api.sock");
    let server = crate::server::Server::new_with_paths(
        Arc::new(CompleteImmediatelyProvider),
        daemon_socket.clone(),
        home._runtime.path().join("result-debug.sock"),
    );
    let runtime = server.runtime();
    let daemon =
        runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&daemon_socket).unwrap());
    let bridge = tokio::spawn(jcode_harness_api_server::run_bridge(
        api_socket.clone(),
        daemon_socket,
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !api_socket.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    tokio::task::spawn_blocking(move || {
        let connect = || {
            jcode_sdk::JcodeClient::connect(jcode_sdk::ConnectOptions {
                socket_path: Some(api_socket.clone()),
                client_name: "astra-zgx/test".into(),
                request_timeout: Some(Duration::from_secs(5)),
                ensure_runtime: false,
                ..Default::default()
            })
            .unwrap()
        };
        let client = connect();
        let observer = connect();
        assert!(client.supports("stored_result_v1"));
        let read = |session: &str, call: &str| {
            client.runtime_command(
                session,
                RuntimeCommand::StoredResult,
                vec![call.into(), handle.clone()],
            )
        };
        assert!(read(&sid, "call").is_err());
        client.attach_session(&sid).unwrap();
        observer.attach_session(&sid).unwrap();
        let events = observer.events(Some(&sid));
        assert!(read("other-session", "call").is_err());
        assert!(read(&sid, "other").is_err());
        let result = read(&sid, "call").unwrap();
        assert_eq!(
            result.data,
            serde_json::json!({
                "session_id": sid, "call_id":"call", "handle": handle,
                "bytes": text.len(), "text": text,
            })
        );
        let history = events.history_snapshot(&observer, &sid).unwrap();
        assert!(
            history
                .preceding
                .iter()
                .all(|event| !matches!(event, ApiEvent::RuntimeCommandResult { .. }))
        );
        assert!(
            !serde_json::to_string(&history.messages)
                .unwrap()
                .contains("private-sentinel")
        );
        assert!(
            !serde_json::to_string(&observer.list_sessions().unwrap())
                .unwrap()
                .contains("private-sentinel")
        );
        client
            .configure_tools(
                &sid,
                ToolConfiguration {
                    disabled: vec!["read_result".into()],
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(read(&sid, "call").is_err());
    })
    .await
    .unwrap();
    bridge.abort();
    runtime.shutdown().await;
    daemon.await.unwrap();
}
