use crate::message::ContentBlock;
use anyhow::{Context, Result, ensure};
use jcode_task_types::TodoItem;
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    path::Path,
};

use super::super::{Session, tool_result_dir};

#[cfg(test)]
#[path = "skill_receipt_tests.rs"]
mod skill_receipt_tests;

const MAX_SNAPSHOT_BYTES: u64 = 2 * 1024 * 1024;
const RESULT_RECEIPT_PREFIX: &str = "Result stored (";
const SKILL_UNAVAILABLE: &str = "Skill snapshot unavailable for this session.";
const CONTEXT_DIGEST_PREFIX: &str = "Context digest (";
const CONTEXT_ORIGINAL_UNAVAILABLE: &str = "Original tool output unavailable for this session.";

#[derive(Deserialize)]
struct Receipt {
    snapshot: String,
}

#[derive(Deserialize)]
struct Snapshot {
    todos: Vec<serde_json::Map<String, Value>>,
    plan: Box<RawValue>,
    #[serde(default)]
    goals: Option<Box<RawValue>>,
}

/// Resolve display snapshots without changing the stored outputs used for provider replay.
pub fn tool_result_for_display<'a>(
    session: &str,
    name: &str,
    input: &Value,
    content: &'a str,
) -> Cow<'a, str> {
    if native_context_tool(name)
        && let Some(receipt) = context_digest_receipt(content)
    {
        return match receipt.load(session) {
            Ok(text) => Cow::Owned(text),
            Err(_) => Cow::Owned(format!(
                "{CONTEXT_ORIGINAL_UNAVAILABLE}\n{}",
                content.split_once('\n').map_or("", |(_, digest)| digest)
            )),
        };
    }
    if is_skill_load(name, input)
        && let Some(receipt) = content.strip_prefix(RESULT_RECEIPT_PREFIX)
    {
        let Some(receipt) = SkillReceipt::parse(receipt) else {
            return Cow::Borrowed(SKILL_UNAVAILABLE);
        };
        return match receipt.load(session) {
            Ok(text) => Cow::Owned(text),
            Err(_) => {
                crate::logging::debug("Could not load skill snapshot for display");
                Cow::Borrowed(SKILL_UNAVAILABLE)
            }
        };
    }
    if name == "todo" {
        match receipt_snapshot(content).and_then(|parts| {
            parts.map_or(Ok(None), |(digest, updates)| {
                render(session, &digest, updates)
            })
        }) {
            Ok(Some(card)) => return Cow::Owned(card),
            Ok(None) => {}
            Err(error) => {
                crate::logging::warn(&format!("Could not render todo receipt: {error:#}"))
            }
        }
    }
    Cow::Borrowed(content)
}

fn is_skill_load(name: &str, input: &Value) -> bool {
    matches!(name, "skill_manage" | "skill" | "Skill")
        && input
            .get("action")
            .is_none_or(|action| action.as_str() == Some("load"))
}

fn native_context_tool(name: &str) -> bool {
    matches!(
        jcode_tool_types::resolve_tool_name(name.strip_prefix("functions.").unwrap_or(name)),
        "bash" | "bg" | "agentgrep" | "batch" | "codemode"
    )
}

fn context_digest_receipt(content: &str) -> Option<ArtifactReceipt<'_>> {
    let line = content
        .strip_prefix(CONTEXT_DIGEST_PREFIX)?
        .lines()
        .next()?;
    let (size, handle) = line.split_once(" bytes): ")?;
    let Ok(bytes) = size.parse::<u64>() else {
        return None;
    };
    if !(1..=MAX_SNAPSHOT_BYTES).contains(&bytes) {
        return None;
    }
    let handle = handle.strip_suffix(". Use read_result.")?;
    let Ok(digest) = checked_digest(handle) else {
        return None;
    };
    if digest.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    Some(ArtifactReceipt { digest, bytes })
}

impl Session {
    pub fn has_native_context_digests(&self) -> bool {
        let results: HashSet<&str> = self
            .iter_messages_from(0)
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } if !is_error.unwrap_or(false) && context_digest_receipt(content).is_some() => {
                    Some(tool_use_id.as_str())
                }
                _ => None,
            })
            .collect();
        !results.is_empty()
            && self
                .iter_messages_from(0)
                .flat_map(|message| message.content.iter())
                .any(|block| {
                    matches!(block, ContentBlock::ToolUse { id, name, .. }
                if results.contains(id.as_str()) && native_context_tool(name))
                })
    }
}

struct ArtifactReceipt<'a> {
    digest: &'a str,
    bytes: u64,
}

impl ArtifactReceipt<'_> {
    fn load(&self, session: &str) -> Result<String> {
        read_artifact(session, self.digest, self.bytes, Some(self.bytes))
    }
}

pub fn open_result_artifact(session: &str, handle: &str) -> Result<fs::File> {
    let digest = checked_digest(handle)?;
    let directory = tool_result_dir(session)?;
    let file = open_artifact_file(&directory, digest)?;
    ensure!(
        file.metadata()?.is_file(),
        "result artifact is not a regular file"
    );
    Ok(file)
}

pub fn verified_context_original(session: &str, handle: &str, max_bytes: usize) -> Result<String> {
    read_artifact(session, checked_digest(handle)?, max_bytes as u64, None)
}

fn checked_digest(handle: &str) -> Result<&str> {
    handle
        .strip_prefix("result:")
        .filter(|digest| valid_digest(digest))
        .context("invalid result handle")
}

fn read_artifact(session: &str, digest: &str, limit: u64, expected: Option<u64>) -> Result<String> {
    let directory = tool_result_dir(session)?;
    let file = open_artifact_file(&directory, digest)?;
    let metadata = file.metadata()?;
    let size = metadata.len();
    ensure!(
        metadata.is_file() && size <= limit && expected.is_none_or(|expected| expected == size),
        "invalid artifact size or file type"
    );
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(size.saturating_add(1)).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == size && format!("{:x}", Sha256::digest(&bytes)) == digest,
        "invalid artifact content"
    );
    Ok(String::from_utf8(bytes)?)
}

struct SkillReceipt<'a> {
    digest: &'a str,
    bytes: u64,
}

impl<'a> SkillReceipt<'a> {
    fn parse(receipt: &'a str) -> Option<Self> {
        let (bytes, tail) = receipt.split_once(" bytes)")?;
        let Ok(bytes) = bytes.parse::<u64>() else {
            return None;
        };
        if !(1..=MAX_SNAPSHOT_BYTES).contains(&bytes) {
            return None;
        }
        let handle = if let Some(notice) = tail.strip_prefix(": ") {
            let first_line = notice.lines().next()?;
            first_line
                .strip_suffix(". Use read_result.")
                .unwrap_or(first_line)
        } else {
            #[derive(Deserialize)]
            struct Legacy<'a> {
                handle: &'a str,
                bytes: u64,
                #[serde(rename = "type")]
                kind: &'a str,
            }
            let json = tail.strip_prefix(". Use read_result.\n")?;
            if json.len() > 4096 {
                return None;
            }
            let Ok(legacy) = serde_json::from_str::<Legacy<'_>>(json) else {
                return None;
            };
            if legacy.bytes != bytes || legacy.kind != "text" {
                return None;
            }
            legacy.handle
        };
        let digest = handle
            .strip_prefix("result:")
            .filter(|hash| valid_digest(hash))?;
        Some(Self { digest, bytes })
    }

    fn load(&self, session: &str) -> Result<String> {
        let text = verified_result(session, self.digest, self.bytes)?;
        ensure!(
            text.strip_prefix("## Skill: ")
                .and_then(|text| text.split_once("\n\n**Base directory**: "))
                .is_some_and(|(_, wrapped)| wrapped.contains("\n\n")),
            "not a skill load result"
        );
        Ok(text)
    }
}

pub(in crate::session) fn verified_result(
    session: &str,
    digest: &str,
    size: u64,
) -> Result<String> {
    ensure!(
        valid_digest(digest) && (1..=MAX_SNAPSHOT_BYTES).contains(&size),
        "invalid result receipt"
    );
    read_artifact(session, digest, size, Some(size))
}

#[cfg(unix)]
fn open_artifact_file(directory: &Path, digest: &str) -> Result<fs::File> {
    use std::ffi::CString;
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};

    let directory_flags = libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let root = fs::OpenOptions::new()
        .read(true)
        .custom_flags(directory_flags)
        .open(
            directory
                .parent()
                .context("missing tool result directory parent")?,
        )?;
    let session = CString::new(
        directory
            .file_name()
            .context("missing session directory")?
            .as_bytes(),
    )?;
    let session = jcode_sys::openat(&root, &session, libc::O_RDONLY | directory_flags, 0)?;
    let digest = CString::new(digest)?;
    Ok(jcode_sys::openat(
        &session,
        &digest,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        0,
    )?)
}

#[cfg(not(unix))]
fn open_artifact_file(directory: &Path, digest: &str) -> Result<fs::File> {
    let root = directory
        .parent()
        .context("missing tool result directory parent")?;
    let path = directory.join(digest);
    ensure!(
        fs::symlink_metadata(root)?.is_dir()
            && fs::symlink_metadata(directory)?.is_dir()
            && fs::symlink_metadata(&path)?.is_file(),
        "invalid result artifact path"
    );
    Ok(fs::File::open(path)?)
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn receipt_snapshot(content: &str) -> Result<Option<(String, &str)>> {
    let Some((receipt, tail)) = content
        .strip_prefix("Todo delta:\n")
        .and_then(|s| s.split_once('\n'))
    else {
        return Ok(None);
    };
    let Some(updates) = tail.strip_prefix("Use read_result to open the snapshot.") else {
        return Ok(None);
    };
    let Receipt { snapshot } = serde_json::from_str(receipt)?;
    Ok(snapshot
        .strip_prefix("result:")
        .filter(|digest| valid_digest(digest))
        .map(|digest| (digest.to_owned(), updates)))
}

pub(in crate::session) fn link_inherited_snapshots(
    parent: &Session,
    child: &Session,
) -> Result<()> {
    enum SnapshotKind {
        Todo,
        Skill,
        NativeContext,
    }
    let mut calls = HashMap::new();
    let mut linked = HashSet::new();
    for block in parent
        .iter_messages_from(0)
        .flat_map(|msg| msg.content.iter())
    {
        match block {
            ContentBlock::ToolUse { id, name, .. } if name == "todo" => {
                calls.insert(id.as_str(), SnapshotKind::Todo);
            }
            ContentBlock::ToolUse {
                id, name, input, ..
            } if is_skill_load(name, input) => {
                calls.insert(id.as_str(), SnapshotKind::Skill);
            }
            ContentBlock::ToolUse { id, name, .. } if native_context_tool(name) => {
                calls.insert(id.as_str(), SnapshotKind::NativeContext);
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } if !is_error.unwrap_or(false) => {
                let digest = match calls.get(tool_use_id.as_str()) {
                    Some(SnapshotKind::Todo) => match receipt_snapshot(content) {
                        Ok(parts) => parts.map(|(digest, _)| Cow::Owned(digest)),
                        Err(_) => {
                            crate::logging::debug("Could not decode inherited todo receipt");
                            None
                        }
                    },
                    Some(SnapshotKind::Skill) => content
                        .strip_prefix(RESULT_RECEIPT_PREFIX)
                        .and_then(SkillReceipt::parse)
                        .filter(|receipt| receipt.load(parent.id()).is_ok())
                        .map(|receipt| Cow::Borrowed(receipt.digest)),
                    Some(SnapshotKind::NativeContext) => context_digest_receipt(content)
                        .filter(|receipt| receipt.load(parent.id()).is_ok())
                        .map(|receipt| Cow::Borrowed(receipt.digest)),
                    None => None,
                };
                let Some(digest) = digest else {
                    continue;
                };
                if !linked.insert(digest.clone()) {
                    continue;
                }
                let source = tool_result_dir(parent.id())?.join(digest.as_ref());
                match fs::symlink_metadata(&source) {
                    Ok(meta) if meta.is_file() => {}
                    Ok(_) => continue,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(err).context("inspect inherited tool snapshot"),
                }
                let target = tool_result_dir(child.id())?;
                fs::create_dir_all(&target)?;
                match fs::hard_link(source, target.join(digest.as_ref())) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err).context("link inherited tool snapshot"),
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn render(session: &str, digest: &str, updates: &str) -> Result<Option<String>> {
    let path = tool_result_dir(session)?.join(digest);
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_SNAPSHOT_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
        return Ok(None);
    }
    let Snapshot { todos, plan, goals } = serde_json::from_slice(&bytes)?;
    let todos = serde_json::to_string(&card_rows(todos)?)?;
    let plan = plan.get();
    // The receipt sends the model only the goal groups it touched. The card
    // still needs every assessment, and the snapshot kept them.
    let goals = goals
        .as_deref()
        .map(RawValue::get)
        .filter(|goals| *goals != "[]" && *goals != "null");
    let updates = if goals.is_some() {
        strip_goals_section(updates)
    } else {
        Cow::Borrowed(updates)
    };
    let mut card = todos;
    if plan != "{}" {
        card.push_str("\n\nPlan:\n");
        card.push_str(plan);
    }
    if let Some(goals) = goals {
        card.push_str("\n\nGoals:\n");
        card.push_str(goals);
    }
    card.push_str(&updates);
    Ok(Some(card))
}

/// Drop the receipt's reduced `Goals:` section so the snapshot's full one is
/// the only one the card parser reads.
fn strip_goals_section(updates: &str) -> Cow<'_, str> {
    let Some(start) = updates.find("\n\nGoals:\n") else {
        return Cow::Borrowed(updates);
    };
    let body_start = start + "\n\nGoals:\n".len();
    let body = &updates[body_start..];
    let mut stream = serde_json::Deserializer::from_str(body).into_iter::<Vec<Value>>();
    if !matches!(stream.next(), Some(Ok(_))) {
        return Cow::Borrowed(updates);
    }
    let end = body_start + stream.byte_offset();
    Cow::Owned(format!("{}{}", &updates[..start], &updates[end..]))
}

fn card_rows(rows: Vec<serde_json::Map<String, Value>>) -> serde_json::Result<Vec<TodoItem>> {
    rows.into_iter()
        .map(|mut row| {
            if let Some(name) = row.remove("name") {
                row.insert("id".into(), name.clone());
                row.insert("content".into(), name);
            }
            for (public, card) in [
                ("description", "details"),
                ("lane_dependencies", "lane_after"),
            ] {
                if let Some(value) = row.remove(public) {
                    row.insert(card.into(), value);
                }
            }
            serde_json::from_value(Value::Object(row))
        })
        .collect()
}
