//! Metadata for a server-validated representation. It has no source-reading API.
use super::{Digest, Sha256};
use crate::tool::ToolContext;
use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::sync::Mutex;

const TRACE_BYTES: usize = 16 * 1024;
const TRACE_RECORDS: usize = 96;
const FILE_BYTES: u64 = 64 * 1024 * 1024;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SelectionState {
    Applied,
    Passthrough,
    Fallback,
    Holdout,
    Unavailable,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Identity {
    pub connection_scope: String,
    pub session: String,
    pub row: String,
    pub tool_call: String,
    pub source_revision: String,
    pub representation: String,
    pub projection_version: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Volumes {
    pub units: String,
    pub method: String,
    pub original: Option<usize>,
    pub stock: Option<usize>,
    pub shown: usize,
    pub saved_vs_stock: Option<i64>,
    pub hypothetical_savings: Option<i64>,
}

/// Inclusive one-based line pairs. Byte offsets index UTF-8 bytes as [start,end).
/// Generated text has no entry. A missing map leaves identity unknown.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Range {
    pub original_lines: [usize; 2],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_bytes: Option<[usize; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shown_lines: Option<[usize; 2]>,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Decision {
    pub schema: String,
    pub identity: Identity,
    pub state: SelectionState,
    pub phase: String,
    pub requested: String,
    pub effective: String,
    pub fallback_reason: Option<String>,
    pub fallback_applied: bool,
    pub volumes: Volumes,
    pub candidates: usize,
    pub omitted: Option<usize>,
    pub incomplete_source: bool,
    pub map_truncated: bool,
    pub available: bool,
    pub queue_ms: u64,
    pub elapsed_ms: u64,
    pub ranges: Vec<Range>,
}

fn opaque(domain: &str, parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    hash.update(domain.as_bytes());
    for p in parts {
        hash.update((p.len() as u64).to_le_bytes());
        hash.update(p.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

impl Identity {
    pub(crate) fn for_call(ctx: &ToolContext, revision: &str, rendered: &str) -> Self {
        Self::for_replay(
            &ctx.session_id,
            &ctx.message_id,
            &ctx.tool_call_id,
            revision,
            rendered,
        )
    }

    pub(crate) fn for_replay(
        sid: &str,
        row_id: &str,
        tool_call_id: &str,
        revision: &str,
        rendered: &str,
    ) -> Self {
        static LOCAL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let local = LOCAL.get_or_init(|| uuid::Uuid::new_v4().to_string());
        Self {
            connection_scope: opaque("local runtime", &[local, sid]),
            session: opaque("session", &[sid]),
            row: opaque("row", &[sid, row_id]),
            tool_call: opaque("tool", &[sid, row_id, tool_call_id]),
            source_revision: opaque("source", &[sid, revision]),
            representation: opaque("view", &[sid, rendered]),
            projection_version: 1,
        }
    }
}

impl Decision {
    /// Unknown or incomplete data must not imply exact per-line correspondence.
    pub fn exact_map(&self) -> Option<&[Range]> {
        if self.schema != "context_selection_v1"
            || self.identity.projection_version != 1
            || self.phase != "result"
            || [
                &self.identity.connection_scope,
                &self.identity.session,
                &self.identity.row,
                &self.identity.tool_call,
                &self.identity.source_revision,
                &self.identity.representation,
            ]
            .into_iter()
            .any(|id| id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()))
            || self.map_truncated
            || self.incomplete_source
            || !self.available
            || self.ranges.is_empty()
            || self.ranges.len() > TRACE_RECORDS
            || !matches!(
                self.state,
                SelectionState::Applied | SelectionState::Fallback
            )
            || self.state == SelectionState::Fallback && !self.fallback_applied
        {
            return None;
        }
        let mut end = 0usize;
        let mut omitted = 0usize;
        let mut byte_end = 0;
        let mut shown = 0;
        for r in &self.ranges {
            let [a, b] = r.original_lines;
            if a != end.checked_add(1)? || a > b || r.rank == Some(0) || r.file_line == Some(0) {
                return None;
            }
            if let Some([start, stop]) = r.source_bytes {
                if start < byte_end
                    || start >= stop
                    || self.volumes.original.is_some_and(|n| stop > n)
                {
                    return None;
                }
                byte_end = stop;
            }
            end = b;
            if let Some([c, d]) = r.shown_lines {
                if c <= shown || c > d || d - c != b - a {
                    return None;
                }
                shown = d;
            } else {
                omitted = omitted.checked_add(b - a + 1)?;
            }
        }
        (self.omitted == Some(omitted)).then_some(self.ranges.as_slice())
    }

    pub(crate) fn enabled() -> bool {
        jcode_env::var_os("JCODE_CONTEXT_SELECTION_TRACE").is_some_and(|value| value == "1")
    }

    fn bounded(mut self) -> io::Result<Vec<u8>> {
        if self.ranges.len() > TRACE_RECORDS {
            self.ranges.truncate(TRACE_RECORDS);
            self.map_truncated = true;
        }
        loop {
            let mut bytes = serde_json::to_vec(&self)?;
            bytes.push(b'\n');
            if bytes.len() <= TRACE_BYTES {
                return Ok(bytes);
            }
            if self.ranges.is_empty() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.map_truncated = true;
            self.ranges.truncate(self.ranges.len() / 2);
        }
    }

    pub(crate) fn record(self) {
        if Self::enabled() && self.bounded().and_then(|bytes| append(&bytes)).is_err() {
            crate::logging::debug("Context selection trace unavailable");
        }
    }
}

fn append(bytes: &[u8]) -> io::Result<()> {
    static WRITE: Mutex<()> = Mutex::new(());
    let _guard = WRITE.lock().map_err(|_| io::ErrorKind::Other)?;
    // Opt-in, local diagnostics in an explicit private home only. Never follow
    // a link or grant access to the underlying session based on a trace file.
    let Some(home) = jcode_env::var_os("JCODE_HOME").map(std::path::PathBuf::from) else {
        return Err(io::ErrorKind::PermissionDenied.into());
    };
    if !home.is_absolute() || !home.symlink_metadata()?.is_dir() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut sink = opts.open(home.join("context_selection_v1.jsonl"))?;
    let meta = sink.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    if !meta.is_file() || meta.len().saturating_add(bytes.len() as u64) > FILE_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    sink.write_all(bytes)
}

pub(crate) struct SearchStats {
    pub effective: &'static str,
    pub fallback_reason: Option<&'static str>,
    pub candidates: usize,
    pub elapsed_ms: u64,
    pub queue_ms: u64,
    pub incomplete: bool,
}

pub(crate) fn record_search(
    ctx: &ToolContext,
    input: &serde_json::Value,
    output: &str,
    stats: &SearchStats,
) {
    if !Decision::enabled() {
        return;
    }
    let fallback = stats.fallback_reason.is_some();
    Decision {
        schema: "context_selection_v1".into(),
        identity: Identity::for_call(ctx, &input.to_string(), output),
        state: if fallback {
            SelectionState::Fallback
        } else {
            SelectionState::Applied
        },
        phase: "search".into(),
        requested: "semantic".into(),
        effective: stats.effective.into(),
        fallback_reason: stats.fallback_reason.map(str::to_string),
        fallback_applied: fallback,
        volumes: Volumes {
            units: "bytes".into(),
            method: "utf8".into(),
            original: None,
            stock: None,
            shown: output.len(),
            saved_vs_stock: None,
            hypothetical_savings: None,
        },
        candidates: stats.candidates,
        omitted: None,
        incomplete_source: stats.incomplete,
        map_truncated: true,
        available: true,
        elapsed_ms: stats.elapsed_ms,
        queue_ms: stats.queue_ms,
        ranges: Vec::new(),
    }
    .record();
}
