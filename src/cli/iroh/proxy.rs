//! `jcode iroh proxy`: serve a remote daemon's Harness API on a loopback
//! WebSocket using the local gateway's framing and a local bearer token.

use super::*;
use futures::{SinkExt, StreamExt, stream::SplitSink};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{
    Callback, ErrorResponse, Request, Response,
};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use jcode_sdk::IrohConnection;

type Ws = tokio_tungstenite::WebSocketStream<TcpStream>;
type WsSink = SplitSink<Ws, Message>;

/// Parse `--listen` and refuse anything that is not a loopback address.
pub(super) fn parse_loopback_listen(text: &str) -> Result<std::net::SocketAddr> {
    let addr: std::net::SocketAddr = text.parse().with_context(|| {
        format!("listen must be an IP address and port such as 127.0.0.1:45789, got {text:?}")
    })?;
    anyhow::ensure!(
        addr.ip().is_loopback(),
        "refusing to listen on non-loopback address {addr}; use 127.0.0.1:<port> or [::1]:<port>"
    );
    Ok(addr)
}

/// Run the proxy until the process is stopped.
pub(super) async fn run(target: String, listen: String, token_file: Option<PathBuf>) -> Result<()> {
    let listen_addr = parse_loopback_listen(&listen)?;
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let listener = TcpListener::bind(listen_addr)
        .await
        .with_context(|| format!("bind proxy listener on {listen_addr}"))?;
    let local_addr = listener.local_addr()?;
    let token_path = match token_file {
        Some(path) => path,
        None => crate::storage::jcode_dir()?
            .join("iroh")
            .join(format!("proxy-{}.token", local_addr.port())),
    };
    if let Some(parent) = token_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create token directory {}", parent.display()))?;
    }
    crate::storage::write_text_secret(&token_path, &format!("{token}\n"))
        .with_context(|| format!("write token file {}", token_path.display()))?;
    println!("Proxy URL: ws://{local_addr}/harness/v1");
    println!("Token file: {}", token_path.display());
    let relays = parsed_relays(&crate::config::config().iroh.relay_urls)?;
    let remote = Arc::new(Remote::new(target, relays));
    accept_loop(listener, token, remote).await
}

async fn accept_loop(listener: TcpListener, token: String, remote: Arc<Remote>) -> Result<()> {
    loop {
        let (stream, peer) = listener.accept().await?;
        let token = token.clone();
        let remote = Arc::clone(&remote);
        tokio::spawn(async move {
            if let Err(error) = serve_connection(stream, &token, remote).await {
                crate::logging::debug(&format!(
                    "iroh proxy connection from {peer} ended: {error:#}"
                ));
            }
        });
    }
}

async fn serve_connection(stream: TcpStream, token: &str, remote: Arc<Remote>) -> Result<()> {
    let mut ws = accept_ws(stream, token).await?;
    let first_text = read_first_text(&mut ws).await?;
    let first_request_id = text_request_id(&first_text);
    let (remote_stream, connection) = match remote.open().await {
        Ok(opened) => opened,
        Err(reason) => {
            send_harness_error(&mut ws, first_request_id, &reason).await?;
            close_ws(&mut ws, &format!("iroh connection closed: {reason}")).await;
            return Ok(());
        }
    };
    let reason_connection = Arc::clone(&connection);
    let reason = Box::new(move || reason_connection.close_reason());
    let result = relay_ws(ws, remote_stream, Some(first_text), reason).await;
    if connection.close_reason().is_some() {
        remote.forget(&connection).await;
    }
    result
}

/// Accept a WebSocket connection on the loopback listener with the same
/// Bearer-only `/harness/v1` rules as the local gateway.
pub(super) async fn accept_ws(stream: TcpStream, token: &str) -> Result<Ws> {
    Ok(tokio_tungstenite::accept_hdr_async(stream, HarnessHandshake(token)).await?)
}

struct HarnessHandshake<'a>(&'a str);

impl Callback for HarnessHandshake<'_> {
    fn on_request(
        self,
        request: &Request,
        response: Response,
    ) -> std::result::Result<Response, ErrorResponse> {
        let token = self.0;
        if request.uri().path() != "/harness/v1" {
            return Err(ws_error_response(
                404,
                "Not Found",
                "WebSocket endpoint not found",
            ));
        }
        if request.uri().query().is_some() {
            return Err(ws_error_response(
                401,
                "Unauthorized",
                "Harness requires Bearer authorization",
            ));
        }
        let Some(header) = request.headers().get("authorization") else {
            return Err(ws_error_response(
                401,
                "Unauthorized",
                "Harness requires Bearer authorization",
            ));
        };
        let Ok(header) = header.to_str() else {
            return Err(ws_error_response(
                401,
                "Unauthorized",
                "Authorization must be 'Bearer <token>'",
            ));
        };
        let mut parts = header.split_whitespace();
        let scheme = parts.next();
        let Some(value) = parts.next() else {
            return Err(ws_error_response(
                401,
                "Unauthorized",
                "Authorization must be 'Bearer <token>'",
            ));
        };
        if !scheme.is_some_and(|scheme| scheme.eq_ignore_ascii_case("bearer"))
            || parts.next().is_some()
        {
            return Err(ws_error_response(
                401,
                "Unauthorized",
                "Authorization must be 'Bearer <token>'",
            ));
        }
        if value.len() != token.len()
            || value
                .as_bytes()
                .iter()
                .zip(token.as_bytes())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                != 0
        {
            return Err(ws_error_response(401, "Unauthorized", "Unauthorized"));
        }
        Ok(response)
    }
}

fn ws_error_response(status: u16, reason: &str, body: &str) -> ErrorResponse {
    let primary = tokio_tungstenite::tungstenite::http::Response::builder()
        .status(status)
        .header("Content-Type", "text/plain; charset=utf-8")
        .header("Connection", "close")
        .body(Some(format!("{body}\n")));
    if let Ok(response) = primary {
        return response;
    }
    let fallback = tokio_tungstenite::tungstenite::http::Response::builder()
        .status(500)
        .body(Some(format!("{reason}\n")));
    if let Ok(response) = fallback {
        return response;
    }
    let mut response =
        tokio_tungstenite::tungstenite::http::Response::new(Some(format!("{reason}\n")));
    *response.status_mut() =
        tokio_tungstenite::tungstenite::http::StatusCode::INTERNAL_SERVER_ERROR;
    response
}

async fn read_first_text(ws: &mut Ws) -> Result<String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        anyhow::ensure!(!remaining.is_zero(), "client did not send a harness hello");
        let message = match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(message)) => message?,
            Ok(None) => anyhow::bail!("client closed before hello"),
            Err(_) => anyhow::bail!("client did not send a harness hello"),
        };
        match message {
            Message::Text(text) => return Ok(text.to_string()),
            Message::Ping(data) => ws.send(Message::Pong(data)).await?,
            Message::Close(_) => anyhow::bail!("client closed before hello"),
            _ => {}
        }
    }
}

fn text_request_id(text: &str) -> Option<u64> {
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => return None,
    };
    value.get("id")?.as_u64()
}

fn refusal_code(reason: &str) -> &'static str {
    if reason.to_ascii_lowercase().contains("not allowed") {
        "permission_denied"
    } else {
        "internal"
    }
}

async fn send_harness_error(ws: &mut Ws, reply_to: Option<u64>, reason: &str) -> Result<()> {
    let mut frame = serde_json::json!({
        "v": 1,
        "ev": "error",
        "code": refusal_code(reason),
        "message": format!("iroh peer refused the harness stream: {reason}"),
    });
    if let Some(id) = reply_to {
        frame["reply_to"] = serde_json::json!(id);
    }
    ws.send(Message::Text(frame.to_string())).await?;
    Ok(())
}

async fn close_ws(ws: &mut Ws, reason: &str) {
    let reason = truncate_close_reason(reason);
    if let Err(error) = ws
        .send(Message::Close(Some(CloseFrame {
            code: CloseCode::Error,
            reason: reason.into(),
        })))
        .await
    {
        crate::logging::debug(&format!("proxy could not send close frame: {error}"));
    }
    if let Err(error) = ws.flush().await {
        crate::logging::debug(&format!("proxy could not flush close frame: {error}"));
    }
}

fn truncate_close_reason(reason: &str) -> String {
    let mut out = String::new();
    for ch in reason.chars() {
        if out.len() + ch.len_utf8() > 123 {
            break;
        }
        out.push(ch);
    }
    out
}

/// One local WebSocket relayed onto one remote Harness API stream.
pub(super) async fn relay_ws<R, W>(
    ws: Ws,
    remote: (R, W),
    initial: Option<String>,
    reason: Box<dyn Fn() -> Option<String> + Send + Sync>,
) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send,
{
    let (recv, mut send) = remote;
    let (mut ws_sink, mut ws_source) = ws.split();
    let mut first_request_id = None;
    let mut forwarded_remote = false;
    if let Some(text) = initial {
        first_request_id = text_request_id(&text);
        if write_frame_line(&mut send, &text).await.is_err() {
            let reason_text = reason().unwrap_or_else(|| "iroh connection closed".to_string());
            send_remote_error_and_close(&mut ws_sink, first_request_id, &reason_text, false).await;
            return Ok(());
        }
    }
    let (line_tx, mut line_rx) = tokio::sync::mpsc::channel::<Option<std::io::Result<String>>>(32);
    let reader_task = tokio::spawn(async move {
        let mut reader = BufReader::new(recv);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line).await {
                Ok(0) => {
                    if line_tx.send(None).await.is_err() {
                        break;
                    }
                    break;
                }
                Ok(_) => {
                    if line_tx.send(Some(Ok(line))).await.is_err() {
                        break;
                    }
                }
                Err(error) => {
                    if line_tx.send(Some(Err(error))).await.is_err() {
                        break;
                    }
                    break;
                }
            }
        }
    });
    enum End {
        LocalClosed,
        RemoteClosed { error: Option<String> },
    }
    let end = loop {
        tokio::select! {
            message = ws_source.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        if first_request_id.is_none() {
                            first_request_id = text_request_id(&text);
                        }
                        if let Err(error) = write_frame_line(&mut send, &text).await {
                            break End::RemoteClosed { error: Some(format!("{error:#}")) };
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if ws_sink.send(Message::Pong(data)).await.is_err() {
                            break End::LocalClosed;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break End::LocalClosed,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break End::LocalClosed,
                }
            }
            line = line_rx.recv() => {
                match line {
                    Some(Some(Ok(line))) => {
                        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                        if !trimmed.is_empty() {
                            forwarded_remote = true;
                            if ws_sink.send(Message::Text(trimmed)).await.is_err() {
                                break End::LocalClosed;
                            }
                        }
                    }
                    Some(Some(Err(error))) => break End::RemoteClosed { error: Some(error.to_string()) },
                    Some(None) | None => break End::RemoteClosed { error: None },
                }
            }
        }
    };
    reader_task.abort();
    match end {
        End::LocalClosed => {}
        End::RemoteClosed { error } => {
            let reason_text = reason()
                .or(error)
                .unwrap_or_else(|| "iroh connection closed".to_string());
            send_remote_error_and_close(
                &mut ws_sink,
                first_request_id,
                &reason_text,
                forwarded_remote,
            )
            .await;
        }
    }
    Ok(())
}

async fn send_remote_error_and_close(
    ws_sink: &mut WsSink,
    first_request_id: Option<u64>,
    reason: &str,
    forwarded_remote: bool,
) {
    if !forwarded_remote && let Some(id) = first_request_id {
        let frame = serde_json::json!({
            "v": 1,
            "reply_to": id,
            "ev": "error",
            "code": refusal_code(reason),
            "message": format!("iroh peer refused the harness stream: {reason}"),
        });
        if let Err(error) = ws_sink.send(Message::Text(frame.to_string())).await {
            crate::logging::debug(&format!("proxy could not send refusal frame: {error}"));
        }
    }
    let close_reason = truncate_close_reason(&format!("iroh connection closed: {reason}"));
    if let Err(error) = ws_sink
        .send(Message::Close(Some(CloseFrame {
            code: CloseCode::Error,
            reason: close_reason.into(),
        })))
        .await
    {
        crate::logging::debug(&format!("proxy could not close local socket: {error}"));
    }
    if let Err(error) = ws_sink.flush().await {
        crate::logging::debug(&format!("proxy could not flush local close: {error}"));
    }
}

async fn write_frame_line(send: &mut (impl AsyncWrite + Unpin), text: &str) -> Result<()> {
    send.write_all(text.as_bytes()).await?;
    if !text.ends_with('\n') {
        send.write_all(b"\n").await?;
    }
    send.flush().await?;
    Ok(())
}

struct Remote {
    target: String,
    relays: Vec<RelayUrl>,
    connection: Mutex<Option<Arc<IrohConnection>>>,
}

impl Remote {
    fn new(target: String, relays: Vec<RelayUrl>) -> Self {
        Self {
            target,
            relays,
            connection: Mutex::new(None),
        }
    }

    async fn open(
        &self,
    ) -> std::result::Result<((RecvStream, SendStream), Arc<IrohConnection>), String> {
        let mut guard = self.connection.lock().await;
        let connection = match guard.clone() {
            Some(connection) if connection.close_reason().is_none() => connection,
            _ => {
                *guard = None;
                let target = self.target.clone();
                let relays = self.relays.clone();
                let connection = tokio::task::spawn_blocking(move || {
                    IrohConnection::connect_with_relays(&target, relays)
                })
                .await
                .map_err(|error| format!("iroh dial task failed: {error}"))?
                .map_err(|error| format!("{error:#}"))?;
                let connection = Arc::new(connection);
                *guard = Some(Arc::clone(&connection));
                connection
            }
        };
        drop(guard);
        match connection.open_bi().await {
            Ok((send, recv)) => Ok(((recv, send), connection)),
            Err(error) => {
                let reason = connection
                    .close_reason()
                    .unwrap_or_else(|| format!("{error:#}"));
                self.forget(&connection).await;
                Err(reason)
            }
        }
    }

    async fn forget(&self, connection: &Arc<IrohConnection>) {
        let mut guard = self.connection.lock().await;
        if guard
            .as_ref()
            .is_some_and(|cached| Arc::ptr_eq(cached, connection))
        {
            *guard = None;
        }
    }
}
