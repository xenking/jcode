use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use super::Session;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct FoldLedger {
    pub(crate) version: u8,
    pub(crate) session_id: String,
    pub(crate) migration_epoch: u64,
    pub(crate) blocks: Vec<FoldBlock>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_cold_resume"
    )]
    pub(crate) cold_resume: Option<ColdResumeManifest>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ColdResumeManifest {
    pub(crate) version: u8,
    pub(crate) domain: [u8; 32],
    pub(crate) checkpoint: usize,
    pub(crate) end: usize,
    pub(crate) prefix: [u8; 32],
    pub(crate) excerpts: Vec<ColdResumeExcerpt>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ColdResumeExcerpt {
    pub(crate) fold: String,
    pub(crate) result: usize,
    pub(crate) artifact: Option<String>,
    pub(crate) first_line: usize,
    pub(crate) last_line: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FoldBlock {
    pub id: String,
    pub topic: String,
    pub sources: Vec<String>,
    pub evidence: Vec<String>,
    pub(crate) range: Range<usize>,
    pub(crate) carrier: usize,
    pub(crate) acknowledged_prefix: [u8; 32],
    pub(crate) result_handles: Vec<String>,
    pub(crate) state: FoldState,
    pub before_tokens: usize,
    pub after_tokens: usize,
}

pub(crate) type FoldRoute = (Option<String>, Option<String>);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FoldState {
    Deferred,
    Applied { route: FoldRoute },
}

impl FoldBlock {
    pub fn applied(&self) -> bool {
        matches!(self.state, FoldState::Applied { .. })
    }

    pub(crate) fn defer(&mut self) {
        self.state = FoldState::Deferred;
    }
}

impl FoldLedger {
    pub(crate) fn defer_applied(ledger: &mut std::sync::Arc<Self>) {
        if ledger.blocks.iter().any(FoldBlock::applied) {
            for block in &mut std::sync::Arc::make_mut(ledger).blocks {
                block.defer();
            }
        }
    }
}

fn deserialize_cold_resume<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ColdResumeManifest>, D::Error> {
    let Some(value) = Option::<serde_json::Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    match serde_json::from_value(value) {
        Ok(manifest) => Ok(Some(manifest)),
        Err(_) => {
            crate::logging::warn(
                "Ignoring unreadable cold resume manifest and retaining context folds",
            );
            Ok(None)
        }
    }
}

pub(super) fn new_revision() -> u64 {
    static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);
    NEXT_REVISION.fetch_add(1, Ordering::Relaxed)
}

// The projection is derived. A newer or malformed ledger must never
// prevent a valid canonical transcript from loading.
pub(super) fn deserialize_ledger<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<std::sync::Arc<FoldLedger>>, D::Error> {
    let Some(value) = Option::<serde_json::Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    match serde_json::from_value::<FoldLedger>(value) {
        Ok(ledger) => Ok(Some(ledger.into())),
        Err(_) => {
            crate::logging::warn(
                "Ignoring unreadable context ledger and retaining the original history",
            );
            Ok(None)
        }
    }
}

impl Session {
    pub(crate) fn mark_native_context_indexed(&self, end: usize) {
        self.native_context_indexed_to
            .fetch_max(end, Ordering::Relaxed);
    }

    pub(super) fn invalidate_native_context_tail(&mut self) {
        if self.messages.len() <= self.native_context_indexed_to.load(Ordering::Relaxed) {
            self.native_context_revision = new_revision();
        }
    }

    pub fn has_native_context_blocks(&self) -> bool {
        self.native_context
            .as_ref()
            .is_some_and(|ledger| !ledger.blocks.is_empty())
    }

    pub fn has_cold_resume_projection(&self) -> bool {
        self.native_context
            .as_ref()
            .is_some_and(|ledger| ledger.cold_resume.is_some())
    }

    pub(crate) fn native_context_ledger(&self) -> Option<&FoldLedger> {
        self.native_context.as_deref()
    }

    pub(crate) fn native_context_revision(&self) -> u64 {
        self.native_context_revision
    }

    /// A metadata stub, external store or another migration epoch does
    /// not prove ownership of any local result artifacts.
    pub fn owns_native_context_sources(&self) -> bool {
        !self.externally_stored
            && !self.persist_state.transcript_stripped
            && self.migration_epoch() == 0
    }

    pub(crate) fn can_publish_native_context(&self) -> bool {
        !self.is_ephemeral()
            && self.owns_native_context_sources()
            && !self.is_swarm_worker()
            && self.parent_id.is_none()
    }

    pub(crate) fn defer_native_context(&mut self) {
        if !self.can_publish_native_context() {
            return;
        }
        if let Some(ledger) = self.native_context.as_mut() {
            FoldLedger::defer_applied(ledger);
        }
    }

    pub(crate) fn publish_native_context(&mut self, ledger: FoldLedger) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.can_publish_native_context(),
            "session cannot own context folds"
        );
        let previous = self.native_context.replace(ledger.into());
        let updated_at = self.updated_at;
        if let Err(error) = self.save_native_context_ledger() {
            self.native_context = previous;
            self.updated_at = updated_at;
            return Err(error);
        }
        Ok(())
    }
}
