use super::{MemoryEntry, prompt_entries, relevant_prompt_entries};

use super::{MemoryManager, MemoryScope, format_entries_for_prompt, top_k_by_ord};

impl MemoryManager {
    pub fn get_prompt_memories_scoped(&self, limit: usize, scope: MemoryScope) -> Option<String> {
        format_entries_for_prompt(&self.recent_memories_scoped(limit, scope), limit)
    }

    /// The most recently updated memories, newest first. Their prompt text is
    /// [`format_entries_for_prompt`] and their display order [`prompt_entries`].
    pub fn recent_memories_scoped(&self, limit: usize, scope: MemoryScope) -> Vec<MemoryEntry> {
        let Ok(memories) = self.collect_memories_scoped(scope) else {
            return Vec::new();
        };
        top_k_by_ord(
            memories.into_iter().map(|entry| {
                let updated_at = entry.updated_at.timestamp_millis();
                (entry, updated_at)
            }),
            limit,
        )
        .into_iter()
        .map(|(entry, _)| entry)
        .collect()
    }
}

/// A stored memory as a client displays it.
pub fn display_item(entry: &MemoryEntry) -> jcode_session_types::MemoryDisplayItem {
    jcode_session_types::MemoryDisplayItem {
        id: entry.id.clone(),
        category: entry.category.to_string(),
        content: entry.content.trim().to_owned(),
        tags: entry.tags.clone(),
        updated_at: Some(entry.updated_at),
        scope: None,
        relevance: None,
    }
}

/// The entries an automatic recall of `entries` injects, as a client displays
/// them, in the order [`format_relevant_display_prompt`] lists them.
pub fn relevant_display_items(
    entries: &[MemoryEntry],
    limit: usize,
) -> Vec<jcode_session_types::MemoryDisplayItem> {
    relevant_prompt_entries(entries, limit)
        .into_iter()
        .map(display_item)
        .collect()
}

/// What `get_prompt_memories_scoped` lists for `entries`, as display entries
/// in the order the text lists them.
pub fn recent_display_items(
    entries: &[MemoryEntry],
    limit: usize,
) -> Vec<jcode_session_types::MemoryDisplayItem> {
    prompt_entries(entries, limit)
        .into_iter()
        .map(display_item)
        .collect()
}
