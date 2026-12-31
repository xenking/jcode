use std::{
    collections::HashMap,
    future::Future,
    io::{self, BufRead, BufReader, Write},
    pin::Pin,
    sync::{Arc, OnceLock, Weak},
    task::{Context, Poll},
    time::Duration,
};

use iroh::{
    Endpoint, EndpointAddr, RelayMode, RelayUrl, Watcher,
    endpoint::{Builder, Connection, RecvStream, SendStream, presets},
};
use iroh_tickets::endpoint::EndpointTicket;
use tokio::{
    io::{AsyncRead, ReadBuf},
    runtime::Runtime,
};
use tokio_util::{
    io::SyncIoBridge,
    sync::{CancellationToken, WaitForCancellationFutureOwned},
};

use crate::{ConnectOptions, Error, ErrorKind, JcodeClient, Result, Transport};

mod identity;
#[cfg(test)]
mod tests;
pub use identity::IrohIdentity;

/// The QUIC ALPN for the newline-delimited Harness API.
pub const IROH_HARNESS_ALPN: &[u8] = b"jcode/harness/1";
const DIAL_TIMEOUT: Duration = Duration::from_secs(15);

fn runtime() -> Result<&'static Runtime> {
    static RUNTIME: OnceLock<io::Result<Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            // Two workers, not one. iroh sends the first QUIC packet to every
            // known address at once, and netwatch 0.20.3 keeps a single waker
            // per UDP socket. On one worker the sends to reachable addresses
            // can lose their wakeup, and the dial then falls back to the relay.
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("jcode-iroh")
                .enable_all()
                .build()
        })
        .as_ref()
        .map_err(|error| connect_error("start iroh runtime", error))
}

fn connect_error(action: &str, error: impl std::fmt::Display) -> Error {
    Error::new(ErrorKind::ConnectFailed, format!("{action}: {error}"))
}

fn on_runtime<T: Send + 'static>(
    action: &'static str,
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    on_runtime_with_timeout(action, DIAL_TIMEOUT, work)
}

fn on_runtime_with_timeout<T: Send + 'static>(
    action: &'static str,
    timeout: Duration,
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    runtime()?.spawn(async move {
        let result = tokio::time::timeout(timeout, work)
            .await
            .map_err(|error| connect_error(action, error))
            .and_then(|result| result);
        if let Err(error) = tx.send(result) {
            eprintln!("jcode SDK could not return the iroh result for {action}: {error}");
        }
    });
    rx.recv().map_err(|error| connect_error(action, error))?
}

type PeerSlot = Arc<tokio::sync::Mutex<Weak<Connection>>>;

/// A local Iroh identity and transport policy. Keep one per identity and
/// policy while clients are active. Concurrent dials to the same peer share
/// a live QUIC connection. Each IrohTransport still owns an independent stream.
pub struct IrohEndpoint {
    bound: Endpoint,
    peers: tokio::sync::Mutex<HashMap<iroh::EndpointId, PeerSlot>>,
}

impl Drop for IrohEndpoint {
    fn drop(&mut self) {
        // Dropping the last iroh handle aborts the socket before the peer can
        // retire its subscriptions. Drain it on the SDK runtime, off the UI.
        if let Ok(rt) = runtime() {
            let endpoint = self.bound.clone();
            rt.spawn(async move { endpoint.close().await });
        }
    }
}

impl IrohEndpoint {
    /// Bind on the SDK runtime. Call from a blocking thread.
    pub fn bind(builder: Builder) -> Result<Arc<Self>> {
        on_runtime("bind iroh client endpoint", async move {
            let bound = builder
                .bind()
                .await
                .map_err(|error| connect_error("bind iroh client endpoint", error))?;
            Ok(Arc::new(Self {
                bound,
                peers: Default::default(),
            }))
        })
    }

    /// Dial this peer or reuse its live connection. Call from a blocking thread.
    /// Address hints are used when dialing a new connection.
    pub fn dial(self: &Arc<Self>, address: EndpointAddr) -> Result<IrohConnection> {
        let endpoint = self.clone();
        on_runtime_with_timeout(
            "dial iroh peer",
            DIAL_TIMEOUT + Duration::from_secs(2),
            async move {
                let slot = {
                    let mut peers = endpoint.peers.lock().await;
                    peers.retain(|_, slot| {
                        Arc::strong_count(slot) > 1
                            || slot.try_lock().map_or(true, |c| c.strong_count() > 0)
                    });
                    peers.entry(address.id).or_default().clone()
                };
                let mut current = slot.lock().await;
                let connection = match current.upgrade().filter(|c| c.close_reason().is_none()) {
                    Some(c) => c,
                    None => {
                        let c = Arc::new(connect_peer(&endpoint.bound, address).await?);
                        *current = Arc::downgrade(&c);
                        c
                    }
                };
                Ok(IrohConnection {
                    connection,
                    _endpoint: endpoint,
                })
            },
        )
    }
}

/// A connection to an iroh peer. Open one bidirectional stream per API client.
#[derive(Clone)]
pub struct IrohConnection {
    connection: Arc<Connection>,
    _endpoint: Arc<IrohEndpoint>,
}

impl IrohConnection {
    /// Dial a ticket or public endpoint ID using the identity in `JCODE_HOME`
    /// and iroh's default relay and address lookup. This is a blocking call.
    pub fn connect(target: &str) -> Result<Self> {
        Self::connect_with_relays(target, [])
    }

    /// Dial a ticket or public endpoint ID using the identity in `JCODE_HOME`
    /// and the given relay URLs instead of iroh's public relays. An empty
    /// list keeps the default public relays. This is a blocking call.
    pub fn connect_with_relays(
        target: &str,
        relays: impl IntoIterator<Item = RelayUrl>,
    ) -> Result<Self> {
        let address = match target.parse::<iroh::EndpointId>() {
            Ok(id) => EndpointAddr::new(id),
            Err(_) => target
                .parse::<EndpointTicket>()
                .map(EndpointAddr::from)
                .map_err(|error| connect_error("expected an iroh ticket or endpoint ID", error))?,
        };
        let identity = IrohIdentity::load_or_create(&crate::user_jcode_home())
            .map_err(|error| connect_error("load iroh identity", format_args!("{error:#}")))?;
        let builder = Endpoint::builder(presets::N0).secret_key(identity.into_secret_key());
        Self::dial(custom_relays(builder, relays), address)
    }

    /// Dial with a caller-configured endpoint. Use a blocking thread from async code.
    pub fn dial(builder: Builder, address: EndpointAddr) -> Result<Self> {
        IrohEndpoint::bind(builder)?.dial(address)
    }

    /// Open one bidirectional stream for callers that carry raw frames.
    pub async fn open_bi(&self) -> Result<(SendStream, RecvStream)> {
        self.connection
            .open_bi()
            .await
            .map_err(|error| connect_error("open iroh stream", error))
    }

    /// Why the peer closed this connection, once it has.
    pub fn close_reason(&self) -> Option<String> {
        self.connection
            .close_reason()
            .map(|error| error.to_string())
    }
}

/// Connect up to the dial timeout. A relay authentication denial is kept for
/// the error message if the connection fails, but a direct path may still
/// succeed without the relay.
async fn connect_peer(endpoint: &Endpoint, address: EndpointAddr) -> Result<Connection> {
    let connect = tokio::time::timeout(DIAL_TIMEOUT, endpoint.connect(address, IROH_HARNESS_ALPN));
    tokio::pin!(connect);
    let mut denial = None;
    loop {
        tokio::select! {
            result = &mut connect => {
                let denial = denial.or_else(|| relay_denial(endpoint));
                return match result {
                    Ok(Ok(connection)) => Ok(connection),
                    Ok(Err(error)) => Err(match denial {
                        Some(denial) => connect_error("connect to iroh peer", format!("{error}; {denial}")),
                        None => connect_error("connect to iroh peer", error),
                    }),
                    Err(_) => Err(connect_error(
                        "connect to iroh peer",
                        match denial {
                            Some(denial) => format!(
                                "timed out after {}s; {denial}",
                                DIAL_TIMEOUT.as_secs()
                            ),
                            None => format!("timed out after {}s", DIAL_TIMEOUT.as_secs()),
                        },
                    )),
                };
            }
            () = tokio::time::sleep(Duration::from_millis(100)) => {
                if denial.is_none() {
                    denial = relay_denial(endpoint);
                }
            }
        }
    }
}

fn relay_denial(endpoint: &Endpoint) -> Option<String> {
    endpoint
        .home_relay_status()
        .get()
        .into_iter()
        .find_map(|status| {
            status.auth_denied_reason().map(|reason| {
                format!(
                    "relay {} refused this endpoint's authentication ({reason})",
                    status.url()
                )
            })
        })
}

/// Apply caller-supplied relays to the N0 preset. An empty list leaves the
/// preset's relay mode untouched.
fn custom_relays(builder: Builder, relays: impl IntoIterator<Item = RelayUrl>) -> Builder {
    let relays: Vec<RelayUrl> = relays.into_iter().collect();
    if relays.is_empty() {
        builder
    } else {
        builder.relay_mode(RelayMode::custom(relays))
    }
}

/// A single bidirectional stream on an [`IrohConnection`].
pub struct IrohTransport {
    send: SendStream,
    recv: IrohReader,
}

impl IrohTransport {
    /// Open a stream. Use a blocking thread from async code.
    pub fn open(connection: IrohConnection) -> Result<Self> {
        on_runtime("open iroh stream", async move {
            let (send, recv) = connection
                .connection
                .open_bi()
                .await
                .map_err(|error| connect_error("open iroh stream", error))?;
            let cancel = CancellationToken::new();
            Ok(Self {
                send,
                recv: IrohReader {
                    cancelled: Box::pin(cancel.clone().cancelled_owned()),
                    cancel,
                    stream: recv,
                    _connection: connection,
                },
            })
        })
    }
}

struct IrohReader {
    cancel: CancellationToken,
    cancelled: Pin<Box<WaitForCancellationFutureOwned>>,
    stream: RecvStream,
    _connection: IrohConnection,
}

impl AsyncRead for IrohReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.cancelled.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Ok(()));
        }
        AsyncRead::poll_read(Pin::new(&mut self.stream), cx, bytes)
    }
}

impl Transport for IrohTransport {
    fn shutdown_handle(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let cancel = self.recv.cancel.clone();
        Some(Arc::new(move || cancel.cancel()))
    }

    fn split(self: Box<Self>) -> Result<(Box<dyn BufRead + Send>, Box<dyn Write + Send>)> {
        let handle = runtime()?.handle();
        Ok((
            Box::new(BufReader::new(SyncIoBridge::new_with_handle(
                self.recv,
                handle.clone(),
            ))),
            Box::new(SyncIoBridge::new_with_handle(self.send, handle.clone())),
        ))
    }
}

impl JcodeClient {
    /// Connect to a `jcode serve` peer by ticket or endpoint ID, without an
    /// external process or a local runtime. Use a blocking thread from async code.
    pub fn connect_iroh(target: &str, options: ConnectOptions) -> Result<Self> {
        Self::connect_iroh_with_relays(target, options, [])
    }

    /// Like [`Self::connect_iroh`], with the given relay URLs replacing
    /// iroh's public relays. An empty list keeps the default public relays.
    pub fn connect_iroh_with_relays(
        target: &str,
        mut options: ConnectOptions,
        relays: impl IntoIterator<Item = RelayUrl>,
    ) -> Result<Self> {
        options.socket_path = Some(std::path::PathBuf::new());
        options.ensure_runtime = false;
        let transport = IrohTransport::open(IrohConnection::connect_with_relays(target, relays)?)?;
        Self::connect_with(Box::new(transport), options)
    }
}
