//! The narrow Harness surface a federation peer gets. Every frame is checked
//! here first. A refused request never reaches the bridge, and a reply leaves
//! only when it answers a request that was let through.

use super::REMOTE_CLIENT;
use crate::{read_frame_bytes, run_bridge_stream, write_json_line};
use anyhow::{Context, Result};
use jcode_harness_api::{ApiEvent, ErrorCode, ServerFrame};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::Arc,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::watch,
};

/// The session IDs a federation peer may list, read on every request.
pub type PublishedSessions = watch::Receiver<Arc<BTreeSet<String>>>;

pub(super) async fn run<R, W>(
    mut peer: BufReader<R>,
    mut peer_out: W,
    legacy_socket: PathBuf,
    published: PublishedSessions,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // The bridge runs as its own task so a full pipe in one direction never
    // stops this loop from draining the other.
    let (gate_end, bridge_end) = tokio::io::duplex(64 * 1024);
    let (bridge_read, bridge_write) = tokio::io::split(bridge_end);
    let mut bridge = AbortOnDrop(tokio::spawn(run_bridge_stream(
        bridge_read,
        bridge_write,
        legacy_socket,
    )));
    let (from_bridge, mut to_bridge) = tokio::io::split(gate_end);
    let mut from_bridge = BufReader::new(from_bridge);
    let mut gate = Gate::new(published);
    let (mut inbound, mut outbound) = (Vec::new(), Vec::new());
    let mut peer_open = true;
    loop {
        tokio::select! {
            read = read_frame_bytes(&mut peer, &mut inbound), if peer_open => {
                if read? == 0 {
                    peer_open = false;
                    to_bridge.shutdown().await?;
                    continue;
                }
                match gate.admit(&std::mem::take(&mut inbound)) {
                    Verdict::Forward(line) => to_bridge.write_all(&line).await?,
                    Verdict::Answer(frame) => write_json_line(&mut peer_out, &frame).await?,
                }
            }
            read = read_frame_bytes(&mut from_bridge, &mut outbound) => {
                if read? == 0 {
                    break;
                }
                if let Some(line) = gate.release(&std::mem::take(&mut outbound)) {
                    peer_out.write_all(&line).await?;
                    peer_out.flush().await?;
                }
            }
        }
    }
    drop(to_bridge);
    (&mut bridge.0).await.context("Harness bridge task")?
}

struct AbortOnDrop(tokio::task::JoinHandle<Result<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug)]
enum Verdict {
    /// Pass this exact line to the bridge.
    Forward(Vec<u8>),
    /// Answer the peer directly. Nothing reaches the bridge.
    Answer(ServerFrame),
}

/// What a forwarded request's reply may carry back.
#[derive(Debug)]
enum Expect {
    Reply,
    Sessions { limit: Option<usize> },
}

struct Gate {
    published: PublishedSessions,
    expected: HashMap<u64, Expect>,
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
            return Verdict::Answer(ServerFrame::event(ApiEvent::Error {
                code: ErrorCode::InvalidRequest,
                message: "each frame must be a JSON request object".into(),
            }));
        };
        let id = request.get("id").and_then(Value::as_u64).unwrap_or(0);
        let expect = match request.get("req").and_then(Value::as_str) {
            Some("hello") => {
                request.insert("client".into(), REMOTE_CLIENT.into());
                Expect::Reply
            }
            Some("ping") => Expect::Reply,
            Some("list_sessions") if self.published.borrow().is_empty() => {
                let empty = ApiEvent::Sessions {
                    sessions: Vec::new(),
                    workers: HashMap::new(),
                };
                return Verdict::Answer(ServerFrame::reply(id, empty));
            }
            Some("list_sessions") => {
                // The bridge pages before this gate filters, so ask for all
                // sessions and apply the peer's limit to the published ones.
                let limit = request.remove("limit").and_then(|limit| limit.as_u64());
                Expect::Sessions {
                    limit: limit.map(|limit| usize::try_from(limit).unwrap_or(usize::MAX)),
                }
            }
            other => {
                return Verdict::Answer(ServerFrame::reply(
                    id,
                    ApiEvent::Error {
                        code: ErrorCode::PermissionDenied,
                        message: format!(
                            "a daemon peer may send only hello, ping and list_sessions, not {}",
                            other.unwrap_or("a request without `req`")
                        ),
                    },
                ));
            }
        };
        self.expected.insert(id, expect);
        let mut line = Value::Object(request).to_string().into_bytes();
        line.push(b'\n');
        Verdict::Forward(line)
    }

    fn release(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        let mut reply: Map<String, Value> = serde_json::from_slice(frame).ok()?;
        let id = reply.get("reply_to")?.as_u64()?;
        if let Expect::Sessions { limit } = self.expected.remove(&id)?
            && reply.get("ev").and_then(Value::as_str) == Some("sessions")
        {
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
        sessions.truncate(limit.unwrap_or(usize::MAX));
    }
    if let Some(Value::Object(workers)) = reply.get_mut("workers") {
        workers.retain(|id, _| is_published(Some(id)));
    }
}

#[cfg(test)]
#[path = "inspect_tests.rs"]
mod tests;
