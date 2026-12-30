use super::{Session, render::todo_receipt::verified_result};
use crate::message::{ContentBlock, Role};
use jcode_session_types::MessageAuthor;

#[derive(PartialEq, Eq)]
pub struct StoredResult {
    session: String,
    digest: String,
    bytes: u64,
}

impl StoredResult {
    pub fn read(&self) -> anyhow::Result<String> {
        verified_result(&self.session, &self.digest, self.bytes)
    }
}

fn receipt_bytes(content: &str, handle: &str) -> Option<u64> {
    let body = content
        .strip_prefix("result:\n")
        .or_else(|| content.strip_prefix("console:\n"))
        .unwrap_or(content);
    let (size, tail) = body
        .strip_prefix("Result stored (")?
        .split_once(" bytes)")?;
    let size = size
        .parse::<u64>()
        .ok()
        .filter(|n| (1..=1 << 20).contains(n))?;
    let mut lines = tail.lines();
    let notice = lines.next()?;
    if let Some(reference) = notice.strip_prefix(": ") {
        return (reference
            .strip_suffix(". Use read_result.")
            .unwrap_or(reference)
            == handle)
            .then_some(size);
    }
    if notice != ". Use read_result." {
        return None;
    }
    let line = lines.next().filter(|line| line.len() <= 16 * 1024)?;
    #[derive(serde::Deserialize)]
    struct Descriptor<'a> {
        handle: &'a str,
        bytes: u64,
    }
    let data: Descriptor<'_> = serde_json::from_str(line).ok()?;
    (data.bytes == size && data.handle == handle).then_some(size)
}

impl Session {
    /// Resolve one original, successful tool receipt in this live transcript.
    /// The returned value carries only its identity and rechecks the file on read.
    pub fn stored_result(&self, call_id: &str, handle: &str) -> Option<StoredResult> {
        let digest = handle.strip_prefix("result:")?;
        if call_id.is_empty()
            || call_id.len() > 512
            || digest.len() != 64
            || !digest.bytes().all(|b| b.is_ascii_hexdigit())
            || self.is_agent_started()
            || self.is_swarm_worker()
            || self.spawn_grant().is_some()
        {
            return None;
        }
        let mut called = false;
        let mut size = None;
        for message in self.iter_messages() {
            if matches!(&message.author, Some(MessageAuthor::Automation { source }) if source == "openrig")
            {
                return None;
            }
            for block in message.content.iter() {
                match block {
                    ContentBlock::ToolUse { id, name, .. } if id == call_id => {
                        if called
                            || !matches!(message.role, Role::Assistant)
                            || !matches!(name.as_str(), "codemode" | "exec" | "desktop")
                            || message.memory.is_some()
                        {
                            return None;
                        }
                        called = true;
                    }
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } if tool_use_id == call_id => {
                        if !called
                            || size.is_some()
                            || !matches!(message.role, Role::User)
                            || message.memory.is_some()
                            || message.ask.is_some()
                            || is_error.unwrap_or(false)
                        {
                            return None;
                        }
                        size = Some(receipt_bytes(content, handle)?);
                    }
                    _ => {}
                }
            }
        }
        Some(StoredResult {
            bytes: size?,
            session: self.id().to_owned(),
            digest: digest.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests;
