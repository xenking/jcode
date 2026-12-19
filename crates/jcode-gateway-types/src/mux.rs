//! Negotiated Harness WebSocket multiplexing. Each binary message starts with
//! an opcode and a big-endian channel ID; data carries bytes of an NDJSON stream.
use std::collections::HashMap;
use std::future::{Future, pending};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{Instant, sleep_until};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

#[cfg(test)]
mod tests;

pub const HEADER: &str = "x-jcode-harness-mux";
pub const VERSION: &str = "1";
pub const MAX_LINE_BYTES: usize = 256 * 1024 * 1024;
const PREFIX: usize = 5;
const CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_CHANNELS: usize = 256;
const MAX_QUEUED_BYTES: usize = 16 * 1024 * 1024;
const BACKPRESSURE_TIMEOUT: Duration = Duration::from_millis(250);
const OPEN: u8 = 0;
const DATA: u8 = 1;
const CLOSE: u8 = 2;
const KEEPALIVE: Duration = Duration::from_secs(20);
const IDLE: Duration = Duration::from_secs(30);

type Bridge = Pin<Box<dyn Future<Output = ()> + Send>>;
type Filter = fn(&str) -> Option<String>;

struct Channel<T> {
    stream: T,
    bridge: Option<Bridge>,
}

enum Role<T, F> {
    Client(mpsc::Receiver<T>),
    Server(F),
}

/// The connector owns the sender. Closing it tears down the physical socket.
pub async fn client<S, T>(ws: WebSocketStream<S>, opens: mpsc::Receiver<T>)
where
    S: AsyncRead + AsyncWrite + Unpin,
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    relay::<_, _, fn() -> Channel<T>>(ws, Role::Client(opens), |_| None).await;
}

/// Each accepted channel gets its own bridge and cancellation lifetime.
pub async fn server<S, F, B>(ws: WebSocketStream<S>, mut bridge: F, filter: Filter)
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut(tokio::io::DuplexStream) -> B,
    B: Future<Output = ()> + Send + 'static,
{
    relay(
        ws,
        Role::Server(move || {
            let (stream, peer) = tokio::io::duplex(64 * 1024);
            Channel {
                stream,
                bridge: Some(Box::pin(bridge(peer))),
            }
        }),
        filter,
    )
    .await;
}

fn prefix(op: u8, id: u32) -> Vec<u8> {
    let mut bytes = vec![op];
    bytes.extend_from_slice(&id.to_be_bytes());
    bytes
}

struct Route {
    inbound: mpsc::Sender<Incoming>,
    task: AbortHandle,
    _closed: oneshot::Sender<()>,
}

struct Incoming {
    frame: Vec<u8>,
    _bytes: OwnedSemaphorePermit,
}

impl Route {
    async fn deliver(&self, frame: Vec<u8>, bytes: &Arc<Semaphore>) -> bool {
        // Bursts can fill the queue while a reader is still consuming it.
        // Wait for capacity without increasing either queue limit.
        tokio::time::timeout(BACKPRESSURE_TIMEOUT, async {
            let Ok(permit) = Arc::clone(bytes)
                .acquire_many_owned(frame.len() as u32)
                .await
            else {
                return false;
            };
            let _ = self
                .inbound
                .send(Incoming {
                    frame,
                    _bytes: permit,
                })
                .await;
            true
        })
        .await
        .unwrap_or(false)
    }
}

async fn relay<S, T, F>(ws: WebSocketStream<S>, mut role: Role<T, F>, filter: Filter)
where
    S: AsyncRead + AsyncWrite + Unpin,
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: FnMut() -> Channel<T>,
{
    let (mut sink, mut source) = ws.split();
    let (out, mut outbound) = mpsc::channel::<Message>(16);
    let send = async {
        let mut tick = tokio::time::interval_at(Instant::now() + KEEPALIVE, KEEPALIVE);
        loop {
            let message = tokio::select! {
                Some(message) = outbound.recv() => message,
                _ = tick.tick() => Message::Ping(Vec::new()),
            };
            if !matches!(
                tokio::time::timeout(IDLE, sink.send(message)).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
    };
    let route = async {
        let mut channels = HashMap::<u32, Route>::new();
        let bytes = Arc::new(Semaphore::new(MAX_QUEUED_BYTES));
        let mut tasks = JoinSet::new();
        let mut last_open = 0u32;
        let mut last_busy = Instant::now();
        let mut last_receive = Instant::now();
        let is_client = matches!(&role, Role::Client(_));
        loop {
            if !channels.is_empty() {
                last_busy = Instant::now();
            }
            tokio::select! {
                local = async {
                    match &mut role {
                        Role::Client(opens) => opens.recv().await,
                        Role::Server(_) => pending().await,
                    }
                } => {
                    let Some(stream) = local else { break };
                    if tasks.len() >= MAX_CHANNELS {
                        continue;
                    }
                    let Some(id) = last_open.checked_add(1) else { break };
                    last_open = id;
                    if out.send(Message::Binary(prefix(OPEN, id))).await.is_err() { break; }
                    let channel = Channel { stream, bridge: None };
                    channels.insert(id, spawn_channel(&mut tasks, id, channel, out.clone(), filter));
                }
                ws_message = source.next() => {
                    last_receive = Instant::now();
                    match ws_message {
                        Some(Ok(Message::Binary(frame))) if (PREFIX..=PREFIX + CHUNK_BYTES).contains(&frame.len()) => {
                            let id = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]);
                            match frame[0] {
                                OPEN if !is_client && id > last_open && frame.len() == PREFIX => {
                                    last_open = id;
                                    if tasks.len() >= MAX_CHANNELS {
                                        if out.send(Message::Binary(prefix(CLOSE, id))).await.is_err() { break; }
                                        continue;
                                    }
                                    if let Role::Server(accept) = &mut role {
                                        channels.insert(id, spawn_channel(&mut tasks, id, accept(), out.clone(), filter));
                                    }
                                }
                                DATA if frame.len() > PREFIX => {
                                    if let Some(channel) = channels.get(&id)
                                        && !channel.deliver(frame, &bytes).await
                                    {
                                        // A stalled stream must not block peers indefinitely.
                                        channel.task.abort();
                                        channels.remove(&id);
                                        if out.send(Message::Binary(prefix(CLOSE, id))).await.is_err() { break; }
                                    }
                                }
                                CLOSE if frame.len() == PREFIX => {
                                    // DATA before CLOSE may still be queued. Drop the sender so
                                    // the channel can deliver its final reply before EOF.
                                    channels.remove(&id);
                                }
                                _ => break,
                            }
                        }
                        Some(Ok(Message::Ping(data))) => {
                            if out.send(Message::Pong(data)).await.is_err() { break; }
                        }
                        Some(Ok(Message::Pong(_))) => {}
                        _ => break,
                    }
                }
                Some(Ok(id)) = tasks.join_next(), if !tasks.is_empty() => {
                    if channels.remove(&id).is_some()
                        && out.send(Message::Binary(prefix(CLOSE, id))).await.is_err()
                    { break; }
                }
                _ = sleep_until(last_busy + IDLE), if is_client && channels.is_empty() => break,
                _ = sleep_until(last_receive + 3 * KEEPALIVE) => break,
            }
        }
    };
    tokio::select! { _ = send => {}, _ = route => {} }
}

fn spawn_channel<T: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    tasks: &mut JoinSet<u32>,
    id: u32,
    channel: Channel<T>,
    out: mpsc::Sender<Message>,
    filter: Filter,
) -> Route {
    let (inbound, mut incoming) = mpsc::channel::<Incoming>(64);
    let (closed, remote_closed) = oneshot::channel();
    let task = tasks.spawn(async move {
        let (read, mut write) = tokio::io::split(channel.stream);
        let mut read = BufReader::new(read);
        let receive = async {
            while let Some(message) = incoming.recv().await {
                if write.write_all(&message.frame[PREFIX..]).await.is_err() {
                    // There is no local reader left to drain to.
                    break;
                }
            }
        };
        let send = async {
            loop {
                let mut frame = prefix(DATA, id);
                if (&mut read)
                    .take((MAX_LINE_BYTES + 1) as u64)
                    .read_until(b'\n', &mut frame)
                    .await?
                    == 0
                {
                    break;
                }
                if frame.pop() != Some(b'\n') {
                    break;
                }
                let text = std::str::from_utf8(&frame[PREFIX..]).map_err(std::io::Error::other)?;
                if let Some(filtered) = filter(text) {
                    frame.truncate(PREFIX);
                    frame.extend_from_slice(filtered.as_bytes());
                }
                frame.push(b'\n');
                if frame.len() <= PREFIX + CHUNK_BYTES {
                    if out.send(Message::Binary(frame)).await.is_err() {
                        break;
                    }
                } else {
                    for chunk in frame[PREFIX..].chunks(CHUNK_BYTES) {
                        let mut part = prefix(DATA, id);
                        part.extend_from_slice(chunk);
                        if out.send(Message::Binary(part)).await.is_err() {
                            return Ok(());
                        }
                    }
                }
            }
            Ok::<_, std::io::Error>(())
        };
        let pump = async {
            tokio::pin!(receive);
            tokio::select! {
                () = &mut receive => {},
                _ = send => {},
                _ = remote_closed => {
                    // Drain until EOF, a local write failure, or the close deadline.
                    tokio::select! {
                        biased;
                        () = receive => {},
                        () = tokio::time::sleep(Duration::from_secs(5)) => {},
                    }
                }
            }
        };
        if let Some(bridge) = channel.bridge {
            tokio::pin!(pump);
            tokio::select! { _ = &mut pump => {}, _ = bridge => pump.await }
        } else {
            pump.await;
        }
        id
    });
    Route {
        inbound,
        task,
        _closed: closed,
    }
}
