use super::*;
use futures::StreamExt;
use sha2::Digest;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

#[tokio::test]
async fn scoped_pairing_loopback_and_revocation() {
    let _guard = crate::storage::lock_test_env();
    let registry = Arc::new(tokio::sync::RwLock::new(DeviceRegistry::default()));
    let attempts: PairAttempts = Arc::default();
    let mut initial = DeviceRegistry::default();
    let code = initial.generate_pairing_code_scoped(DeviceScope::Harness);
    assert_eq!(code.len(), 32);
    assert_ne!(
        initial.pending_codes[0].code, code,
        "invite must not be stored verbatim"
    );
    let body = serde_json::json!({"code": code, "device_id":"desktop", "device_name":"Desktop", "scope":"harness"}).to_string();
    let wrong_scope =
        serde_json::json!({"code": code, "device_id":"desktop", "device_name":"Desktop"})
            .to_string();
    let response = handle_pair_request(&wrong_scope, &registry, true, &attempts).await;
    assert!(response.starts_with(b"HTTP/1.1 401"));
    let forbidden = handle_pair_request(&body, &registry, false, &attempts).await;
    assert!(
        String::from_utf8(forbidden)
            .unwrap()
            .starts_with("HTTP/1.1 403")
    );
    let response =
        String::from_utf8(handle_pair_request(&body, &registry, true, &attempts).await).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"));
    let token =
        serde_json::from_str::<serde_json::Value>(response.split("\r\n\r\n").nth(1).unwrap())
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
    let mut stored = DeviceRegistry::load();
    let legacy_hash = format!(
        "sha256:{}",
        hex::encode(sha2::Sha256::digest(token.as_bytes()))
    );
    assert_ne!(stored.devices[0].token_hash, legacy_hash);
    let phone = stored.pair_device("phone".into(), "Phone".into(), None);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let server = tokio::spawn(async move {
        loop {
            let (stream, peer) = listener.accept().await.unwrap();
            let reg = Arc::clone(&registry);
            let tx = tx.clone();
            let attempts = Arc::clone(&attempts);
            let slots = Arc::clone(&slots);
            tokio::spawn(async move {
                let _ = handle_connection(
                    stream,
                    peer,
                    reg,
                    tx,
                    attempts,
                    HarnessConnectionState {
                        browser: None,
                        browser_terminal: false,
                        enabled: true,
                        daemon_socket: "/missing/test.sock".into(),
                        bridge: Some(|stream, _daemon_socket| {
                            Box::pin(async move {
                                let _stream = stream;
                                std::future::pending().await
                            })
                        }),
                        slots,
                        limit: 1,
                    },
                )
                .await;
            });
        }
    });
    async fn dial(address: SocketAddr, path: &str, token: Option<&str>) -> bool {
        let mut request = format!("ws://{address}{path}")
            .into_client_request()
            .unwrap();
        if let Some(token) = token {
            request
                .headers_mut()
                .insert("Authorization", format!("Bearer {token}").parse().unwrap());
        }
        tokio_tungstenite::connect_async(request).await.is_ok()
    }
    assert!(!dial(address, "/ws", Some(&token)).await);
    assert!(!dial(address, "/harness/v1", Some(&phone)).await);
    assert!(!dial(address, &format!("/harness/v1?token={token}"), None).await);
    let mut request = format!("ws://{address}/harness/v1")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(request.clone())
        .await
        .unwrap();
    // The one slot is taken: the refusal names the limit and the setting.
    match tokio_tungstenite::connect_async(request).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status().as_u16(), 503);
            let body = String::from_utf8_lossy(response.body().as_deref().unwrap_or_default())
                .into_owned();
            assert!(
                body.starts_with("Harness connection limit reached"),
                "{body}"
            );
            assert!(body.contains("all 1 in use"), "{body}");
            assert!(body.contains("max_harness_connections"), "{body}");
        }
        other => panic!("expected a 503 refusal, got {:?}", other.map(|_| ())),
    }
    stored.devices.retain(|device| device.id != "desktop");
    stored.save().unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(Ok(message)) = ws.next().await {
            if matches!(message, Message::Close(_)) {
                break;
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "revoked connection remained open");
    assert!(!dial(address, "/harness/v1", Some(&token)).await);
    let _ = ws.close(None).await;
    server.abort();
}

#[tokio::test]
async fn phone_invite_cannot_pair_harness() {
    let _guard = crate::storage::lock_test_env();
    let mut initial = DeviceRegistry::default();
    let code = initial.generate_pairing_code();
    let registry = Arc::new(tokio::sync::RwLock::new(DeviceRegistry::default()));
    let attempts = Arc::default();
    let wrong_scope =
        serde_json::json!({"code": code, "device_id":"x", "device_name":"x", "scope":"harness"})
            .to_string();
    assert!(
        handle_pair_request(&wrong_scope, &registry, true, &attempts)
            .await
            .starts_with(b"HTTP/1.1 401")
    );
    let phone = serde_json::json!({"code": code, "device_id":"x", "device_name":"x"}).to_string();
    assert!(
        handle_pair_request(&phone, &registry, true, &attempts)
            .await
            .starts_with(b"HTTP/1.1 200")
    );
}

#[tokio::test]
async fn pairing_attempts_are_bounded_for_both_scopes() {
    let _guard = crate::storage::lock_test_env();
    let registry = Arc::new(tokio::sync::RwLock::new(DeviceRegistry::default()));
    let attempts: PairAttempts = Arc::default();
    let body = r#"{"code":"wrong","device_id":"x","device_name":"x"}"#;
    for _ in 0..10 {
        let response = handle_pair_request(body, &registry, true, &attempts).await;
        assert!(response.starts_with(b"HTTP/1.1 401"));
    }
    let response = handle_pair_request(body, &registry, true, &attempts).await;
    assert!(response.starts_with(b"HTTP/1.1 429"));
}

#[tokio::test]
async fn harness_websocket_without_a_bridge_returns_service_unavailable() {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut stored = DeviceRegistry::default();
    let token = stored.pair_device_scoped(
        "no-bridge-test".into(),
        "Desktop".into(),
        None,
        DeviceScope::Harness,
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let registry = Arc::new(tokio::sync::RwLock::new(stored));
        for _ in 0..2 {
            let (stream, peer) = listener.accept().await.unwrap();
            assert!(
                handle_connection(
                    stream,
                    peer,
                    Arc::clone(&registry),
                    tx.clone(),
                    Arc::default(),
                    HarnessConnectionState {
                        browser: None,
                        browser_terminal: false,
                        enabled: true,
                        daemon_socket: "/missing/test.sock".into(),
                        bridge: None,
                        slots: Arc::new(tokio::sync::Semaphore::new(1)),
                        limit: 1,
                    },
                )
                .await
                .is_err()
            );
        }
    });
    for offer_mux in [false, true] {
        let mut request = format!("ws://{address}/harness/v1")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse().unwrap());
        if offer_mux {
            request
                .headers_mut()
                .insert(mux::HEADER, mux::VERSION.parse().unwrap());
        }
        match tokio::time::timeout(
            Duration::from_secs(3),
            tokio_tungstenite::connect_async(request),
        )
        .await
        .unwrap()
        {
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                assert_eq!(response.status().as_u16(), 503);
                assert!(!response.headers().contains_key(mux::HEADER));
                assert_eq!(
                    response.body().as_deref(),
                    Some(b"Harness bridge handler is not configured\n".as_slice())
                );
            }
            other => panic!("expected a 503 refusal, got {:?}", other.map(|_| ())),
        }
    }
    server.await.unwrap();
}
