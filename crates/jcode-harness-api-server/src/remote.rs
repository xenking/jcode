//! The Harness API for an authenticated network peer.

use super::{read_frame, run_bridge_stream};
use anyhow::{Context, Result};
use serde_json::Value;
use std::{io::Cursor, path::PathBuf, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader};

/// The client name the daemon sees for every network peer, whatever the peer
/// claims, so a peer never becomes the local owner UI.
const REMOTE_CLIENT: &str = "jcode-harness-remote";

/// Serve a network client without forwarding a caller-supplied local UI role
/// to the daemon. The caller must authenticate the remote peer first.
pub async fn run_remote_bridge_stream<R, W>(
    read_half: R,
    write_half: W,
    legacy_socket: PathBuf,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), read_frame(&mut reader, &mut line))
        .await
        .context("API client hello timed out")??;
    let hello = Cursor::new(claim_remote_client(line));
    run_bridge_stream(hello.chain(reader), write_half, legacy_socket).await
}

/// Replace the `client` of a hello frame. Anything that is not a JSON object
/// passes unchanged, so the bridge reports the malformed hello itself.
fn claim_remote_client(line: String) -> Vec<u8> {
    let Ok(Value::Object(mut fields)) = serde_json::from_str(line.trim()) else {
        return line.into_bytes();
    };
    fields.insert("client".into(), REMOTE_CLIENT.into());
    let mut frame = Value::Object(fields).to_string();
    frame.push('\n');
    frame.into_bytes()
}
