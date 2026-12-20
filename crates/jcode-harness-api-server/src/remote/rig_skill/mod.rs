//! `rig_skill_install_v1`: an Iroh owner-device peer installs one OpenRig
//! skill projection into a root this daemon granted to that peer, seat and
//! generation. The peer identity comes from the authenticated transport, never
//! from the request, and the grants are read again for every install.
//!
//! The gate sits between the peer and an ordinary bridge. It answers
//! `install_rig_skill` itself, adds the capability to `hello_ok`, and passes
//! every other frame through unchanged.

use super::AbortOnDrop;
use crate::{read_frame_bytes, run_bridge_stream};
use anyhow::{Context, Result};
use jcode_harness_api::{
    API_VERSION_MAJOR, ApiEvent, ErrorCode, RIG_SKILL_INSTALL_CAPABILITY, ServerFrame,
};
use serde_json::{Map, Value};
use std::{path::PathBuf, sync::Arc};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::mpsc,
};

#[cfg(unix)]
mod install;
mod projection;
#[cfg(all(test, unix))]
mod tests;

const INSTALL_REQUEST: &str = "install_rig_skill";
const INSTALLED_EVENT: &str = "rig_skill_installed";

/// One entry of the daemon's grant list: this peer may install skills for
/// this seat and generation into exactly this root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RigSkillGrant {
    peer: String,
    seat: String,
    generation: String,
    root: PathBuf,
}

impl RigSkillGrant {
    /// `peer` must be in the same canonical form the transport reports.
    pub fn new(peer: String, seat: String, generation: String, root: PathBuf) -> Self {
        Self {
            peer,
            seat,
            generation,
            root,
        }
    }
}

/// Reads the whole grant list. An error refuses every install.
pub type RigSkillGrantSource = Box<dyn Fn() -> Result<Vec<RigSkillGrant>> + Send + Sync>;

/// Skill installs for one authenticated peer.
pub struct RigSkillAccess {
    peer: String,
    grants: RigSkillGrantSource,
}

impl RigSkillAccess {
    /// `peer` is the transport-authenticated identity of the connection.
    pub fn new(peer: String, grants: RigSkillGrantSource) -> Self {
        Self { peer, grants }
    }
}

/// Why an install did not happen. Nothing was written in any case.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    Denied(String),
    Invalid(String),
    /// Something is already at the destination and is not this install.
    Conflict(String),
    Internal(String),
}

impl Refusal {
    fn into_event(self) -> ApiEvent {
        let (code, message) = match self {
            Self::Denied(message) => (ErrorCode::PermissionDenied, message),
            Self::Invalid(message) => (ErrorCode::InvalidRequest, message),
            Self::Conflict(message) => (ErrorCode::InvalidRequest, format!("conflict: {message}")),
            Self::Internal(message) => (ErrorCode::Internal, message),
        };
        ApiEvent::Error { code, message }
    }
}

pub(super) async fn run<R, W>(
    hello: Vec<u8>,
    peer: BufReader<R>,
    peer_out: W,
    legacy_socket: PathBuf,
    access: RigSkillAccess,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (gate_end, bridge_end) = tokio::io::duplex(64 * 1024);
    let (bridge_read, bridge_write) = tokio::io::split(bridge_end);
    let mut bridge = AbortOnDrop(tokio::spawn(run_bridge_stream(
        bridge_read,
        bridge_write,
        legacy_socket,
    )));
    relay(hello, peer, peer_out, gate_end, Arc::new(access)).await?;
    (&mut bridge.0).await.context("Harness bridge task")?
}

/// Move frames both ways until the bridge closes. Installs run while the
/// output side keeps draining the bridge, as in the inspect gate.
async fn relay<R, W, B>(
    hello: Vec<u8>,
    mut peer: BufReader<R>,
    mut peer_out: W,
    bridge: B,
    access: Arc<RigSkillAccess>,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite,
{
    let (from_bridge, mut to_bridge) = tokio::io::split(bridge);
    let mut from_bridge = BufReader::new(from_bridge);
    let (answers, mut direct_answers) = mpsc::channel::<Vec<u8>>(4);
    let forward = async {
        to_bridge.write_all(&hello).await?;
        let mut frame = Vec::new();
        while read_frame_bytes(&mut peer, &mut frame).await? != 0 {
            if let Some(request) = install_request(&frame) {
                let access = Arc::clone(&access);
                let answer = tokio::task::spawn_blocking(move || answer(&access, request))
                    .await
                    .context("rig skill install task")?;
                if answers.send(answer).await.is_err() {
                    break;
                }
            } else {
                to_bridge.write_all(&frame).await?;
            }
            frame.clear();
        }
        to_bridge.shutdown().await?;
        anyhow::Ok(())
    };
    tokio::pin!(forward);
    let mut forwarding = true;
    let mut hello_answered = false;
    let mut frame = Vec::new();
    loop {
        tokio::select! {
            ended = &mut forward, if forwarding => {
                ended?;
                forwarding = false;
            }
            Some(answer) = direct_answers.recv() => {
                peer_out.write_all(&answer).await?;
                peer_out.flush().await?;
            }
            read = read_frame_bytes(&mut from_bridge, &mut frame) => {
                if read? == 0 {
                    break;
                }
                if !hello_answered {
                    hello_answered = advertise(&mut frame);
                }
                peer_out.write_all(&frame).await?;
                peer_out.flush().await?;
                frame.clear();
            }
        }
    }
    while let Ok(answer) = direct_answers.try_recv() {
        peer_out.write_all(&answer).await?;
    }
    peer_out.flush().await?;
    Ok(())
}

/// Add the capability to a `hello_ok` frame and report whether it was one.
/// Any other frame is left as is.
fn advertise(frame: &mut Vec<u8>) -> bool {
    let Ok(mut reply) = serde_json::from_slice::<Map<String, Value>>(frame) else {
        return false;
    };
    if reply.get("ev").and_then(Value::as_str) != Some("hello_ok") {
        return false;
    }
    if let Some(Value::Array(capabilities)) = reply.get_mut("capabilities") {
        capabilities.push(RIG_SKILL_INSTALL_CAPABILITY.into());
        *frame = Value::Object(reply).to_string().into_bytes();
        frame.push(b'\n');
    }
    true
}

/// The parsed frame if it is an install request. Only frames that mention
/// the request name are parsed, so other traffic costs one byte scan.
fn install_request(frame: &[u8]) -> Option<Value> {
    let needle = INSTALL_REQUEST.as_bytes();
    if !frame.windows(needle.len()).any(|window| window == needle) {
        return None;
    }
    let request: Value = serde_json::from_slice(frame).ok()?;
    (request.get("req").and_then(Value::as_str) == Some(INSTALL_REQUEST)).then_some(request)
}

/// The reply line for one install request.
fn answer(access: &RigSkillAccess, request: Value) -> Vec<u8> {
    let id = request.get("id").and_then(Value::as_u64).unwrap_or(0);
    let reply = match install(access, request) {
        Ok(receipt) => {
            let mut reply = serde_json::to_value(receipt).expect("a receipt always serializes");
            reply["v"] = API_VERSION_MAJOR.into();
            reply["reply_to"] = id.into();
            reply["ev"] = INSTALLED_EVENT.into();
            reply
        }
        Err(refusal) => serde_json::to_value(ServerFrame::reply(id, refusal.into_event()))
            .expect("an error frame always serializes"),
    };
    let mut line = reply.to_string().into_bytes();
    line.push(b'\n');
    line
}

fn install(access: &RigSkillAccess, request: Value) -> Result<projection::Receipt, Refusal> {
    let request = projection::parse(request).map_err(Refusal::Invalid)?;
    let grants = (access.grants)()
        .map_err(|error| Refusal::Denied(format!("rig skill grants are unreadable: {error:#}")))?;
    authorize(&grants, &access.peer, &request)?;
    #[cfg(unix)]
    return install::install(&request);
    #[cfg(not(unix))]
    Err(Refusal::Internal(
        "rig skill install is not supported on this platform".into(),
    ))
}

/// The exact grant must exist, and no other peer or seat may hold a root
/// that contains or lies inside this one.
fn authorize(
    grants: &[RigSkillGrant],
    peer: &str,
    request: &projection::InstallRequest,
) -> Result<(), Refusal> {
    let receipt = &request.receipt;
    let root = &request.working_dir;
    let granted = grants.iter().any(|grant| {
        grant.peer == peer
            && grant.seat == receipt.seat
            && grant.generation == receipt.generation
            && grant.root == *root
    });
    if !granted {
        return Err(Refusal::Denied(
            "no rig skill grant matches this peer, seat, generation and working_dir".into(),
        ));
    }
    let shared = grants.iter().any(|grant| {
        (grant.peer != peer || grant.seat != receipt.seat)
            && (grant.root.starts_with(root) || root.starts_with(&grant.root))
    });
    if shared {
        return Err(Refusal::Denied(
            "working_dir overlaps a root granted to another peer or seat".into(),
        ));
    }
    Ok(())
}
