//! Coalesced notices of durable session saves.
use std::collections::BTreeSet;
use std::sync::Mutex;

// Also bounded when no background worker runs or mobile sync is disabled.
// Evicted hints are recovered by the periodic snapshot/journal reconciliation.
pub(crate) const MAX_DIRTY_SESSIONS: usize = 1024;
static PERSISTED: tokio::sync::Notify = tokio::sync::Notify::const_new();
static DIRTY_SESSIONS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Called only after a durable session write, never after sync-state writes.
/// Notify retains a permit while an upload is running. The set also retains
/// same-millisecond writes which the reconciliation mtime cannot distinguish.
pub(crate) fn notify_session_persisted(id: &str) {
    mark_dirty(id);
    PERSISTED.notify_one();
}

pub(crate) fn mark_dirty(id: &str) {
    if !valid_session_id(id) {
        return;
    }
    let mut dirty = DIRTY_SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
    if dirty.len() == MAX_DIRTY_SESSIONS && !dirty.contains(id) {
        dirty.pop_first();
    }
    dirty.insert(id.to_owned());
}

pub(crate) fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

pub(crate) fn take_dirty() -> BTreeSet<String> {
    std::mem::take(&mut *DIRTY_SESSIONS.lock().unwrap_or_else(|e| e.into_inner()))
}

pub(crate) fn has_pending() -> bool {
    !DIRTY_SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty()
}

pub(crate) fn wake_sync() {
    PERSISTED.notify_one();
}

pub(crate) fn wait_for_save() -> tokio::sync::futures::Notified<'static> {
    PERSISTED.notified()
}
