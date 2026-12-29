use crate::errors::{Error, ErrorKind, Result};
use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;

/// A duplex byte transport. Lets tests and future WebSockets plug in.
pub trait Transport: Send {
    /// Direct local API stream, never an SSH pipe, tunnel or gateway.
    #[cfg(unix)]
    fn local_socket(&self) -> Option<&std::os::unix::net::UnixStream> {
        None
    }

    /// A handle which interrupts both halves after `split`. Custom transports
    /// may omit this; native sockets provide it so Drop closes promptly.
    fn shutdown_handle(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        None
    }

    fn split(self: Box<Self>) -> Result<(Box<dyn BufRead + Send>, Box<dyn Write + Send>)>;
}

/// A Unix-domain socket transport, the default.
type PlatformUnixStream = jcode_transport::SyncStream;

pub struct UnixTransport(PlatformUnixStream);

impl UnixTransport {
    pub fn connect(path: &std::path::Path) -> Result<Self> {
        // A bare `No such file or directory` names the syscall and hides the
        // cause: the bridge is not running. Connecting is the first thing
        // anyone does with this SDK, so say what to do about it.
        let stream = PlatformUnixStream::connect(path).map_err(|cause| {
            Error::new(
                ErrorKind::ConnectFailed,
                match cause.kind() {
                    std::io::ErrorKind::NotFound => format!(
                        "harness not running (no socket at {}). Start `jcode-harness-api-bridge` \
                         or connect with ensure_runtime.",
                        path.display()
                    ),
                    std::io::ErrorKind::ConnectionRefused => format!(
                        "harness refused the connection at {}. It may be restarting or stopped.",
                        path.display()
                    ),
                    std::io::ErrorKind::PermissionDenied => format!(
                        "permission denied on {}. The socket belongs to another user.",
                        path.display()
                    ),
                    _ => format!("could not connect to {}: {cause}", path.display()),
                },
            )
        })?;
        Ok(Self(stream))
    }
}

impl Transport for UnixTransport {
    #[cfg(unix)]
    fn local_socket(&self) -> Option<&std::os::unix::net::UnixStream> {
        Some(&self.0)
    }

    fn shutdown_handle(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let stream = match self.0.try_clone() {
            Ok(stream) => stream,
            Err(error) => {
                eprintln!("jcode SDK could not acquire the shutdown handle: {error}");
                return None;
            }
        };
        Some(Arc::new(move || {
            if let Err(error) = stream.shutdown(std::net::Shutdown::Both)
                && error.kind() != std::io::ErrorKind::NotConnected
            {
                eprintln!("jcode SDK could not close the harness connection: {error}");
            }
        }))
    }

    fn split(self: Box<Self>) -> Result<(Box<dyn BufRead + Send>, Box<dyn Write + Send>)> {
        let writer = self
            .0
            .try_clone()
            .map_err(|e| Error::new(ErrorKind::Transport, e.to_string()))?;
        Ok((Box::new(BufReader::new(self.0)), Box::new(writer)))
    }
}
