use super::{AmbientCycleResult, CycleStatus};

pub(super) fn cycle_should_notify(result: &AmbientCycleResult, pending_permissions: usize) -> bool {
    !matches!(result.status, CycleStatus::Complete)
        || result.memories_modified > 0
        || result.compactions > 0
        || pending_permissions > 0
        || result
            .proactive_work
            .as_deref()
            .is_some_and(|work| !work.trim().is_empty())
}

pub(super) fn cycle_error_reason(error: &anyhow::Error) -> &'static str {
    let text = format!("{error:#}").to_ascii_lowercase();
    if text.contains("429") || text.contains("rate limit") {
        "Provider rate limit reached"
    } else if text.contains("401") || text.contains("403") || text.contains("authenticat") {
        "Provider authentication failed"
    } else if text.contains("model")
        && (text.contains("not found")
            || text.contains("unavailable")
            || text.contains("unsupported"))
    {
        "Configured model is unavailable"
    } else if text.contains("timeout") || text.contains("timed out") {
        "Provider request timed out"
    } else {
        "Ambient agent failed; check logs for details"
    }
}
