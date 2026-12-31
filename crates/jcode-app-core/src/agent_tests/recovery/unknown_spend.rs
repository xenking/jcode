use super::*;

#[tokio::test]
async fn lost_provider_usage_counts_as_unknown_spend() {
    let _guard = crate::storage::lock_test_env();
    for (error, reason) in [
        ("fixture stream cut before usage", "stream_interrupted"),
        ("stream read timeout: no data received", "timeout"),
    ] {
        let agent = run_failed_usage_fixture(MockCallScript::StreamErrorAfterPartial {
            partial: "first provider event".into(),
            error: error.into(),
        })
        .await;
        assert_unknown_spend(&agent, reason);
    }
}

async fn run_failed_usage_fixture(script: MockCallScript) -> Agent {
    let provider = Arc::new(ScriptedNetworkProvider::new(vec![script]));
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider.clone(), registry);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let result = agent
        .run_once_streaming_mpsc(
            "Count the spend for this submitted request",
            Vec::new(),
            None,
            tx,
        )
        .await;
    assert!(result.is_err());
    assert_eq!(*provider.calls.lock().unwrap(), 1);
    agent
}

fn assert_unknown_spend(agent: &Agent, reason: &str) {
    let totals = agent.token_usage_totals();
    assert_eq!((totals.input_tokens, totals.output_tokens), (0, 0));
    assert_eq!(totals.unknown_attempts, 1);
    assert!(totals.unknown_input_tokens_estimate > 0);
    let restored = crate::session::Session::load(agent.session_id()).unwrap();
    assert_eq!(restored.token_usage_totals(), totals);
    let snapshot = serde_json::to_value(restored).unwrap();
    assert_eq!(snapshot["unknown_spend"]["last_reason"], reason);
}

#[tokio::test]
async fn http_503_after_send_records_unknown_spend() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let _guard = crate::storage::lock_test_env();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/model", listener.local_addr().unwrap());
    let serve = tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let mut read = 0;
        while !request[..read].ends_with(b"\r\n\r\n") {
            let count = client.read(&mut request[read..]).await.unwrap();
            assert!(count > 0);
            read += count;
        }
        assert!(request[..read].starts_with(b"POST /model HTTP/1.1\r\n"));
        client
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });
    let agent = run_failed_usage_fixture(MockCallScript::HttpError(url)).await;
    serve.await.unwrap();
    assert_unknown_spend(&agent, "server_error");
}

#[tokio::test]
async fn user_cancel_after_first_event_records_unknown_spend() {
    let _guard = crate::storage::lock_test_env();
    let provider = Arc::new(ScriptedNetworkProvider::new(vec![
        MockCallScript::PendingAfterText,
    ]));
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider.clone(), registry);
    agent
        .session
        .set_custom_title_for_tests(Some("Spend test".into()));
    let shutdown = agent.graceful_shutdown_signal();
    let session_id = agent.session_id().to_owned();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let cancel = async {
        while let Some(event) = rx.recv().await {
            if let ServerEvent::TextDelta { text } = event
                && text.contains("stream started")
            {
                crate::turn_cancel_registry::mark_interruption(
                    &session_id,
                    crate::turn_cancel_registry::TurnInterruptionReason::Cancel,
                );
                shutdown.fire();
                return;
            }
        }
        panic!("fixture stream never started");
    };
    let (turn, _) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            agent.run_once_streaming_mpsc("cancel", Vec::new(), None, tx),
            cancel
        )
    })
    .await
    .unwrap();
    turn.unwrap();
    assert_eq!(*provider.calls.lock().unwrap(), 1);
    assert_unknown_spend(&agent, "cancelled");
    let mut cancel_timing_sent = false;
    while let Ok(event) = rx.try_recv() {
        if let ServerEvent::RequestUsage {
            attempt_timing: Some(timing),
            ..
        } = event
        {
            cancel_timing_sent |= timing.cancel_accepted_ms.is_some();
        }
    }
    assert!(
        cancel_timing_sent,
        "a cancelled stream must still report its attempt timing to clients"
    );
}

#[tokio::test]
async fn refused_connection_does_not_record_unknown_spend() {
    let _guard = crate::storage::lock_test_env();
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = format!("http://{}/model", socket.local_addr().unwrap());
    let provider = Arc::new(ScriptedNetworkProvider::new(vec![
        MockCallScript::HttpError(
            url
        );
        4
    ]));
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider.clone(), registry);
    let (tx, _) = tokio::sync::mpsc::unbounded_channel();
    let result = with_test_network_hooks(
        TestNetworkHooks::from_probe_sequence(vec![true]),
        agent.run_once_streaming_mpsc("no listener", Vec::new(), None, tx),
    )
    .await;
    assert!(result.is_err());
    assert!(*provider.calls.lock().unwrap() > 0);
    let totals = agent.token_usage_totals();
    assert_eq!(
        (
            totals.input_tokens,
            totals.unknown_attempts,
            totals.unknown_input_tokens_estimate
        ),
        (0, 0, 0)
    );
}
