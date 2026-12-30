//! The narrow Harness surface a federation peer gets. Every frame is checked
//! here first. A refused request never reaches the bridge, and a reply leaves
//! only when it answers a request that was let through.

use super::{AbortOnDrop, REMOTE_CLIENT};
use crate::{read_frame_bytes, run_bridge_stream, write_json_line};
use anyhow::{Context, Result};
use jcode_harness_api::{
    ApiEvent, ErrorCode, SESSION_FILE_REPLACE, SESSION_GIT_HEAD, SESSION_GIT_INDEX,
    SESSION_GIT_VIEW, ServerFrame,
};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeSet, HashMap, hash_map::Entry},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, watch},
};

/// The session IDs a federation peer may list, read on every request.
pub type PublishedSessions = watch::Receiver<Arc<BTreeSet<String>>>;

pub(super) async fn run<R, W>(
    peer: BufReader<R>,
    peer_out: W,
    legacy_socket: PathBuf,
    published: PublishedSessions,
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
    relay(peer, peer_out, gate_end, published).await?;
    (&mut bridge.0).await.context("Harness bridge task")?
}

/// Move frames both ways through the gate until the bridge closes its end.
///
/// The bridge writes each reply in full before it reads the next request. So
/// requests are forwarded by a future of their own, and a forward that waits
/// on the bridge never stops this loop from draining the reply the bridge is
/// waiting to finish.
async fn relay<R, W, B>(
    mut peer: BufReader<R>,
    mut peer_out: W,
    bridge: B,
    published: PublishedSessions,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite,
{
    let (from_bridge, mut to_bridge) = tokio::io::split(bridge);
    let mut from_bridge = BufReader::new(from_bridge);
    let gate = Mutex::new(Gate::new(published));
    let (answers, mut direct_answers) = mpsc::channel(16);
    let forward = async {
        let mut frame = Vec::new();
        while read_frame_bytes(&mut peer, &mut frame).await? != 0 {
            let verdict = lock(&gate).admit(&frame);
            frame.clear();
            match verdict {
                Verdict::Forward(line) => to_bridge.write_all(&line).await?,
                Verdict::Answer(answer) => {
                    if answers.send(answer).await.is_err() {
                        break;
                    }
                }
            }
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
                write_json_line(&mut peer_out, &answer).await?;
            }
            read = read_frame_bytes(&mut from_bridge, &mut frame) => {
                if read? == 0 {
                    break;
                }
                let line = lock(&gate).release(&frame);
                frame.clear();
                if let Some(line) = line {
                    peer_out.write_all(&line).await?;
                    peer_out.flush().await?;
                }
            }
        }
    }
    // The bridge can close before a refusal queued just ahead of it is sent.
    while let Ok(answer) = direct_answers.try_recv() {
        write_json_line(&mut peer_out, &answer).await?;
    }
    Ok(())
}

fn lock(gate: &Mutex<Gate>) -> MutexGuard<'_, Gate> {
    gate.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug)]
enum Verdict {
    /// Pass this exact line to the bridge.
    Forward(Vec<u8>),
    /// Answer the peer directly. Nothing reaches the bridge.
    Answer(Box<ServerFrame>),
}

struct Gate {
    published: PublishedSessions,
    /// Requests the bridge has not answered yet, each with the page limit to
    /// apply if its reply is a session list.
    expected: HashMap<u64, Option<usize>>,
}

impl Gate {
    fn new(published: PublishedSessions) -> Self {
        Self {
            published,
            expected: HashMap::new(),
        }
    }

    fn admit(&mut self, frame: &[u8]) -> Verdict {
        let Ok(Value::Object(mut request)) = serde_json::from_slice(frame) else {
            return Verdict::Answer(Box::new(ServerFrame::event(ApiEvent::Error {
                code: ErrorCode::InvalidRequest,
                message: "each frame must be a JSON request object".into(),
            })));
        };
        let id = request.get("id").and_then(Value::as_u64).unwrap_or(0);
        let limit = match request.get("req").and_then(Value::as_str) {
            Some("hello") => {
                request.insert("client".into(), REMOTE_CLIENT.into());
                None
            }
            Some("ping") => None,
            Some("list_sessions") if self.published.borrow().is_empty() => {
                let empty = ApiEvent::Sessions {
                    sessions: Vec::new(),
                    workers: HashMap::new(),
                };
                return Verdict::Answer(Box::new(ServerFrame::reply(id, empty)));
            }
            Some("list_sessions") => {
                let limit = request.remove("limit").and_then(|limit| limit.as_u64());
                limit.map(|limit| usize::try_from(limit).unwrap_or(usize::MAX))
            }
            other => {
                let refusal = ApiEvent::Error {
                    code: ErrorCode::PermissionDenied,
                    message: format!(
                        "a daemon peer may send only hello, ping and list_sessions, not {}",
                        other.unwrap_or("a request without `req`")
                    ),
                };
                return Verdict::Answer(Box::new(ServerFrame::reply(id, refusal)));
            }
        };
        // One reply per ID leaves the gate, so a second request under an ID
        // still in flight could never be told apart from the first.
        match self.expected.entry(id) {
            Entry::Vacant(slot) => slot.insert(limit),
            Entry::Occupied(_) => {
                let refusal = ApiEvent::Error {
                    code: ErrorCode::InvalidRequest,
                    message: format!("request id {id} is still waiting for its reply"),
                };
                return Verdict::Answer(Box::new(ServerFrame::reply(id, refusal)));
            }
        };
        let mut line = Value::Object(request).to_string().into_bytes();
        line.push(b'\n');
        Verdict::Forward(line)
    }

    fn release(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        let Ok(mut reply) = serde_json::from_slice::<Map<String, Value>>(frame) else {
            return None;
        };
        let id = reply.get("reply_to")?.as_u64()?;
        let limit = self.expected.remove(&id)?;
        if let Some(Value::Array(caps)) = reply.get_mut("capabilities") {
            caps.retain(|cap| {
                !matches!(
                    cap.as_str(),
                    Some(
                        SESSION_GIT_HEAD
                            | SESSION_GIT_INDEX
                            | SESSION_GIT_VIEW
                            | SESSION_FILE_REPLACE
                            | jcode_harness_api::RESOLVE_SESSIONS_CAPABILITY
                            | jcode_harness_api::DESKTOP_STATE_CAPABILITY
                            | jcode_session_types::desktop_state::DESKTOP_SPLITS_CAPABILITY
                            | jcode_session_types::desktop_state::DESKTOP_ACTIVITY_CAPABILITY
                    )
                )
            });
        }
        if reply.get("ev").and_then(Value::as_str) == Some("sessions") {
            let published = Arc::clone(&self.published.borrow());
            keep_published(&mut reply, &published, limit);
        }
        let mut line = Value::Object(reply).to_string().into_bytes();
        line.push(b'\n');
        Some(line)
    }
}

fn keep_published(
    reply: &mut Map<String, Value>,
    published: &BTreeSet<String>,
    limit: Option<usize>,
) {
    let is_published = |id: Option<&str>| id.is_some_and(|id| published.contains(id));
    if let Some(Value::Array(sessions)) = reply.get_mut("sessions") {
        sessions.retain(|session| is_published(session["session_id"].as_str()));
        if let Some(limit) = limit {
            sessions.sort_by_key(|session| std::cmp::Reverse(session["updated_at_ms"].as_i64()));
            sessions.truncate(limit);
        }
    }
    if let Some(Value::Object(workers)) = reply.get_mut("workers") {
        workers.retain(|id, _| is_published(Some(id)));
    }
}

#[cfg(test)]
#[path = "inspect_tests.rs"]
mod tests;
