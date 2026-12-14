//! A queued prompt after Stop: explicit input, so it lifts the Stop fence the
//! way a sent message does instead of being refused as "Session is stopped".

use super::*;

#[tokio::test]
async fn a_prompt_queued_after_stop_starts_a_turn() {
    use serde_json::json;
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let provider = TerminalSocketProvider::default();
    let socket = home._runtime.path().join("stopped-queue.sock");
    let server = crate::server::Server::new_with_paths(
        Arc::new(provider.clone()),
        socket.clone(),
        home._runtime.path().join("stopped-queue-debug.sock"),
    );
    let runtime = server.runtime();
    let handle = runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());
    let (reader, mut writer) = crate::transport::Stream::connect(&socket)
        .await
        .unwrap()
        .into_split();
    let mut reader = BufReader::new(reader);
    async fn send(writer: &mut crate::transport::WriteHalf, value: serde_json::Value) {
        writer
            .write_all(format!("{value}\n").as_bytes())
            .await
            .unwrap();
    }
    async fn until(
        reader: &mut BufReader<crate::transport::ReadHalf>,
        predicate: impl Fn(&ServerEvent) -> bool,
    ) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                let event: ServerEvent = serde_json::from_str(&line).unwrap();
                assert!(
                    !matches!(&event, ServerEvent::Error { message, .. } if message.contains("stopped")),
                    "{event:?}"
                );
                if predicate(&event) {
                    break;
                }
            }
        })
        .await
        .expect("daemon event timeout");
    }
    send(
        &mut writer,
        json!({"type":"subscribe","id":1,"working_dir":home._home.path()}),
    )
    .await;
    until(&mut reader, |e| matches!(e, ServerEvent::Done { id: 1 })).await;
    // Stop with nothing running still fences the next automatic turn.
    send(&mut writer, json!({"type":"cancel","id":2})).await;
    until(&mut reader, |e| matches!(e, ServerEvent::Ack { id: 2 })).await;
    send(&mut writer, json!({"type":"queue_prompt","id":3,"client_id":"after-stop","content":"continue","mode":"after_yield"})).await;
    until(&mut reader, |e| matches!(e, ServerEvent::Ack { id: 3 })).await;
    tokio::time::timeout(Duration::from_secs(10), provider.first_started.notified())
        .await
        .expect("the queued prompt did not start a turn");
    provider.finish_first.notify_one();
    drop(writer);
    drop(reader);
    runtime.shutdown().await;
    handle.await.unwrap();
}
