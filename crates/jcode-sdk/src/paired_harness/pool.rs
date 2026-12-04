use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use super::{
    CONNECT_DEADLINE, Error, ErrorKind, LocalStream, Result, Socket, Transport, dial_transport,
    endpoint, mux, transport_pair,
};

pub(super) type Multiplex = mpsc::Sender<LocalStream>;

#[derive(Default)]
enum Connection {
    #[default]
    Disconnected,
    Mux(Multiplex),
    LegacyUntil(Instant),
}

impl Connection {
    fn current(&self) -> bool {
        match self {
            Self::Disconnected => false,
            Self::Mux(sender) => !sender.is_closed(),
            Self::LegacyUntil(until) => Instant::now() < *until,
        }
    }
}

// Include the credential, not just the address: sharing across two tokens
// could send requests with another device's authority. Never log the key.
type Key = (String, String);
type Gate = Arc<Mutex<Connection>>;
static CONNECTIONS: OnceLock<Mutex<HashMap<Key, Gate>>> = OnceLock::new();

pub(super) fn connect(base: &str, token: &str) -> Result<Box<dyn Transport>> {
    let key = (
        endpoint(base, "/")?.origin().ascii_serialization(),
        token.to_owned(),
    );
    let gate = {
        let mut connections = CONNECTIONS.get_or_init(Mutex::default).lock().unwrap();
        connections.retain(|_, gate| Arc::strong_count(gate) > 1 || gate.lock().unwrap().current());
        Arc::clone(connections.entry(key).or_default())
    };
    // Only the first connector for these credentials dials. Other destinations
    // do not hold this lock, and the Harness hello runs after it is released.
    let mut connection = gate.lock().unwrap();
    match &*connection {
        Connection::Mux(opens) if !opens.is_closed() => {
            let (transport, peer) = transport_pair()?;
            match opens.try_send(peer) {
                Ok(()) => return Ok(transport),
                Err(mpsc::error::TrySendError::Closed(_)) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    return Err(Error::new(
                        ErrorKind::Transport,
                        "Too many Harness channels opening",
                    ));
                }
            }
        }
        Connection::LegacyUntil(until) if Instant::now() < *until => {
            drop(connection);
            return dial_transport(base, token, CONNECT_DEADLINE, false)
                .map(|(transport, _)| transport);
        }
        _ => {}
    }
    let (transport, launches) = dial_transport(base, token, CONNECT_DEADLINE, true)?;
    *connection = launches.map_or_else(
        || Connection::LegacyUntil(Instant::now() + Duration::from_secs(5)),
        Connection::Mux,
    );
    Ok(transport)
}

pub(super) async fn run(ws: Socket, mut peers: mpsc::Receiver<LocalStream>) {
    let (open, streams) = mpsc::channel(1);
    let forward = async {
        while let Some(peer) = peers.recv().await {
            #[cfg(unix)]
            let stream = tokio::net::UnixStream::from_std(peer);
            #[cfg(not(unix))]
            let stream = tokio::net::TcpStream::from_std(peer);
            if let Ok(stream) = stream
                && open.send(stream).await.is_err()
            {
                break;
            }
        }
    };
    tokio::select! { _ = mux::client(ws, streams) => {}, _ = forward => {} }
}
