use super::*;

/// Remote transcript and prompt inputs are versioned by server-event handling.
/// Expiring an unchanged remote snapshot only rescans the same history and
/// serializes every tool input again. Local state retains the short TTL since
/// provider/compaction inputs can change outside display-message revisions.
pub(super) fn reusable_context_snapshot<'a>(
    app: &App,
    age: Duration,
    cached: &'a CachedContextSnapshot,
    session_key: &str,
    message_count: usize,
    compaction: (usize, usize, bool),
) -> Option<&'a crate::tui::ContextSnapshot> {
    ((app.is_remote || age < CONTEXT_SNAPSHOT_TTL)
        && cached.session_key == session_key
        && cached.is_remote == app.is_remote
        && cached.display_messages_version == app.display_messages_version
        && cached.context_revision == app.context_revision
        && cached.message_count == message_count
        && (
            cached.compaction_count,
            cached.compaction_summary_tokens,
            cached.is_compacting,
        ) == compaction)
        .then_some(&cached.snapshot)
}
