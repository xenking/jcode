//! Checkpointed transcript extraction (upstream 1jehuang/jcode#2402, Siavash Kiani).
//!
//! The final (disconnect) and periodic triggers extract from overlapping transcripts, and every reload
//! reconnects every session: without a checkpoint each of those re-sent an identical transcript to the
//! sidecar model.

use super::*;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, Weak};

#[cfg(test)]
#[path = "extraction_tests.rs"]
mod tests;

type ExtractionLocks = HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>;
static EXTRACTION_LOCKS: LazyLock<Mutex<ExtractionLocks>> = LazyLock::new(Default::default);

/// One async lock per checkpoint file, so concurrent triggers for one session wait for the first result
/// instead of repeating it, while other sessions extract in parallel.
fn extraction_lock(checkpoint: &std::path::Path) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = EXTRACTION_LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(checkpoint).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(checkpoint.into(), Arc::downgrade(&lock));
    lock
}

impl MemoryManager {
    /// Extract memories from a session transcript using the configured sidecar, once per distinct
    /// transcript of a session in a project. Only a successful extraction is checkpointed.
    pub async fn extract_from_transcript(
        &self,
        transcript: &str,
        session_id: &str,
    ) -> Result<Vec<String>> {
        if !memory_llm_judge_available() {
            crate::logging::info("Memory transcript extraction skipped: LLM judge unavailable");
            return Ok(Vec::new());
        }

        let scope = serde_json::to_vec(&(session_id, &self.project_dir))?;
        let checkpoint = storage::jcode_dir()?
            .join("memory/extraction-checkpoints")
            .join(format!("{:x}.json", Sha256::digest(scope)));
        let lock = extraction_lock(&checkpoint);
        let _extraction_guard = lock.lock().await;
        let transcript_hash = format!("{:x}", Sha256::digest(transcript.as_bytes()));
        match storage::read_json::<String>(&checkpoint) {
            Ok(previous) if previous == transcript_hash => return Ok(Vec::new()),
            Ok(_) => {}
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) => {}
            // The checkpoint is an optimization: an unreadable one must not disable extraction.
            Err(error) => crate::logging::warn(&format!(
                "Ignoring unreadable memory extraction checkpoint: {error}"
            )),
        }

        let ids = self
            .extract_from_transcript_unchecked(transcript, session_id)
            .await?;
        storage::write_json(&checkpoint, &transcript_hash)?;
        Ok(ids)
    }
}
