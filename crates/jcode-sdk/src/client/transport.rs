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

#[cfg(unix)]
pub(super) fn verified_owner(
    peer: Option<u32>,
    bridge: Option<&crate::api::ServingIdentity>,
    capabilities: &[String],
) -> Option<(u32, u64)> {
    use jcode_harness_api::desktop_control::LOCAL_SESSION_DAEMON_PREFIX;
    use std::num::{NonZeroU32, NonZeroU64};

    let bridge = bridge?;
    if bridge.pid != peer?
        || jcode_build_support::runtime_generation::validate_serving_identity(bridge).is_err()
    {
        return None;
    }
    let mut claims = capabilities
        .iter()
        .filter_map(|cap| cap.strip_prefix(LOCAL_SESSION_DAEMON_PREFIX));
    let value = claims.next()?;
    let (pid, generation) = value.split_once(':')?;
    let (Ok(pid), Ok(generation)) = (pid.parse::<NonZeroU32>(), generation.parse::<NonZeroU64>())
    else {
        return None;
    };
    (claims.next().is_none() && format!("{pid}:{generation}") == value)
        .then_some((pid.get(), generation.get()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn local_session_daemon_requires_one_claim_and_a_verified_bridge() {
        let bridge = crate::api::ServingIdentity {
            pid: 19,
            generation: 2,
            binary_path: "/test/bridge".into(),
            git_hash: "abc123".into(),
            version_label: None,
            reload_id: None,
        };
        let caps = ["local_session_daemon_v1=42:7".to_string()];
        assert_eq!(
            verified_owner(Some(19), Some(&bridge), &caps),
            Some((42, 7))
        );
        assert!(verified_owner(None, Some(&bridge), &caps).is_none());
        assert!(verified_owner(Some(42), Some(&bridge), &caps).is_none());
        assert!(verified_owner(Some(19), None, &caps).is_none());
        let invalid = crate::api::ServingIdentity {
            generation: 0,
            ..bridge.clone()
        };
        assert!(verified_owner(Some(19), Some(&invalid), &caps).is_none());
        assert!(verified_owner(Some(19), Some(&bridge), &[]).is_none());
        let dup = [caps[0].clone(), caps[0].clone()];
        assert!(verified_owner(Some(19), Some(&bridge), &dup).is_none());
        for value in [
            "0:7",
            "42:0",
            "42",
            "42:7:9",
            "+42:7",
            "1: 7",
            "4294967296:1",
            "1:18446744073709551616",
            "42:07",
        ] {
            let malformed = [format!("local_session_daemon_v1={value}")];
            assert!(verified_owner(Some(19), Some(&bridge), &malformed).is_none());
        }
    }
}
