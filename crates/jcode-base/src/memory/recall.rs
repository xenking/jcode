use super::MemoryManager;
use crate::{jev::JevClient, memory_jev};
use anyhow::Result;
use jcode_memory_types::{MemoryEntry, MemoryScope};

impl MemoryManager {
    pub(super) fn collect_active_for_recall(&self, scope: MemoryScope) -> Result<Vec<MemoryEntry>> {
        let mut entries = Vec::new();
        if scope.includes_project() {
            entries.extend(self.load_project_graph()?.active_memories().cloned());
        }
        if scope.includes_global() {
            entries.extend(self.load_global_graph()?.active_memories().cloned());
        }
        Ok(entries)
    }

    pub async fn recall(
        &self,
        query: &str,
        limit: usize,
        scope: MemoryScope,
    ) -> Result<Vec<(MemoryEntry, f32)>> {
        if limit == 0 || query.trim().is_empty() {
            return Ok(Vec::new());
        }
        memory_jev::validate_query(query)?;
        let entries = self.collect_active_for_recall(scope)?;
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        memory_jev::select(&JevClient::new()?, query, entries, limit).await
    }

    /// Recall directly through Jev. The legacy `max_candidates` argument now
    /// limits output, not the input pool: old memories must remain discoverable.
    pub async fn get_relevant_for_context(
        &self,
        context: &str,
        max_candidates: usize,
    ) -> Result<Vec<MemoryEntry>> {
        let matches = self
            .recall(context, max_candidates, MemoryScope::All)
            .await?;
        Ok(matches.into_iter().map(|(entry, _)| entry).collect())
    }
}
