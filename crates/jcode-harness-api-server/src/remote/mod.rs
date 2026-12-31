//! The Harness API for an authenticated network peer.

use super::{BridgeMode, read_frame, run_bridge_stream_in_mode, transcribe};
use anyhow::{Context, Result};
use serde_json::Value;
use std::{io::Cursor, path::PathBuf, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader};

mod inspect;
pub use inspect::PublishedSessions;
mod rig_skill;
pub use rig_skill::{RigSkillAccess, RigSkillGrant, RigSkillGrantSource};

/// The client name the daemon sees for every network peer, whatever the peer
/// claims, so a peer never becomes the local owner UI.
const REMOTE_CLIENT: &str = "jcode-harness-remote";

/// What an authenticated network peer may do. Neither kind is the local owner UI.
pub enum RemoteAccess {
    /// The owner's own device: the full Harness API as a remote client,
    /// plus skill installs into granted roots when `rig_skills` is set.
    Full { rig_skills: Option<RigSkillAccess> },
    /// Another daemon: `hello`, `ping`, and `list_sessions` limited to the
    /// published sessions. Every other request gets `permission_denied`.
    Inspect(PublishedSessions),
}

/// Serve a network client without forwarding a caller-supplied local UI role
/// to the daemon. The caller must authenticate the remote peer first.
pub async fn run_remote_bridge_stream<R, W>(
    read_half: R,
    write_half: W,
    legacy_socket: PathBuf,
    access: RemoteAccess,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let reader = BufReader::new(read_half);
    match access {
        RemoteAccess::Full { rig_skills } => {
            run_full(reader, write_half, legacy_socket, rig_skills).await
        }
        RemoteAccess::Inspect(published) => {
            inspect::run(reader, write_half, legacy_socket, published).await
        }
    }
}

async fn run_full<R, W>(
    mut reader: BufReader<R>,
    write_half: W,
    legacy_socket: PathBuf,
    rig_skills: Option<RigSkillAccess>,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), read_frame(&mut reader, &mut line))
        .await
        .context("API client hello timed out")??;
    let hello = claim_remote_client(line);
    match rig_skills {
        Some(access) => rig_skill::run(hello, reader, write_half, legacy_socket, access).await,
        None => run_owner_stream(Cursor::new(hello).chain(reader), write_half, legacy_socket).await,
    }
}

async fn run_owner_stream<R, W>(read: R, write: W, socket: PathBuf) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    run_bridge_stream_in_mode(
        read,
        write,
        socket,
        None,
        transcribe::installed(),
        BridgeMode::OwnerDevice,
    )
    .await
}

/// Stops a spawned bridge when the gate in front of it returns early.
struct AbortOnDrop(tokio::task::JoinHandle<Result<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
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
