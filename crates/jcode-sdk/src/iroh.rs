use std::{
    future::Future,
    io::{self, BufRead, BufReader, Write},
    pin::Pin,
    sync::{Arc, OnceLock},
    task::{Context, Poll},
    time::Duration,
};

use iroh::{
    Endpoint, EndpointAddr,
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
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    runtime()?.spawn(async move {
        let result = tokio::time::timeout(DIAL_TIMEOUT, work)
            .await
            .map_err(|error| connect_error(action, error))
            .and_then(|result| result);
        if let Err(error) = tx.send(result) {
            eprintln!("jcode SDK could not return the iroh result for {action}: {error}");
        }
    });
    rx.recv().map_err(|error| connect_error(action, error))?
}

/// A connection to an iroh peer. Open one bidirectional stream per API client.
#[derive(Clone)]
pub struct IrohConnection {
    connection: Connection,
    _endpoint: Endpoint,
}

impl IrohConnection {
    /// Dial a ticket or public endpoint ID using the identity in `JCODE_HOME`
    /// and iroh's default relay and address lookup. This is a blocking call.
    pub fn connect(target: &str) -> Result<Self> {
        let address = match target.parse::<iroh::EndpointId>() {
            Ok(id) => EndpointAddr::new(id),
            Err(_) => target
                .parse::<EndpointTicket>()
                .map(EndpointAddr::from)
                .map_err(|error| connect_error("expected an iroh ticket or endpoint ID", error))?,
        };
        let identity = IrohIdentity::load_or_create(&crate::user_jcode_home())
            .map_err(|error| connect_error("load iroh identity", format_args!("{error:#}")))?;
        Self::dial(
            Endpoint::builder(presets::N0).secret_key(identity.into_secret_key()),
            address,
        )
    }

    /// Dial with a caller-configured endpoint. Use a blocking thread from async code.
    pub fn dial(builder: Builder, address: EndpointAddr) -> Result<Self> {
        on_runtime("dial iroh peer", async move {
            let endpoint = builder
                .bind()
                .await
                .map_err(|error| connect_error("bind iroh client endpoint", error))?;
            let connection = endpoint
                .connect(address, IROH_HARNESS_ALPN)
                .await
                .map_err(|error| connect_error("connect to iroh peer", error))?;
            Ok(Self {
                connection,
                _endpoint: endpoint,
            })
        })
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
    pub fn connect_iroh(target: &str, mut options: ConnectOptions) -> Result<Self> {
        options.socket_path = Some(std::path::PathBuf::new());
        options.ensure_runtime = false;
        let transport = IrohTransport::open(IrohConnection::connect(target)?)?;
        Self::connect_with(Box::new(transport), options)
    }
}
