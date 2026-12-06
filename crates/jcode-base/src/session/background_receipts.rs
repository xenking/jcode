use super::tool_result_dir;
use crate::message::ContentBlock;
use jcode_session_types::{CodemodeSummary, StoredMessage, is_receipted_wrapper};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::PathBuf;

fn directory(session_id: &str) -> anyhow::Result<PathBuf> {
    Ok(tool_result_dir(session_id)?.join("background-receipts"))
}

fn path(session_id: &str, call_id: &str, handoff: &str) -> anyhow::Result<PathBuf> {
    // The task ID is in the first paragraph. History shaping can replace
    // the guidance after it without changing which task owns the receipts.
    let handoff = handoff
        .split_once("\n\n")
        .map(|(header, _)| header)
        .filter(|header| {
            header.starts_with("Tool '")
                && header.contains(" was moved to background ")
                && header.contains(" (task_id: ")
                && header.ends_with(").")
        })
        .unwrap_or(handoff);
    let mut digest = Sha256::new();
    digest.update((call_id.len() as u64).to_le_bytes());
    digest.update(call_id.as_bytes());
    digest.update(handoff.as_bytes());
    Ok(directory(session_id)?.join(format!("{:x}.json", digest.finalize())))
}

pub(super) fn load(
    session_id: &str,
    call_id: &str,
    handoff: &str,
) -> anyhow::Result<Option<Box<CodemodeSummary>>> {
    let path = path(session_id, call_id, handoff)?;
    if !path.try_exists()? {
        return Ok(None);
    }
    crate::storage::read_json_sidecar(&path).map(Some)
}

/// The model has already seen the handoff as its result. Keep the background
/// completion's display metadata beside the session, keyed by that exact row,
/// without rewriting the conversation or relying on background-job retention.
pub fn store_background_receipts(
    session_id: &str,
    call_id: &str,
    handoff: &str,
    mut summary: CodemodeSummary,
) -> anyhow::Result<()> {
    summary.report_body_bytes = None;
    crate::storage::write_json_secret_sidecar(&path(session_id, call_id, handoff)?, &summary)
}

pub(super) fn inherit(parent: &str, child: &str, messages: &[StoredMessage]) -> anyhow::Result<()> {
    if !directory(parent)?.try_exists()? {
        return Ok(());
    }
    let blocks = || messages.iter().flat_map(|message| message.content.iter());
    let wrapper_ids: HashSet<&str> = blocks()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, name, .. } if is_receipted_wrapper(name) => {
                Some(id.as_str())
            }
            _ => None,
        })
        .collect();
    for block in blocks() {
        if let ContentBlock::ToolResult {
            tool_use_id,
            content,
            ..
        } = block
            && wrapper_ids.contains(tool_use_id.as_str())
            && let Err(error) = load(parent, tool_use_id, content).and_then(|summary| match summary
            {
                Some(summary) => store_background_receipts(child, tool_use_id, content, *summary),
                None => Ok(()),
            })
        {
            crate::logging::warn(&format!(
                "Could not inherit background tool receipts: {error}"
            ));
        }
    }
    Ok(())
}
