use super::*;
use futures::FutureExt;
use iroh::{RelayMode, SecretKey, endpoint::Builder};
use jcode_sdk::{IrohConnection, IrohTransport};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
};

fn loopback() -> Builder {
    Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
}

async fn listener() -> (Endpoint, EndpointAddr) {
    let endpoint = loopback()
        .alpns(vec![IROH_HARNESS_ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let address = endpoint.addr();
    assert!(address.relay_urls().next().is_none());
    assert!(address.ip_addrs().all(|addr| addr.ip().is_loopback()));
    assert!(address.ip_addrs().next().is_some());
    (endpoint, address)
}

async fn read_frame(socket: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

async fn write_frame(socket: &mut BufReader<UnixStream>, frame: Value) {
    socket
        .get_mut()
        .write_all(format!("{frame}\n").as_bytes())
        .await
        .unwrap();
}

async fn daemon_connection(listener: &UnixListener) -> BufReader<UnixStream> {
    let (stream, _) = listener.accept().await.unwrap();
    let (probe, _) = listener.accept().await.unwrap();
    let mut probe = BufReader::new(probe);
    let frame = read_frame(&mut probe).await;
    assert_eq!(frame["type"], "ping");
    write_frame(&mut probe, json!({"type":"pong","id":frame["id"]})).await;
    BufReader::new(stream)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allowed_peer_uses_two_api_streams_without_claiming_the_owner_role() {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = UnixListener::bind(&socket).unwrap();
    let key = SecretKey::generate();
    let peers = PeerAllowlist::parse(&format!("{} test peer\n", key.public())).unwrap();
    let (endpoint, addr) = listener().await;
    let accepts = tokio::spawn({
        let endpoint = endpoint.clone();
        async move { accept(&endpoint, peers, socket).await }
    });
    let client = tokio::task::spawn_blocking(move || {
        let connection = IrohConnection::dial(loopback().secret_key(key), addr).unwrap();
        let options = || ConnectOptions {
            client_name: "jcode-desktop-panel/spoof".into(),
            request_timeout: Some(Duration::from_secs(3)),
            ..Default::default()
        };
        let first_transport = IrohTransport::open(connection.clone()).unwrap();
        let first = JcodeClient::connect_with(Box::new(first_transport), options()).unwrap();
        first.ping().unwrap();
        assert_eq!(
            first.attach_session("iroh-test").unwrap().session_id,
            "iroh-test"
        );
        let second_transport = IrohTransport::open(connection).unwrap();
        let second = JcodeClient::connect_with(Box::new(second_transport), options()).unwrap();
        drop(first);
        second.ping().unwrap();
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut first = daemon_connection(&daemon).await;
        let subscribe = read_frame(&mut first).await;
        assert_eq!(subscribe["type"], "subscribe");
        assert_eq!(subscribe["client_name"], "jcode-harness-remote");
        let state = read_frame(&mut first).await;
        assert_eq!(state["type"], "state");
        write_frame(
            &mut first,
            json!({"type":"state","id":state["id"],"session_id":"iroh-test"}),
        )
        .await;
        let _second = daemon_connection(&daemon).await;
        client.await.unwrap();
    })
    .await
    .unwrap();
    endpoint.close().await;
    accepts.await.unwrap();
}

#[tokio::test]
async fn unlisted_peer_is_closed_without_sending_an_api_frame() {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("daemon.sock");
    let daemon = UnixListener::bind(&socket).unwrap();
    let (endpoint, addr) = listener().await;
    let accepts = tokio::spawn({
        let endpoint = endpoint.clone();
        async move { accept(&endpoint, PeerAllowlist::default(), socket).await }
    });
    let client = loopback().bind().await.unwrap();
    let reason = tokio::time::timeout(Duration::from_secs(5), async {
        match client.connect(addr, IROH_HARNESS_ALPN).await {
            Ok(connection) => connection.closed().await.to_string(),
            Err(error) => format!("{:#}", anyhow::Error::new(error)),
        }
    })
    .await
    .expect("the server must refuse the peer without waiting for hello");
    assert!(reason.contains("peer not allowed"), "{reason}");
    assert!(daemon.accept().now_or_never().is_none());
    client.close().await;
    endpoint.close().await;
    accepts.await.unwrap();
}

#[test]
fn malformed_allowlist_lines_are_rejected() {
    let id = SecretKey::generate().public();
    for text in [
        "not-an-id laptop\n".into(),
        format!("{id}\n"),
        format!("{id} \n"),
        format!("{id} label\0\n"),
        format!("{id} laptop\n{id} duplicate\n"),
    ] {
        assert!(PeerAllowlist::parse(&text).is_err(), "accepted {text:?}");
    }
}
