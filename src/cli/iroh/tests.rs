use super::*;
use crate::server::harness_listener::federation::wire;
use futures::FutureExt;
use iroh::{RelayMode, SecretKey, endpoint::Builder};
use jcode_sdk::{IrohConnection, IrohTransport};
use serde_json::{Value, json};
use std::path::Path;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
};

/// A federation inbound side that only counts what reaches it.
#[derive(Default)]
struct Stub(std::sync::atomic::AtomicUsize);

impl Inbound for Stub {
    fn handle(&self, _: wire::DaemonId, request: wire::Request) -> wire::Reply {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match request {
            wire::Request::Hello(hello) => wire::Reply::Hello(hello),
            _ => wire::Reply::Refused(wire::Refusal::new(wire::RefusalKind::Unsupported, "stub")),
        }
    }

    fn events_after(
        &self,
        _: wire::DaemonId,
        _: wire::Cursor,
    ) -> (
        Vec<wire::Event>,
        tokio::sync::broadcast::Receiver<(wire::DaemonId, wire::Event)>,
    ) {
        (Vec::new(), tokio::sync::broadcast::channel(1).1)
    }
}

fn policy(dir: &Path, peers: &str) -> Arc<Policy> {
    std::fs::write(dir.join("peers"), peers).unwrap();
    Arc::new(Policy::load(dir).unwrap())
}

fn loopback() -> Builder {
    Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
}

fn relay_config(toml: &str) -> crate::config::IrohConfig {
    let config: crate::config::Config = toml::from_str(toml).unwrap();
    config.iroh
}

fn custom_relay_urls(mode: RelayMode) -> Vec<RelayUrl> {
    match mode {
        RelayMode::Custom(map) => map.urls::<Vec<_>>(),
        other => panic!("expected custom relay mode, got {other:?}"),
    }
}

#[test]
fn empty_relay_list_keeps_the_default_endpoint_options() {
    let config = relay_config("");
    assert!(config.relay_urls.is_empty());
    let options = EndpointOptions::from_config(&config.relay_urls, config.relay_only).unwrap();
    assert_eq!(
        options,
        EndpointOptions {
            custom_relays: None,
            relay_only: false,
        }
    );
    assert_eq!(options.relay_mode(), None);
}

#[test]
fn relay_url_with_a_path_prefix_reaches_endpoint_options_intact() {
    let config = relay_config("[iroh]\nrelay_urls = [\"https://relay.example/iroh-relay\"]\n");
    let options = EndpointOptions::from_config(&config.relay_urls, config.relay_only).unwrap();
    let urls = custom_relay_urls(options.relay_mode().expect("custom relay mode"));
    assert_eq!(urls.len(), 1);
    assert_eq!(urls[0].as_str(), "https://relay.example/iroh-relay/");
    assert_eq!(urls[0].path(), "/iroh-relay/");
}

#[test]
fn relay_only_with_a_custom_relay_names_that_relay() {
    let config = relay_config(
        "[iroh]\nrelay_only = true\nrelay_urls = [\"https://relay.example/iroh-relay\"]\n",
    );
    let options = EndpointOptions::from_config(&config.relay_urls, config.relay_only).unwrap();
    assert!(options.relay_only);
    let urls = custom_relay_urls(options.relay_mode().expect("custom relay mode"));
    assert_eq!(
        urls,
        vec![
            "https://relay.example/iroh-relay/"
                .parse::<RelayUrl>()
                .unwrap()
        ]
    );
}

async fn listener() -> (Endpoint, EndpointAddr) {
    let endpoint = loopback()
        .alpns(vec![
            IROH_HARNESS_ALPN.to_vec(),
            FEDERATION_ALPN.to_vec(),
            wire::blob::ALPN.to_vec(),
            GOVERNANCE_ALPN.to_vec(),
        ])
        .bind()
        .await
        .unwrap();
    let address = endpoint.addr();
    assert!(address.relay_urls().next().is_none());
    assert!(address.ip_addrs().all(|addr| addr.ip().is_loopback()));
    assert!(address.ip_addrs().next().is_some());
    (endpoint, address)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn governance_and_other_roles_close_each_others_alpn_before_a_frame() {
    let temp = tempfile::tempdir().unwrap();
    let [daemon, owner, governance] = std::array::from_fn(|_| SecretKey::generate());
    let policy = policy(
        temp.path(),
        &format!(
            "{} role=daemon daemon\n{} role=owner-device owner\n{} role=governance service\n",
            daemon.public(),
            owner.public(),
            governance.public(),
        ),
    );
    let stub = Arc::new(Stub::default());
    let (endpoint, addr) = listener().await;
    let accepts = tokio::spawn({
        let (endpoint, stub) = (endpoint.clone(), stub.clone());
        let socket = temp.path().join("must-not-open.sock");
        async move {
            listen(
                &endpoint,
                policy,
                socket,
                stub,
                Arc::new(federation::Pool::default()),
            )
            .await
        }
    });
    for (key, alpn, expected) in [
        (
            daemon,
            GOVERNANCE_ALPN,
            "governance needs the governance role",
        ),
        (
            owner,
            GOVERNANCE_ALPN,
            "governance needs the governance role",
        ),
        (
            governance.clone(),
            GOVERNANCE_ALPN,
            "governance needs an enrolled governance key",
        ),
        (
            governance.clone(),
            FEDERATION_ALPN,
            "governance key needs governance ALPN",
        ),
        (
            governance,
            IROH_HARNESS_ALPN,
            "governance key needs governance ALPN",
        ),
    ] {
        let client = loopback().secret_key(key).bind().await.unwrap();
        let closure = tokio::time::timeout(Duration::from_secs(5), async {
            match client.connect(addr.clone(), alpn).await {
                Ok(connection) => connection.closed().await.to_string(),
                Err(error) => format!("{error:#}"),
            }
        })
        .await
        .expect("listener did not refuse the key before the first stream");
        assert!(closure.contains(expected), "{closure}");
        client.close().await;
    }
    assert_eq!(stub.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    endpoint.close().await;
    accepts.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn governance_and_daemon_keys_stay_off_each_others_peer_alpns() {
    let temp = tempfile::tempdir().unwrap();
    let [daemon, governance] = std::array::from_fn(|_| SecretKey::generate());
    let policy = policy(
        temp.path(),
        &format!(
            "{} role=daemon daemon\n{} role=governance service\n",
            daemon.public(),
            governance.public(),
        ),
    );
    let stub = Arc::new(Stub::default());
    let (endpoint, addr) = listener().await;
    let accepts = tokio::spawn({
        let (endpoint, stub) = (endpoint.clone(), stub.clone());
        let socket = temp.path().join("must-not-open.sock");
        async move {
            listen(
                &endpoint,
                policy,
                socket,
                stub,
                Arc::new(federation::Pool::default()),
            )
            .await
        }
    });
    for (key, alpn, expected) in [
        (
            governance,
            wire::blob::ALPN,
            "governance key needs governance ALPN",
        ),
        (
            daemon,
            GOVERNANCE_ALPN,
            "governance needs the governance role",
        ),
    ] {
        let client = loopback().secret_key(key).bind().await.unwrap();
        let closure = tokio::time::timeout(Duration::from_secs(5), async {
            match client.connect(addr.clone(), alpn).await {
                Ok(connection) => connection.closed().await.to_string(),
                Err(error) => format!("{error:#}"),
            }
        })
        .await
        .expect("listener did not refuse the key before the first stream");
        assert!(closure.contains(expected), "{closure}");
        client.close().await;
    }
    assert_eq!(stub.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    endpoint.close().await;
    accepts.await.unwrap();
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
    let policy = policy(temp.path(), &format!("{} test peer\n", key.public()));
    let (endpoint, addr) = listener().await;
    let accepts = tokio::spawn({
        let endpoint = endpoint.clone();
        async move {
            listen(
                &endpoint,
                policy,
                socket,
                Arc::new(Stub::default()),
                Arc::new(federation::Pool::default()),
            )
            .await
        }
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
    let policy = policy(temp.path(), "");
    let accepts = tokio::spawn({
        let endpoint = endpoint.clone();
        async move {
            listen(
                &endpoint,
                policy,
                socket,
                Arc::new(Stub::default()),
                Arc::new(federation::Pool::default()),
            )
            .await
        }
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
        format!("{id} role=admin laptop\n"),
        format!("{id} role=daemon\n"),
        format!("{id} role=daemon role=daemon x\n"),
    ] {
        assert!(PeerAllowlist::parse(&text).is_err(), "accepted {text:?}");
    }
}

/// A fake daemon that answers capability probes and reports every other frame.
fn fake_daemon(listener: UnixListener) -> tokio::sync::mpsc::UnboundedReceiver<Value> {
    let (frames, received) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let frames = frames.clone();
            tokio::spawn(async move {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                while stream.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let frame: Value = serde_json::from_str(&line).unwrap();
                    line.clear();
                    if frame["type"] == "ping" {
                        write_frame(&mut stream, json!({"type":"pong","id":frame["id"]})).await;
                    } else {
                        let _ = frames.send(frame);
                    }
                }
            });
        }
    });
    received
}

fn connect(key: SecretKey, addr: EndpointAddr) -> jcode_sdk::Result<JcodeClient> {
    let connection = IrohConnection::dial(loopback().secret_key(key), addr)?;
    JcodeClient::connect_with(
        Box::new(IrohTransport::open(connection)?),
        ConnectOptions {
            client_name: "jcode-iroh-test".into(),
            request_timeout: Some(Duration::from_secs(3)),
            ..Default::default()
        },
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_peer_lists_nothing_and_is_refused_on_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("daemon.sock");
    let mut daemon = fake_daemon(UnixListener::bind(&socket).unwrap());
    let key = SecretKey::generate();
    let policy = policy(
        temp.path(),
        &format!("{} role=daemon ai-core\n", key.public()),
    );
    let (endpoint, addr) = listener().await;
    let accepts = tokio::spawn({
        let endpoint = endpoint.clone();
        async move {
            listen(
                &endpoint,
                policy,
                socket,
                Arc::new(Stub::default()),
                Arc::new(federation::Pool::default()),
            )
            .await
        }
    });
    tokio::task::spawn_blocking(move || {
        let client = connect(key, addr).unwrap();
        client.ping().unwrap();
        assert!(client.list_sessions().unwrap().is_empty());
        let refused = client.create_session(None).unwrap_err();
        assert_eq!(
            refused.kind,
            jcode_sdk::ErrorKind::Harness(jcode_sdk::api::ErrorCode::PermissionDenied),
            "{refused}"
        );
        client.ping().unwrap();
    })
    .await
    .unwrap();
    assert!(
        daemon.try_recv().is_err(),
        "a refused request reached the daemon"
    );
    endpoint.close().await;
    accepts.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoking_or_changing_a_role_closes_live_connections() {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("daemon.sock");
    let _daemon = fake_daemon(UnixListener::bind(&socket).unwrap());
    let [revoked, demoted, kept] = std::array::from_fn(|_| SecretKey::generate());
    let peers = format!(
        "{} laptop\n{} role=owner-device desktop\n{} role=daemon ai-core\n",
        revoked.public(),
        demoted.public(),
        kept.public()
    );
    let policy = policy(temp.path(), &peers);
    let (endpoint, addr) = listener().await;
    let accepts = tokio::spawn({
        let endpoint = endpoint.clone();
        async move {
            listen(
                &endpoint,
                policy,
                socket,
                Arc::new(Stub::default()),
                Arc::new(federation::Pool::default()),
            )
            .await
        }
    });
    let dir = temp.path().to_owned();
    tokio::task::spawn_blocking(move || {
        let ids = (revoked.public(), demoted.public());
        let clients = [revoked, demoted, kept].map(|key| connect(key, addr.clone()).unwrap());
        for client in &clients {
            client.ping().unwrap();
        }
        assert!(PeerAllowlist::revoke(&dir, ids.0).unwrap());
        PeerAllowlist::allow(&dir, ids.1, "desktop", PeerRole::Daemon).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        for client in &clients[..2] {
            let error = loop {
                match client.ping() {
                    Err(error) => break error,
                    Ok(()) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Ok(()) => panic!("a revoked connection still answers"),
                }
            };
            assert!(
                !matches!(error.kind, jcode_sdk::ErrorKind::Harness(_)),
                "closure must look like a lost connection: {error}"
            );
        }
        clients[2].ping().unwrap();
    })
    .await
    .unwrap();
    endpoint.close().await;
    accepts.await.unwrap();
}

#[test]
fn role_less_lines_read_as_owner_devices_and_edits_keep_them() {
    let temp = tempfile::tempdir().unwrap();
    let [old, new] = std::array::from_fn(|_| SecretKey::generate().public());
    std::fs::write(temp.path().join("peers"), format!("{old} Work laptop\n")).unwrap();
    let peers = PeerAllowlist::load(&temp.path().join("peers")).unwrap();
    assert_eq!(peers.role(old), Some(PeerRole::OwnerDevice));

    PeerAllowlist::allow(temp.path(), new, "ai-core", PeerRole::Daemon).unwrap();
    let text = std::fs::read_to_string(temp.path().join("peers")).unwrap();
    assert!(
        text.contains(&format!("{old} role=owner-device Work laptop\n")),
        "{text}"
    );
    let peers = PeerAllowlist::parse(&text).unwrap();
    assert_eq!(peers.role(old), Some(PeerRole::OwnerDevice));
    assert_eq!(peers.role(new), Some(PeerRole::Daemon));

    assert!(PeerAllowlist::revoke(temp.path(), old).unwrap());
    assert!(!PeerAllowlist::revoke(temp.path(), old).unwrap());
    let peers = PeerAllowlist::load(&temp.path().join("peers")).unwrap();
    assert_eq!(peers.role(old), None);
    assert_eq!(peers.role(new), Some(PeerRole::Daemon));
}

/// Send a federation hello and return the reply, or why the connection closed.
async fn federation_hello(client: &Endpoint, addr: EndpointAddr) -> Result<wire::Reply, String> {
    federation_request(client, addr, wire::Request::Hello(wire::Hello::new(1))).await
}

/// Send one federation request and return the reply, or why the connection closed.
async fn federation_request(
    client: &Endpoint,
    addr: EndpointAddr,
    request: wire::Request,
) -> Result<wire::Reply, String> {
    let exchange = async {
        let connection = client.connect(addr, FEDERATION_ALPN).await?;
        let (mut send, mut recv) = connection.open_bi().await?;
        send.write_all(&wire::encode_frame(&request)?).await?;
        send.finish()?;
        let mut header = [0; 4];
        if let Err(error) = recv.read_exact(&mut header).await {
            anyhow::bail!("{error}: {}", connection.closed().await);
        }
        let mut body = vec![0; wire::frame_len(header)?];
        recv.read_exact(&mut body).await?;
        Ok::<_, anyhow::Error>(wire::decode_frame(&body)?)
    };
    tokio::time::timeout(Duration::from_secs(5), exchange)
        .await
        .map_err(|_| "timed out".to_string())?
        .map_err(|error| format!("{error:#}"))
}

fn spawn_request(kind: &str) -> wire::Request {
    use wire::spawn::{
        AttemptId, CommitRequest, PrepareRequest, SpawnCommand, SpawnOperation, StopRequest,
    };
    let attempt = AttemptId::new(wire::SeatId(wire::OpId::from_bytes([1; 16])), 1);
    let placement = wire::offers::ResolvedPlacement {
        offer_revision: wire::offers::OfferRevision("0".repeat(64).parse().unwrap()),
        manifest_digest: "1".repeat(64).parse().unwrap(),
        route_id: wire::offers::RouteId::from_bytes([3; 16]),
        route: wire::offers::RouteSpec::parse("openai-compatible:fake-model").unwrap(),
        api_method: "openai-compatible".into(),
        effort: Some("low".into()),
        tools: Vec::new(),
        dropped_optional_tools: Vec::new(),
    };
    let body = match kind {
        "prepare" => SpawnOperation::Prepare(PrepareRequest {
            attempt,
            coordinator: "session_root".parse().unwrap(),
            placement: Box::new(placement),
            workspace: None,
            budget: wire::budget::Envelope {
                requests: 1,
                ..wire::budget::Envelope::ZERO
            },
            label: None,
            runtime_secs: None,
        }),
        "commit" => SpawnOperation::Commit(CommitRequest {
            attempt,
            prompt: "x".into(),
            label: None,
            address: "fox@w".into(),
            coordinator_address: "coordinator@11111111".into(),
        }),
        _ => SpawnOperation::Stop(StopRequest {
            attempt,
            subtree: true,
        }),
    };
    wire::Request::Spawn(SpawnCommand {
        op: wire::OpId::from_bytes([2; 16]),
        body,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_without_daemon_role_is_refused_on_prepare() {
    assert_spawn_refused_without_daemon_role("prepare").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_without_daemon_role_is_refused_on_commit() {
    assert_spawn_refused_without_daemon_role("commit").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_without_daemon_role_is_refused_on_stop() {
    assert_spawn_refused_without_daemon_role("stop").await;
}

async fn assert_spawn_refused_without_daemon_role(kind: &str) {
    let temp = tempfile::tempdir().unwrap();
    let owner = SecretKey::generate();
    let policy = policy(
        temp.path(),
        &format!("{} role=owner-device laptop\n", owner.public()),
    );
    let stub = Arc::new(Stub::default());
    let (endpoint, addr) = listener().await;
    let accepts = tokio::spawn({
        let (endpoint, stub) = (endpoint.clone(), Arc::clone(&stub));
        let socket = temp.path().join("daemon.sock");
        async move {
            listen(
                &endpoint,
                policy,
                socket,
                stub,
                Arc::new(federation::Pool::default()),
            )
            .await
        }
    });
    let client = loopback().secret_key(owner).bind().await.unwrap();
    let refused = federation_request(&client, addr, spawn_request(kind))
        .await
        .unwrap_err();
    assert!(
        refused.contains("federation needs the daemon role"),
        "{refused}"
    );
    assert_eq!(
        stub.0.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a {kind} from a non-daemon peer must not reach the protocol"
    );
    client.close().await;
    endpoint.close().await;
    accepts.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_device_peer_cannot_call_describe_offers() {
    let temp = tempfile::tempdir().unwrap();
    let (owner, daemon) = (SecretKey::generate(), SecretKey::generate());
    let policy = policy(
        temp.path(),
        &format!(
            "{} role=owner-device laptop\n{} role=daemon ai-core\n",
            owner.public(),
            daemon.public()
        ),
    );
    let stub = Arc::new(Stub::default());
    let (endpoint, addr) = listener().await;
    let accepts = tokio::spawn({
        let (endpoint, stub) = (endpoint.clone(), Arc::clone(&stub));
        let socket = temp.path().join("daemon.sock");
        async move {
            listen(
                &endpoint,
                policy,
                socket,
                stub,
                Arc::new(federation::Pool::default()),
            )
            .await
        }
    });
    let client = loopback().secret_key(owner).bind().await.unwrap();
    let refused = federation_request(&client, addr.clone(), wire::Request::DescribeOffers)
        .await
        .unwrap_err();
    assert!(
        refused.contains("federation needs the daemon role"),
        "{refused}"
    );
    client.close().await;
    assert_eq!(
        stub.0.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "DescribeOffers from an owner-device peer reached the protocol"
    );
    let client = loopback().secret_key(daemon).bind().await.unwrap();
    assert!(matches!(
        federation_request(&client, addr, wire::Request::DescribeOffers).await,
        Ok(wire::Reply::Refused(_))
    ));
    assert_eq!(stub.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    client.close().await;
    endpoint.close().await;
    accepts.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_daemon_peer_reaches_the_federation_protocol() {
    let temp = tempfile::tempdir().unwrap();
    let (owner, legacy, daemon, stranger) = (
        SecretKey::generate(),
        SecretKey::generate(),
        SecretKey::generate(),
        SecretKey::generate(),
    );
    let policy = policy(
        temp.path(),
        &format!(
            "{} role=owner-device laptop\n{} old laptop\n{} role=daemon ai-core\n",
            owner.public(),
            legacy.public(),
            daemon.public()
        ),
    );
    let stub = Arc::new(Stub::default());
    let (endpoint, addr) = listener().await;
    let accepts = tokio::spawn({
        let (endpoint, stub) = (endpoint.clone(), Arc::clone(&stub));
        let socket = temp.path().join("daemon.sock");
        async move {
            listen(
                &endpoint,
                policy,
                socket,
                stub,
                Arc::new(federation::Pool::default()),
            )
            .await
        }
    });
    for (key, expected) in [
        (owner, "federation needs the daemon role"),
        (legacy, "federation needs the daemon role"),
        (stranger, "peer not allowed"),
    ] {
        let client = loopback().secret_key(key).bind().await.unwrap();
        let refused = federation_hello(&client, addr.clone()).await.unwrap_err();
        assert!(refused.contains(expected), "{refused}");
        client.close().await;
    }
    assert_eq!(
        stub.0.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no frame from a refused peer reached the protocol"
    );
    let client = loopback().secret_key(daemon).bind().await.unwrap();
    assert!(matches!(
        federation_hello(&client, addr).await,
        Ok(wire::Reply::Hello(_))
    ));
    assert_eq!(stub.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    client.close().await;
    endpoint.close().await;
    accepts.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restarted_peer_is_dialed_at_the_address_it_dialed_from() {
    let key = SecretKey::generate();
    let peer = key.public();
    let endpoint = |key: SecretKey| {
        loopback()
            .secret_key(key)
            .alpns(vec![FEDERATION_ALPN.to_vec()])
    };
    let client = endpoint(SecretKey::generate()).bind().await.unwrap();
    let first = endpoint(key.clone()).bind().await.unwrap();
    let first_addr = *first.addr().ip_addrs().next().unwrap();
    let served = tokio::spawn({
        let first = first.clone();
        async move { first.accept().await.unwrap().await.unwrap() }
    });
    let old = federation::dial(&client, peer, &[first_addr])
        .await
        .unwrap();
    let old_server = served.await.unwrap();
    old.close(0u32.into(), b"done");
    old_server.close(0u32.into(), b"done");
    drop(old);
    drop(old_server);
    first.close().await;
    let second = endpoint(key).bind().await.unwrap();
    let second_addr = *second.addr().ip_addrs().next().unwrap();
    assert_ne!(first_addr, second_addr);
    let served = tokio::spawn({
        let second = second.clone();
        async move { second.accept().await.unwrap().await.unwrap() }
    });
    // The peer restarted on a new port; the old path is still in iroh's cache.
    // A reconnect must pass the address the restarted peer dialed in from.
    let fresh = tokio::time::timeout(
        Duration::from_secs(5),
        federation::dial(&client, peer, &[second_addr]),
    )
    .await
    .expect("redial with the peer's new address should not wait for the dead path")
    .unwrap();
    let _server_conn = served.await.unwrap();
    fresh.close(0u32.into(), b"done");
    second.close().await;
    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reverse_federation_streams_close_when_the_peer_loses_the_daemon_role() {
    let temp = tempfile::tempdir().unwrap();
    let peer_key = SecretKey::generate();
    let policy = policy(
        temp.path(),
        &format!("{} role=daemon ai-core\n", peer_key.public()),
    );
    let stub = Arc::new(Stub::default());
    let (local_endpoint, _) = listener().await;
    let (peer_endpoint, _) = listener().await;
    let accepted = tokio::spawn({
        let peer_endpoint = peer_endpoint.clone();
        async move { peer_endpoint.accept().await.unwrap().await.unwrap() }
    });
    let connection = local_endpoint
        .connect(peer_endpoint.addr(), FEDERATION_ALPN)
        .await
        .unwrap();
    let served = tokio::spawn({
        let connection = connection.clone();
        let stub = Arc::clone(&stub);
        let endpoint = local_endpoint.clone();
        let pool = Arc::new(federation::Pool::default());
        let peer_key = peer_key.clone();
        let peers = policy.peers();
        async move {
            federation::serve_outgoing(
                connection,
                stub,
                endpoint,
                pool,
                federation::daemon_id(peer_key.public()),
                peers,
            )
            .await
        }
    });
    let peer_connection = accepted.await.unwrap();
    let (mut send, mut recv) = peer_connection.open_bi().await.unwrap();
    send.write_all(&wire::encode_frame(&wire::Request::Hello(wire::Hello::new(1))).unwrap())
        .await
        .unwrap();
    send.finish().unwrap();
    let mut header = [0; 4];
    recv.read_exact(&mut header).await.unwrap();
    let mut body = vec![0; wire::frame_len(header).unwrap()];
    recv.read_exact(&mut body).await.unwrap();
    assert!(matches!(
        wire::decode_frame::<wire::Reply>(&body).unwrap(),
        wire::Reply::Hello(_)
    ));
    assert!(PeerAllowlist::revoke(temp.path(), peer_key.public()).unwrap());
    policy.reload();
    let closed = tokio::time::timeout(Duration::from_secs(5), peer_connection.closed()).await;
    assert!(
        closed.is_ok(),
        "a reverse federation connection must close when its peer loses the daemon role"
    );
    served.abort();
    local_endpoint.close().await;
    peer_endpoint.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_advertises_listening_addrs_for_redial_hint() {
    let temp = tempfile::tempdir().unwrap();
    let daemon = SecretKey::generate();
    let policy = policy(
        temp.path(),
        &format!("{} role=daemon ai-core\n", daemon.public()),
    );
    let (endpoint, addr) = listener().await;
    let pool = Arc::new(federation::Pool::default());
    let accepts = tokio::spawn({
        let (endpoint, pool) = (endpoint.clone(), Arc::clone(&pool));
        let socket = temp.path().join("daemon.sock");
        async move { listen(&endpoint, policy, socket, Arc::new(Stub::default()), pool).await }
    });
    let client = loopback().secret_key(daemon.clone()).bind().await.unwrap();
    let advertised = *client.addr().ip_addrs().next().unwrap();
    let connection = client.connect(addr, FEDERATION_ALPN).await.unwrap();
    let (mut send, mut recv) = connection.open_bi().await.unwrap();
    send.write_all(
        &wire::encode_frame(&wire::Request::Hello(
            wire::Hello::new(1).with_addrs([advertised]),
        ))
        .unwrap(),
    )
    .await
    .unwrap();
    send.finish().unwrap();
    let mut header = [0; 4];
    recv.read_exact(&mut header).await.unwrap();
    let mut body = vec![0; wire::frame_len(header).unwrap()];
    recv.read_exact(&mut body).await.unwrap();
    assert!(matches!(
        wire::decode_frame::<wire::Reply>(&body).unwrap(),
        wire::Reply::Hello(_)
    ));
    assert_eq!(pool.direct_addrs(daemon.public()), vec![advertised]);
    let reused = pool
        .inbound_connection(daemon.public())
        .expect("the authenticated inbound connection is kept for outbound requests");
    assert_eq!(reused.conn.remote_id(), client.id());
    connection.close(0u32.into(), b"done");
    client.close().await;
    endpoint.close().await;
    accepts.await.unwrap();
}

/// Send one raw frame on a fresh Harness stream and return its reply. The
/// hello reply comes first, so its capabilities are returned with it.
fn rig_skill_call(key: SecretKey, addr: EndpointAddr, request: &Value) -> (Value, Value) {
    use std::io::{BufRead, Write};
    let connection = IrohConnection::dial(loopback().secret_key(key), addr).unwrap();
    let transport: Box<dyn jcode_sdk::Transport> =
        Box::new(IrohTransport::open(connection).unwrap());
    let (mut read, mut write) = transport.split().unwrap();
    let mut next = |id: u64| loop {
        let mut line = String::new();
        assert!(read.read_line(&mut line).unwrap() > 0, "stream closed");
        let frame: Value = serde_json::from_str(&line).unwrap();
        if frame["reply_to"] == id {
            break frame;
        }
    };
    writeln!(
        write,
        "{}",
        json!({"v":1,"id":1,"req":"hello","min_version":1,"max_version":1,"client":"openrig"})
    )
    .unwrap();
    write.flush().unwrap();
    let hello = next(1);
    writeln!(write, "{request}").unwrap();
    write.flush().unwrap();
    (hello, next(request["id"].as_u64().unwrap()))
}

fn rig_skill_request(root: &Path) -> Value {
    let content = "---\nname: probe\n---\nmarker r1-7f3a\n";
    json!({
        "v": 1, "id": 2, "req": "install_rig_skill",
        "seat": "seat-1", "generation": "g1", "working_dir": root,
        "skill": {"name": "probe", "version": 1, "required": true, "files": [{
            "path": "SKILL.md",
            "sha256": format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(content)),
            "content_base64": "LS0tCm5hbWU6IHByb2JlCi0tLQptYXJrZXIgcjEtN2YzYQo=",
        }]},
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rig_skill_install_binds_the_grant_to_the_transport_peer_and_role() {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("daemon.sock");
    let mut daemon = fake_daemon(UnixListener::bind(&socket).unwrap());
    let [owner, other_owner, peer_daemon] = std::array::from_fn(|_| SecretKey::generate());
    let policy = policy(
        temp.path(),
        &format!(
            "{} role=owner-device rig\n{} role=owner-device laptop\n{} role=daemon ai-core\n",
            owner.public(),
            other_owner.public(),
            peer_daemon.public()
        ),
    );
    let root = std::fs::canonicalize(temp.path()).unwrap().join("seat");
    std::fs::create_dir(&root).unwrap();
    let scoped_root = root.with_file_name("scoped-seat");
    std::fs::create_dir(&scoped_root).unwrap();
    std::fs::write(
        temp.path().join("rig-skill-grants.json"),
        json!([
            {"peer": owner.public().to_string(), "seat": "seat-1", "generation": "g1",
              "root": root, "allow_agents_merge": true},
            {"peer": owner.public().to_string(), "rig_id": "rig-a", "seat": "seat-1",
              "seat_scoped": true, "root": scoped_root, "allow_agents_merge": true},
        ])
        .to_string(),
    )
    .unwrap();
    std::fs::set_permissions(
        temp.path().join("rig-skill-grants.json"),
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    let (endpoint, addr) = listener().await;
    let accepts = tokio::spawn({
        let endpoint = endpoint.clone();
        async move {
            listen(
                &endpoint,
                policy,
                socket,
                Arc::new(Stub::default()),
                Arc::new(federation::Pool::default()),
            )
            .await
        }
    });
    let request = rig_skill_request(&root);
    let mut scoped_install = rig_skill_request(&scoped_root);
    scoped_install["rig_id"] = "rig-a".into();
    scoped_install["operation_id"] = "install-probe".into();
    let prune = json!({
        "v": 1, "id": 4, "req": "prune_rig_skills", "rig_id": "rig-a",
        "seat_id": "seat-1", "seat_generation": "g2", "target_cwd": scoped_root,
        "active_skill_names": [], "operation_id": "prune-probe",
    });
    let skill = root.join(".jcode/skills/probe/SKILL.md");
    let agents = root.join("AGENTS.md");
    std::fs::write(&agents, "local user guidance\n").unwrap();
    let guidance = json!({
        "v": 1, "id": 3, "req": "merge_rig_agents", "seat": "seat-1",
        "generation": "g1", "working_dir": root, "expected_sha256": null,
        "content": "managed remote guidance\n",
    });
    for extension in [&scoped_install, &guidance, &prune] {
        let local = serde_json::from_value::<jcode_harness_api::ClientFrame>(extension.clone())
            .expect("extensions decode through the local forward-compatibility catch-all");
        assert!(matches!(
            local.request,
            jcode_harness_api::ApiRequest::Unknown
        ));
    }
    tokio::task::spawn_blocking(move || {
        let cap = json!("rig_skill_install_v1");
        let guidance_cap = json!("rig_agents_merge_v1");
        let prune_cap = json!("rig_skills_prune_v1");
        // A daemon peer never sees the capability and is refused by role.
        let (hello, refused) = rig_skill_call(peer_daemon.clone(), addr.clone(), &request);
        assert!(!hello["capabilities"].as_array().unwrap().contains(&cap));
        assert_eq!(refused["code"], "permission_denied", "{refused}");
        let (hello, refused) = rig_skill_call(other_owner.clone(), addr.clone(), &request);
        assert!(hello["capabilities"].as_array().unwrap().contains(&cap));
        assert_eq!(refused["code"], "permission_denied", "{refused}");
        assert!(!skill.exists());
        let (_, installed) = rig_skill_call(owner.clone(), addr.clone(), &request);
        assert_eq!(installed["ev"], "rig_skill_installed", "{installed}");
        assert!(
            std::fs::read_to_string(&skill)
                .unwrap()
                .contains("marker r1-7f3a")
        );
        let (_, again) = rig_skill_call(owner.clone(), addr.clone(), &request);
        assert_eq!(again, installed);
        for key in [peer_daemon, other_owner] {
            let (hello, denied) = rig_skill_call(key.clone(), addr.clone(), &guidance);
            assert!(
                !hello["capabilities"]
                    .as_array()
                    .unwrap()
                    .contains(&guidance_cap)
            );
            assert_eq!(denied["code"], "permission_denied", "{denied}");
            let (hello, denied) = rig_skill_call(key, addr.clone(), &prune);
            assert!(
                !hello["capabilities"]
                    .as_array()
                    .unwrap()
                    .contains(&prune_cap)
            );
            assert_eq!(denied["code"], "permission_denied", "{denied}");
        }
        assert_eq!(
            std::fs::read_to_string(&agents).unwrap(),
            "local user guidance\n"
        );
        let (hello, merged) = rig_skill_call(owner.clone(), addr.clone(), &guidance);
        assert!(
            hello["capabilities"]
                .as_array()
                .unwrap()
                .contains(&guidance_cap)
        );
        assert_eq!(merged["ev"], "rig_agents_merged", "{merged}");
        let saved = std::fs::read_to_string(&agents).unwrap();
        assert!(saved.starts_with("local user guidance\n"));
        assert!(saved.contains("\nmanaged remote guidance\n"));
        let (_, retry) = rig_skill_call(owner.clone(), addr.clone(), &guidance);
        assert_eq!(retry, merged);
        assert_eq!(std::fs::read_to_string(&agents).unwrap(), saved);

        let (hello, installed) = rig_skill_call(owner.clone(), addr.clone(), &scoped_install);
        assert!(
            hello["capabilities"]
                .as_array()
                .unwrap()
                .contains(&prune_cap)
        );
        assert_eq!(installed["ev"], "rig_skill_installed", "{installed}");
        let scoped_skill = scoped_root.join(".agents/skills/probe/SKILL.md");
        assert!(scoped_skill.is_file());
        let mut reused = scoped_install.clone();
        reused["generation"] = "g2".into();
        let (_, conflict) = rig_skill_call(owner.clone(), addr.clone(), &reused);
        assert_eq!(conflict["code"], "invalid_request", "{conflict}");
        assert!(
            conflict["message"]
                .as_str()
                .unwrap()
                .starts_with("operation_id_conflict:"),
            "{conflict}"
        );

        let mut scoped_guidance = guidance.clone();
        scoped_guidance["rig_id"] = "rig-a".into();
        scoped_guidance["generation"] = "g2".into();
        scoped_guidance["working_dir"] = scoped_install["working_dir"].clone();
        scoped_guidance["operation_id"] = "merge-probe".into();
        let (_, merged) = rig_skill_call(owner.clone(), addr.clone(), &scoped_guidance);
        assert_eq!(merged["ev"], "rig_agents_merged", "{merged}");
        assert_eq!(merged["generation"], "g2");
        assert!(
            std::fs::read_to_string(scoped_root.join("AGENTS.md"))
                .unwrap()
                .contains("\nmanaged remote guidance\n")
        );
        let mut wrong_rig = prune.clone();
        wrong_rig["rig_id"] = "rig-b".into();
        let (_, denied) = rig_skill_call(owner.clone(), addr.clone(), &wrong_rig);
        assert_eq!(denied["code"], "permission_denied", "{denied}");
        assert!(scoped_skill.is_file());
        let (_, pruned) = rig_skill_call(owner.clone(), addr.clone(), &prune);
        assert_eq!(pruned["ev"], "rig_skills_pruned", "{pruned}");
        assert_eq!(pruned["removed"], json!(["probe"]));
        let (_, retry) = rig_skill_call(owner, addr, &prune);
        assert_eq!(retry, pruned);
        assert!(!scoped_skill.exists());
    })
    .await
    .unwrap();
    while let Ok(frame) = daemon.try_recv() {
        assert_ne!(
            frame["type"], "install_rig_skill",
            "an install reached the daemon"
        );
        assert!(!frame.to_string().contains("install_rig_skill"));
        assert!(!frame.to_string().contains("merge_rig_agents"));
        assert!(!frame.to_string().contains("prune_rig_skills"));
    }
    endpoint.close().await;
    accepts.await.unwrap();
}
