use super::{BridgeOrigin, run_bridge_stream_with_cleanup, transcribe};
use anyhow::Result;
use std::path::PathBuf;

/// Serve a network client without forwarding a caller-supplied local UI role
/// to the daemon. The caller must authenticate the remote peer first.
pub async fn run_remote_bridge_stream<R, W>(
    read_half: R,
    write_half: W,
    legacy_socket: PathBuf,
) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    run_bridge_stream_with_cleanup(
        read_half,
        write_half,
        legacy_socket,
        None,
        transcribe::installed(),
        false,
        BridgeOrigin::Remote,
    )
    .await
}
