//! A first attach that names no loadable session leaves the connection open.

use super::*;

#[tokio::test]
async fn a_failed_first_attach_keeps_the_connection() {
    use serde_json::json;
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let provider = TerminalSocketProvider::default();
    let socket = home._runtime.path().join("failed-attach.sock");
    let server = crate::server::Server::new_with_paths(
        Arc::new(provider.clone()),
        socket.clone(),
        home._runtime.path().join("failed-attach-debug.sock"),
    );
    let runtime = server.runtime();
    let handle = runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());
    let (reader, mut writer) = crate::transport::Stream::connect(&socket)
        .await
        .unwrap()
        .into_split();
    let mut reader = BufReader::new(reader);
    async fn next(reader: &mut BufReader<crate::transport::ReadHalf>) -> ServerEvent {
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
            .await
            .expect("daemon event timeout")
            .unwrap();
        assert!(read > 0, "the daemon closed the connection");
        serde_json::from_str(&line).unwrap()
    }
    let send = |value: serde_json::Value| format!("{value}\n");
    writer
        .write_all(
            send(json!({"type":"subscribe","id":1,"target_session_id":"session_missing_1_0"}))
                .as_bytes(),
        )
        .await
        .unwrap();
    loop {
        match next(&mut reader).await {
            ServerEvent::Error { id: 1, message, .. } => {
                assert!(message.contains("session_missing_1_0"), "{message}");
                break;
            }
            other => assert!(!matches!(other, ServerEvent::Done { id: 1 }), "{other:?}"),
        }
    }
    writer
        .write_all(
            send(json!({"type":"subscribe","id":2,"working_dir":home._home.path()})).as_bytes(),
        )
        .await
        .unwrap();
    while !matches!(next(&mut reader).await, ServerEvent::Done { id: 2 }) {}
    drop(writer);
    drop(reader);
    runtime.shutdown().await;
    handle.await.unwrap();
}
