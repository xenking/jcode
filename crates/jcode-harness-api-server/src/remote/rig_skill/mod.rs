//! OpenRig mutations for Iroh owner devices. The gate uses the authenticated
//! transport identity, answers mutations itself against current daemon grants,
//! and passes ordinary harness traffic through to the bridge.

use super::{AbortOnDrop, run_owner_stream};
use crate::read_frame_bytes;
use anyhow::{Context, Result};
use jcode_harness_api::{
    API_VERSION_MAJOR, ApiEvent, ErrorCode, RIG_AGENTS_MERGE_CAPABILITY,
    RIG_SKILL_INSTALL_CAPABILITY, RIG_SKILLS_PRUNE_CAPABILITY, ServerFrame,
};
use serde_json::{Map, Value};
use std::{path::PathBuf, sync::Arc};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
};

mod grants;
pub use grants::{RigSkillAccess, RigSkillGrant, RigSkillGrantSource};
mod guidance;
#[cfg(unix)]
mod guidance_file;
#[cfg(all(test, unix))]
mod guidance_tests;
#[cfg(unix)]
mod install;
#[cfg(unix)]
mod managed;
#[cfg(unix)]
mod mutations;
mod projection;
#[cfg(all(test, unix))]
#[path = "install/r3_tests.rs"]
mod r3_tests;
#[cfg(unix)]
mod receipts;
#[cfg(unix)]
mod root;
mod scope;
#[cfg(all(test, unix))]
mod tests;

const INSTALL_REQUEST: &str = "install_rig_skill";
const INSTALLED_EVENT: &str = "rig_skill_installed";
const PRUNE_REQUEST: &str = "prune_rig_skills";
const PRUNED_EVENT: &str = "rig_skills_pruned";

/// Why a mutation could not be acknowledged.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    Denied(String),
    Invalid(String),
    /// Something is already at the destination and is not this install.
    Conflict(String),
    SkillConflict(String),
    OperationConflict,
    Internal(String),
}

impl Refusal {
    fn into_event(self) -> ApiEvent {
        let (code, message) = match self {
            Self::Denied(message) => (ErrorCode::PermissionDenied, message),
            Self::Invalid(message) => (ErrorCode::InvalidRequest, message),
            Self::Conflict(message) => (ErrorCode::InvalidRequest, format!("conflict: {message}")),
            Self::SkillConflict(message) => (ErrorCode::InvalidRequest, format!("skill_modified_conflict: {message}")),
            Self::OperationConflict => (ErrorCode::InvalidRequest, "operation_id_conflict: operation_id already completed with a different scope, kind or input".into()),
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
    let mut bridge = AbortOnDrop(tokio::spawn(run_owner_stream(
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
    let (hello_ready, hello_ok) = oneshot::channel();
    let mut hello_ready = Some(hello_ready);
    let forward = async {
        to_bridge.write_all(&hello).await?;
        if hello_ok.await.is_err() {
            return anyhow::Ok(());
        }
        let mut frame = Vec::new();
        while read_frame_bytes(&mut peer, &mut frame).await? != 0 {
            if let Some(request) = mutation_request(&frame) {
                let access = Arc::clone(&access);
                let answer = tokio::task::spawn_blocking(move || request.answer(&access))
                    .await
                    .context("OpenRig mutation task")??;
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
                let hello_answered = hello_ready.is_some() && advertise(&mut frame, &access).await?;
                peer_out.write_all(&frame).await?;
                peer_out.flush().await?;
                if hello_answered
                    && let Some(ready) = hello_ready.take()
                    && ready.send(()).is_err()
                {
                    break;
                }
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
async fn advertise(frame: &mut Vec<u8>, access: &Arc<RigSkillAccess>) -> Result<bool> {
    let Ok(mut reply) = serde_json::from_slice::<Map<String, Value>>(frame) else {
        return Ok(false);
    };
    if reply.get("ev").and_then(Value::as_str) != Some("hello_ok") {
        return Ok(false);
    }
    if let Some(Value::Array(capabilities)) = reply.get_mut("capabilities") {
        capabilities.push(RIG_SKILL_INSTALL_CAPABILITY.into());
        let access = Arc::clone(access);
        if cfg!(unix) {
            let (guidance, prune) =
                tokio::task::spawn_blocking(move || access.offered_mutations()).await?;
            if guidance {
                capabilities.push(RIG_AGENTS_MERGE_CAPABILITY.into());
            }
            if prune {
                capabilities.push(RIG_SKILLS_PRUNE_CAPABILITY.into());
            }
        }
        *frame = Value::Object(reply).to_string().into_bytes();
        frame.push(b'\n');
    }
    Ok(true)
}

enum DirectRequest {
    Skill(Value),
    Guidance { id: u64, bytes: Vec<u8> },
    Prune { id: u64, bytes: Vec<u8> },
}

impl DirectRequest {
    fn answer(self, access: &RigSkillAccess) -> Result<Vec<u8>> {
        match self {
            Self::Skill(request) => answer(access, request),
            Self::Guidance { id, bytes } => reply_line(id, guidance::EVENT, merge(access, &bytes)),
            Self::Prune { id, bytes } => reply_line(id, PRUNED_EVENT, prune(access, &bytes)),
        }
    }
}

fn mutation_request(frame: &[u8]) -> Option<DirectRequest> {
    if ![INSTALL_REQUEST, guidance::REQUEST, PRUNE_REQUEST]
        .iter()
        .any(|name| {
            frame
                .windows(name.len())
                .any(|window| window == name.as_bytes())
        })
    {
        return None;
    }
    let Ok(request) = serde_json::from_slice::<Value>(frame) else {
        // A substring match alone cannot identify a mutation. The bridge
        // handles malformed frames in the ordinary protocol error path.
        return None;
    };
    match request.get("req").and_then(Value::as_str)? {
        INSTALL_REQUEST => Some(DirectRequest::Skill(request)),
        guidance::REQUEST => Some(DirectRequest::Guidance {
            id: request.get("id").and_then(Value::as_u64).unwrap_or(0),
            bytes: frame.to_vec(),
        }),
        PRUNE_REQUEST => Some(DirectRequest::Prune {
            id: request.get("id").and_then(Value::as_u64).unwrap_or(0),
            bytes: frame.to_vec(),
        }),
        _ => None,
    }
}

/// The reply line for one install request.
fn answer(access: &RigSkillAccess, request: Value) -> Result<Vec<u8>> {
    let id = request.get("id").and_then(Value::as_u64).unwrap_or(0);
    reply_line(id, INSTALLED_EVENT, install(access, request))
}

fn reply_line(id: u64, event: &str, result: Result<Value, Refusal>) -> Result<Vec<u8>> {
    let receipt = result.and_then(|value| match value {
        Value::Object(fields) => Ok(fields),
        _ => Err(Refusal::Internal("invalid mutation receipt shape".into())),
    });
    let reply = match receipt {
        Ok(mut fields) => {
            fields.insert("v".into(), API_VERSION_MAJOR.into());
            fields.insert("reply_to".into(), id.into());
            fields.insert("ev".into(), event.into());
            Value::Object(fields)
        }
        Err(refusal) => serde_json::to_value(ServerFrame::reply(id, refusal.into_event()))
            .context("encode OpenRig mutation error")?,
    };
    let mut line = serde_json::to_vec(&reply).context("encode OpenRig mutation reply")?;
    line.push(b'\n');
    Ok(line)
}

#[cfg(unix)]
use mutations::{install, merge, prune};

#[cfg(not(unix))]
fn install(_: &RigSkillAccess, _: Value) -> Result<Value, Refusal> {
    Err(Refusal::Internal(
        "rig skill install is not supported on this platform".into(),
    ))
}

#[cfg(not(unix))]
fn merge(_: &RigSkillAccess, _: &[u8]) -> Result<Value, Refusal> {
    Err(Refusal::Internal(
        "guidance merge is not supported on this platform".into(),
    ))
}

#[cfg(not(unix))]
fn prune(_: &RigSkillAccess, _: &[u8]) -> Result<Value, Refusal> {
    Err(Refusal::Internal(
        "rig skill prune is not supported on this platform".into(),
    ))
}
