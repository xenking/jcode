//! Merge exactly one managed block. Bytes outside its markers are opaque.

use super::Refusal;
use super::{
    projection::{is_sha256_hex, sha256_hex},
    scope::Scope,
};
use serde::Deserialize;
use std::{ops::Range, path::PathBuf};

pub(super) const REQUEST: &str = "merge_rig_agents";
pub(super) const EVENT: &str = "rig_agents_merged";
const MAX_CONTENT: usize = 64 * 1024;
const RESERVED: &[u8] = b"OPENRIG MANAGED GUIDANCE";
const BEGIN: &[u8] = b"<!-- BEGIN OPENRIG MANAGED GUIDANCE -->\n";
const END: &[u8] = b"<!-- END OPENRIG MANAGED GUIDANCE -->\n";
const INTEGRITY: &str = "<!-- OPENRIG MANAGED GUIDANCE sha256=";
const COMMENT_END: &str = " -->\n";
const NO_PREDECESSOR: &str = "none";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MergeRequest {
    v: u32,
    #[serde(rename = "id")]
    _id: u64,
    req: String,
    #[serde(default, alias = "rig")]
    rig_id: Option<String>,
    #[serde(alias = "seat_id")]
    seat: String,
    #[serde(alias = "seat_generation")]
    generation: String,
    #[serde(default)]
    pub(super) operation_id: Option<String>,
    #[serde(alias = "target_cwd")]
    pub(super) working_dir: PathBuf,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    expected_sha256: Option<String>,
    content: String,
}

impl MergeRequest {
    pub(super) fn parse(frame: &[u8]) -> Result<Self, Refusal> {
        let invalid = |message: &str| Refusal::Invalid(message.into());
        let wire: Self = serde_json::from_slice(frame)
            .map_err(|error| Refusal::Invalid(format!("malformed guidance request: {error}")))?;
        if wire.v != jcode_harness_api::API_VERSION_MAJOR || wire.req != REQUEST {
            return Err(invalid("invalid guidance request envelope"));
        }
        wire.scope().validate(wire.operation_id.as_deref())?;
        if !wire.working_dir.is_absolute() {
            return Err(invalid("working_dir must be absolute"));
        }
        if let Some(digest) = &wire.expected_sha256
            && !is_sha256_hex(digest)
        {
            return Err(invalid("expected_sha256 must be null or lowercase SHA-256"));
        }
        if wire.content.len() > MAX_CONTENT
            || !wire.content.ends_with('\n')
            || wire.content.contains('\0')
            || contains_reserved(wire.content.as_bytes())
        {
            return Err(invalid(
                "guidance must be at most 65536 bytes, end in LF and contain no NUL or managed markers",
            ));
        }
        Ok(wire)
    }

    pub(super) fn scope(&self) -> Scope {
        Scope::new(
            self.rig_id.clone(),
            self.seat.clone(),
            self.generation.clone(),
        )
    }

    pub(super) fn digest_inputs(&self) -> impl serde::Serialize + '_ {
        (&self.expected_sha256, &self.content)
    }

    /// `None` for the output means an exact retry and never rewrites user bytes.
    pub(super) fn merge(&self, existing: &[u8]) -> Result<(String, Option<Vec<u8>>), Refusal> {
        let block = find_block(existing)?;
        let wanted = sha256_hex(self.content.as_bytes());
        let expected = self.expected_sha256.as_deref();
        let current = block.as_ref().map(|block| block.sha256);
        if let Some(block) = &block
            && block.sha256 == wanted
            && (block.previous == expected || current == expected)
        {
            return Ok((wanted, None));
        }
        if current != expected {
            return Err(Refusal::Conflict(
                "managed guidance does not match expected_sha256".into(),
            ));
        }
        let previous = expected.unwrap_or(NO_PREDECESSOR);
        let integrity = format!("{INTEGRITY}{wanted} previous={previous}{COMMENT_END}");
        let mut output = Vec::with_capacity(
            existing.len() + BEGIN.len() + integrity.len() + self.content.len() + END.len() + 1,
        );
        let range = block.map_or(existing.len()..existing.len(), |block| block.range);
        output.extend_from_slice(&existing[..range.start]);
        if !output.is_empty() && !output.ends_with(b"\n") {
            output.push(b'\n');
        }
        output.extend_from_slice(BEGIN);
        output.extend_from_slice(integrity.as_bytes());
        output.extend_from_slice(self.content.as_bytes());
        output.extend_from_slice(END);
        output.extend_from_slice(&existing[range.end..]);
        Ok((wanted, Some(output)))
    }
}

struct Block<'a> {
    range: Range<usize>,
    sha256: &'a str,
    previous: Option<&'a str>,
}

fn find_block(bytes: &[u8]) -> Result<Option<Block<'_>>, Refusal> {
    let malformed = || Refusal::Conflict("AGENTS.md has malformed managed guidance markers".into());
    let mut lines = bytes.split_inclusive(|&byte| byte == b'\n');
    let mut start = 0;
    for line in lines.by_ref() {
        if contains_reserved(line) {
            if line != BEGIN {
                return Err(malformed());
            }
            break;
        }
        start += line.len();
    }
    if start == bytes.len() {
        return Ok(None);
    }
    let integrity = lines.next().ok_or_else(malformed)?;
    let (sha256, previous) = parse_integrity(integrity).ok_or_else(malformed)?;
    let body_start = start + BEGIN.len() + integrity.len();
    let mut end = body_start;
    for line in lines.by_ref() {
        if contains_reserved(line) {
            if line != END || lines.any(contains_reserved) {
                return Err(malformed());
            }
            if sha256_hex(&bytes[body_start..end]) != sha256 {
                return Err(Refusal::Conflict(
                    "AGENTS.md managed guidance was edited locally".into(),
                ));
            }
            return Ok(Some(Block {
                range: start..end + END.len(),
                sha256,
                previous,
            }));
        }
        end += line.len();
    }
    Err(malformed())
}

fn parse_integrity(line: &[u8]) -> Option<(&str, Option<&str>)> {
    let (sha256, previous) = std::str::from_utf8(line)
        .ok()?
        .strip_prefix(INTEGRITY)?
        .strip_suffix(COMMENT_END)?
        .split_once(" previous=")?;
    if !is_sha256_hex(sha256) || (previous != NO_PREDECESSOR && !is_sha256_hex(previous)) {
        return None;
    }
    Some((sha256, (previous != NO_PREDECESSOR).then_some(previous)))
}

fn contains_reserved(bytes: &[u8]) -> bool {
    bytes
        .windows(RESERVED.len())
        .any(|window| window == RESERVED)
}
