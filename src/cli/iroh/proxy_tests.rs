//! Local-side tests for `jcode iroh proxy`: loopback limits, token refusal,
//! framing, and refusal/drop pass-through against a fake remote stream.
#![cfg(unix)]

use super::proxy;
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

fn websocket_request(
    addr: std::net::SocketAddr,
    path: &str,
    token: Option<&str>,
) -> tokio_tungstenite::tungstenite::handshake::client::Request {
    let mut request = format!("ws://{addr}{path}").into_client_request().unwrap();
    if let Some(token) = token {
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
    }
    request
}

#[test]
fn listen_refuses_every_non_loopback_address() {
    assert!(proxy::parse_loopback_listen("127.0.0.1:0").is_ok());
    assert!(proxy::parse_loopback_listen("[::1]:0").is_ok());
    for bad in [
        "0.0.0.0:45789",
        "192.168.1.5:45789",
        "[::]:45789",
        "localhost:45789",
        "example.com:80",
        "127.0.0.1",
    ] {
        assert!(
            proxy::parse_loopback_listen(bad).is_err(),
            "accepted non-loopback listen {bad:?}"
        );
    }
}

async fn handshake_attempt(path: &str, token: Option<&str>) -> Result<Option<u16>, String> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        proxy::accept_ws(stream, "secret-token").await.map(|_| ())
    });
    let client = tokio_tungstenite::connect_async(websocket_request(addr, path, token)).await;
    let server_result = server.await.unwrap();
    match client {
        Ok((mut ws, _)) => {
            let _ = ws.close(None).await;
            assert!(server_result.is_ok(), "server refused a valid handshake");
            Ok(None)
        }
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert!(
                server_result.is_err(),
                "server accepted a refused handshake"
            );
            Ok(Some(response.status().as_u16()))
        }
        Err(error) => Err(error.to_string()),
    }
}

#[tokio::test]
async fn local_token_is_required_like_the_gateway() {
    assert_eq!(
        handshake_attempt("/harness/v1", Some("secret-token")).await,
        Ok(None)
    );
    assert_eq!(handshake_attempt("/harness/v1", None).await, Ok(Some(401)));
    assert_eq!(
        handshake_attempt("/harness/v1", Some("wrong")).await,
        Ok(Some(401))
    );
    assert_eq!(
        handshake_attempt("/harness/v1?token=secret-token", None).await,
        Ok(Some(401))
    );
    assert_eq!(
        handshake_attempt("/harness/v1?token=secret-token", Some("secret-token")).await,
        Ok(Some(401))
    );
    assert_eq!(
        handshake_attempt("/other", Some("secret-token")).await,
        Ok(Some(404))
    );
}

struct RelayFixture {
    client: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    remote_read: tokio::io::ReadHalf<tokio::io::DuplexStream>,
    remote_write: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    relay: tokio::task::JoinHandle<Result<(), String>>,
}

async fn start_relay(
    initial: Option<String>,
    reason: std::sync::Arc<std::sync::Mutex<Option<String>>>,
) -> RelayFixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (remote_side, controller_side) = tokio::io::duplex(64 * 1024);
    let (remote_read, remote_write) = tokio::io::split(remote_side);
    let accept = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        proxy::accept_ws(stream, "secret-token").await
    });
    let (client, _) = tokio_tungstenite::connect_async(websocket_request(
        addr,
        "/harness/v1",
        Some("secret-token"),
    ))
    .await
    .unwrap();
    let ws = accept.await.unwrap().unwrap();
    let (controller_read, controller_write) = tokio::io::split(controller_side);
    let relay = tokio::spawn(async move {
        proxy::relay_ws(
            ws,
            (remote_read, remote_write),
            initial,
            Box::new(move || reason.lock().unwrap().clone()),
        )
        .await
        .map_err(|e| format!("{e:#}"))
    });
    RelayFixture {
        client,
        remote_read: controller_read,
        remote_write: controller_write,
        relay,
    }
}

#[tokio::test]
async fn relay_passes_frames_and_role_refusal() {
    let reason = std::sync::Arc::new(std::sync::Mutex::new(None));
    let fixture = start_relay(None, std::sync::Arc::clone(&reason)).await;
    let mut client = fixture.client;
    let mut remote_read = BufReader::new(fixture.remote_read);
    client
        .send(Message::Text(
            r#"{"v":1,"id":1,"req":"hello","min_version":1,"max_version":1,"client":"test"}"#
                .into(),
        ))
        .await
        .unwrap();
    let mut line = String::new();
    remote_read.read_line(&mut line).await.unwrap();
    assert_eq!(
        line.trim_end(),
        r#"{"v":1,"id":1,"req":"hello","min_version":1,"max_version":1,"client":"test"}"#
    );
    let mut remote_write = fixture.remote_write;
    remote_write
        .write_all(b"{\"v\":1,\"reply_to\":1,\"ev\":\"hello_ok\",\"version\":1,\"server\":\"test\"}\n{\"v\":1,\"reply_to\":2,\"ev\":\"error\",\"code\":\"permission_denied\",\"message\":\"role daemon may only list\"}\n")
        .await
        .unwrap();
    remote_write.flush().await.unwrap();
    let first = client.next().await.unwrap().unwrap();
    let Message::Text(first) = first else {
        panic!("expected text, got {first:?}")
    };
    assert_eq!(
        first.as_str(),
        r#"{"v":1,"reply_to":1,"ev":"hello_ok","version":1,"server":"test"}"#
    );
    let second = client.next().await.unwrap().unwrap();
    let Message::Text(second) = second else {
        panic!("expected text, got {second:?}")
    };
    let second: serde_json::Value = serde_json::from_str(second.as_str()).unwrap();
    assert_eq!(second["ev"], "error");
    assert_eq!(second["code"], "permission_denied");
    remote_write.shutdown().await.unwrap();
    let _ = client.next().await;
    fixture.relay.abort();
}

#[tokio::test]
async fn remote_refusal_becomes_harness_error_and_close_reason() {
    let reason = std::sync::Arc::new(std::sync::Mutex::new(None));
    let fixture = start_relay(
        Some(r#"{"v":1,"id":7,"req":"hello"}"#.to_string()),
        std::sync::Arc::clone(&reason),
    )
    .await;
    let mut client = fixture.client;
    let mut remote_read = BufReader::new(fixture.remote_read);
    let mut line = String::new();
    remote_read.read_line(&mut line).await.unwrap();
    assert_eq!(line.trim_end(), r#"{"v":1,"id":7,"req":"hello"}"#);
    *reason.lock().unwrap() = Some("peer not allowed".to_string());
    let mut remote_write = fixture.remote_write;
    remote_write.shutdown().await.unwrap();
    let frame = client.next().await.unwrap().unwrap();
    let Message::Text(frame) = frame else {
        panic!("expected text, got {frame:?}")
    };
    let frame: serde_json::Value = serde_json::from_str(frame.as_str()).unwrap();
    assert_eq!(frame["ev"], "error");
    assert_eq!(frame["reply_to"], 7);
    assert_eq!(frame["code"], "permission_denied");
    assert!(
        frame["message"]
            .as_str()
            .unwrap()
            .contains("peer not allowed")
    );
    let close = client.next().await.unwrap().unwrap();
    let Message::Close(Some(close)) = close else {
        panic!("expected close, got {close:?}")
    };
    assert!(close.reason.contains("peer not allowed"), "{close:?}");
    fixture.relay.await.unwrap().unwrap();
}

#[tokio::test]
async fn split_remote_frame_survives_local_ws_traffic() {
    let reason = std::sync::Arc::new(std::sync::Mutex::new(None));
    let fixture = start_relay(None, std::sync::Arc::clone(&reason)).await;
    let mut client = fixture.client;
    let mut remote_read = BufReader::new(fixture.remote_read);
    let mut remote_write = fixture.remote_write;
    client
        .send(Message::Text(r#"{"v":1,"id":1,"req":"hello"}"#.into()))
        .await
        .unwrap();
    let mut line = String::new();
    remote_read.read_line(&mut line).await.unwrap();
    remote_write
        .write_all(b"{\"v\":1,\"reply_to\":1,")
        .await
        .unwrap();
    remote_write.flush().await.unwrap();
    // Local traffic wins the select while the remote frame is incomplete.
    client
        .send(Message::Text(r#"{"v":1,"id":2,"req":"ping"}"#.into()))
        .await
        .unwrap();
    line.clear();
    remote_read.read_line(&mut line).await.unwrap();
    assert_eq!(line.trim_end(), r#"{"v":1,"id":2,"req":"ping"}"#);
    remote_write
        .write_all(b"\"ev\":\"hello_ok\",\"version\":1}\n")
        .await
        .unwrap();
    remote_write.flush().await.unwrap();
    let frame = client.next().await.unwrap().unwrap();
    let Message::Text(frame) = frame else {
        panic!("expected text, got {frame:?}")
    };
    let frame: serde_json::Value = serde_json::from_str(frame.as_str()).unwrap();
    assert_eq!(frame["ev"], "hello_ok");
    fixture.relay.abort();
}
