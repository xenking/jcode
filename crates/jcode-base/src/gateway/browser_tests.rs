use super::*;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{
    Error, client::IntoClientRequest, handshake::server::Request,
};
use tokio_tungstenite::{WebSocketStream, connect_async};

const ORIGIN: &str = "https://harness.example.test";
const HOST: &str = "harness.example.test";
const PROXY: &str = "X-Forwarded-Proto: https\r\n";
const AUTHORITY: &str = "Host: harness.example.test\r\nOrigin: https://harness.example.test\r\n";
const PAYLOAD: &str = r#"{"check":"browser Harness framing"}"#;

async fn start(origin: Option<String>) -> (SocketAddr, tokio::task::JoinHandle<Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, _) = tokio::sync::mpsc::unbounded_channel();
    let config = GatewayConfig {
        harness_enabled: true,
        harness_browser_origin: origin,
        harness_browser_terminal: true,
        ..Default::default()
    };
    let server = tokio::spawn(serve_gateway(
        listener,
        config,
        tx,
        PathBuf::new(),
        Some(|stream, _| {
            Box::pin(async move {
                let (stream, terminal) = match stream {
                    HarnessStream::BrowserTerminal(stream) => (stream, true),
                    HarnessStream::Ipc(stream) => (stream, false),
                    HarnessStream::Mux(_) => anyhow::bail!("browser requires text framing"),
                };
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Some(line) = lines.next_line().await? {
                    if terminal {
                        writer.write_all(b"terminal:").await?;
                    }
                    writer.write_all(line.as_bytes()).await?;
                    writer.write_all(b"\n").await?;
                }
                Ok(())
            })
        }),
    ));
    (address, server)
}

async fn http(
    address: SocketAddr,
    method: &str,
    path: &str,
    headers: &str,
    token: Option<&str>,
) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let auth = token.map_or_else(String::new, |token| {
        format!("Authorization: Bearer {token}\r\n")
    });
    let request = format!("{method} {path} HTTP/1.1\r\n{headers}{auth}Content-Length: 0\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
}

fn assert_http(response: &str, status: u16) {
    assert_eq!(
        response
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap(),
        status
    );
    let (headers, _) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.contains("\r\nCache-Control: no-store\r\n"));
    assert!(!headers.to_ascii_lowercase().contains("access-control-"));
}

async fn issue(address: SocketAddr, headers: &str, bearer: &str) -> String {
    let response = http(address, "POST", "/harness/v1/ticket", headers, Some(bearer)).await;
    assert_http(&response, 200);
    assert!(!response.contains(bearer));
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["expires_in"], 30);
    let ticket = body["ticket"].as_str().unwrap();
    assert_eq!(ticket.len(), 64);
    assert!(
        ticket
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    ticket.to_owned()
}

fn ws_request(address: SocketAddr, path: &str, ticket: &str, origin: &str) -> Request {
    let mut request = format!("ws://{address}{path}")
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    headers.insert("host", HOST.parse().unwrap());
    headers.insert("origin", origin.parse().unwrap());
    headers.insert("x-forwarded-proto", "https".parse().unwrap());
    headers.insert(
        "sec-websocket-protocol",
        format!("jcode-harness-v1, jcode-ticket.{ticket}")
            .parse()
            .unwrap(),
    );
    request
}

async fn assert_ws_refused(request: Request, status: u16) {
    match connect_async(request).await {
        Err(Error::Http(response)) => assert_eq!(response.status(), status),
        _ => panic!("expected HTTP {status} from the WebSocket upgrade"),
    }
}

async fn assert_echo(
    ws: &mut WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    prefix: &str,
) {
    ws.send(Message::Text(PAYLOAD.into())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(message) = ws.next().await {
            if let Message::Text(payload) = message.unwrap() {
                assert_eq!(payload.as_str(), format!("{prefix}{PAYLOAD}"));
                return;
            }
        }
        panic!("Harness closed before echoing the text frame");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn browser_tickets_require_same_origin_and_harness_bearer() {
    let _guard = crate::storage::lock_test_env();
    let mut devices = DeviceRegistry::default();
    let harness = devices.pair_device_scoped(
        "browser".into(),
        "Browser".into(),
        None,
        DeviceScope::Harness,
    );
    let phone = devices.pair_device("phone".into(), "Phone".into(), None);
    let (address, server) = start(Some(ORIGIN.into())).await;
    let endpoint = "/harness/v1/ticket";
    let good = format!("{AUTHORITY}{PROXY}");
    for headers in [
        AUTHORITY.to_owned(),
        format!("{AUTHORITY}{PROXY}X-Forwarded-Proto: http\r\n"),
        format!("Host: {HOST}\r\nOrigin: null\r\n{PROXY}"),
        format!("Host: {HOST}\r\nOrigin: https://wrong.example.test\r\n{PROXY}"),
        format!("Host: wrong.example.test\r\nOrigin: {ORIGIN}\r\n{PROXY}"),
        format!("{good}Origin: {ORIGIN}\r\n"),
        format!("{good}Host: {HOST}\r\n"),
    ] {
        assert_http(
            &http(address, "POST", endpoint, &headers, Some(&harness)).await,
            403,
        );
    }
    assert_http(&http(address, "OPTIONS", endpoint, &good, None).await, 405);
    assert_http(
        &http(
            address,
            "POST",
            "/harness/v1/ticket?x=1",
            &good,
            Some(&harness),
        )
        .await,
        400,
    );
    assert_http(&http(address, "POST", endpoint, &good, None).await, 401);
    assert_http(
        &http(address, "POST", endpoint, &good, Some(&phone)).await,
        401,
    );

    let (disabled_address, disabled) = start(None).await;
    assert_http(
        &http(disabled_address, "POST", endpoint, &good, Some(&harness)).await,
        404,
    );
    assert_ws_refused(
        ws_request(disabled_address, "/harness/v1", &"0".repeat(64), ORIGIN),
        404,
    )
    .await;
    disabled.abort();
    server.abort();
}

#[tokio::test]
async fn browser_tickets_redeem_once_and_follow_device_revocation() {
    let _guard = crate::storage::lock_test_env();
    let mut devices = DeviceRegistry::default();
    let harness = devices.pair_device_scoped(
        "browser".into(),
        "Browser".into(),
        None,
        DeviceScope::Harness,
    );
    let (address, server) = start(Some(ORIGIN.into())).await;
    let good = format!("{AUTHORITY}{PROXY}");
    let outstanding = issue(address, &good, &harness).await;
    let ticket = issue(address, &good, &harness).await;
    assert_ne!(ticket, outstanding);
    let request = ws_request(address, "/harness/v1", &ticket, ORIGIN);
    assert_ws_refused(
        ws_request(
            address,
            "/harness/v1",
            &ticket,
            "https://wrong.example.test",
        ),
        403,
    )
    .await;
    assert_ws_refused(ws_request(address, "/ws", &ticket, ORIGIN), 404).await;
    assert_ws_refused(ws_request(address, "/harness/v1?x=1", &ticket, ORIGIN), 401).await;
    let mut bad_host = request.clone();
    bad_host
        .headers_mut()
        .insert("host", "wrong.example.test".parse().unwrap());
    assert_ws_refused(bad_host, 403).await;
    let mut no_proxy = request.clone();
    no_proxy.headers_mut().remove("x-forwarded-proto");
    assert_ws_refused(no_proxy, 403).await;
    let mut mixed = request.clone();
    mixed.headers_mut().insert(
        "authorization",
        format!("Bearer {harness}").parse().unwrap(),
    );
    assert_ws_refused(mixed, 401).await;

    let (first, second) = tokio::join!(
        connect_async(request.clone()),
        connect_async(request.clone())
    );
    let (accepted, refused) = if first.is_ok() {
        (first, second)
    } else {
        (second, first)
    };
    let (mut browser, response) = accepted.unwrap();
    assert_eq!(
        response.headers()["sec-websocket-protocol"],
        "jcode-harness-v1"
    );
    assert!(matches!(refused, Err(Error::Http(response)) if response.status() == 401));
    assert_ws_refused(request, 401).await;
    assert_echo(&mut browser, "terminal:").await;

    let mut native = format!("ws://{address}/harness/v1")
        .into_client_request()
        .unwrap();
    native.headers_mut().insert(
        "authorization",
        format!("Bearer {harness}").parse().unwrap(),
    );
    let (mut native, response) = connect_async(native).await.unwrap();
    assert!(!response.headers().contains_key("sec-websocket-protocol"));
    assert_echo(&mut native, "").await;

    assert_eq!(revoke_device("browser").unwrap(), ["Browser"]);
    assert_ws_refused(
        ws_request(address, "/harness/v1", &outstanding, ORIGIN),
        401,
    )
    .await;
    assert_http(
        &http(address, "POST", "/harness/v1/ticket", &good, Some(&harness)).await,
        401,
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(Ok(message)) = browser.next().await {
            if matches!(message, Message::Close(_)) {
                return;
            }
        }
    })
    .await
    .expect("revoked browser connection remained open");
    server.abort();
}
