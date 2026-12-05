use super::tool_result_dir;
use jcode_session_types::CodemodeSummary;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

fn path(session_id: &str, call_id: &str, handoff: &str) -> anyhow::Result<PathBuf> {
    let mut digest = Sha256::new();
    digest.update((call_id.len() as u64).to_le_bytes());
    digest.update(call_id.as_bytes());
    digest.update(handoff.as_bytes());
    Ok(tool_result_dir(session_id)?
        .join("background-receipts")
        .join(format!("{:x}.json", digest.finalize())))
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
