use super::*;

pub(in crate::server) fn persist_intent(
    reload_id: &str,
    session_id: &str,
    role: ReloadRecoveryRole,
    directive: ReloadRecoveryDirective,
    reason: impl Into<String>,
) -> Result<()> {
    persist_intent_with_mode(
        reload_id,
        session_id,
        role,
        directive,
        reason,
        RecoveryMode::Interrupted,
    )
}

/// A system wake for an idle worker with unfinished work. Unlike a resume it
/// has no interrupted assistant turn to continue, so its hidden reminder is
/// delivered as the wake turn's prompt.
pub(in crate::server) fn persist_wake_intent(
    reload_id: &str,
    session_id: &str,
    role: ReloadRecoveryRole,
    directive: ReloadRecoveryDirective,
    reason: impl Into<String>,
) -> Result<()> {
    persist_intent_with_mode(
        reload_id,
        session_id,
        role,
        directive,
        reason,
        RecoveryMode::Wake,
    )
}

enum RecoveryMode {
    Interrupted,
    Wake,
    Boundary(Vec<String>),
}

pub(in crate::server) fn persist_boundary_intent(
    reload_id: &str,
    session_id: &str,
    role: ReloadRecoveryRole,
    unstarted: Vec<String>,
) -> Result<()> {
    persist_intent_with_mode(
        reload_id,
        session_id,
        role,
        ReloadRecoveryDirective {
            reconnect_notice: None,
            continuation_message: String::new(),
        },
        "parked at a durable turn boundary",
        RecoveryMode::Boundary(unstarted),
    )
}

fn persist_intent_with_mode(
    reload_id: &str,
    session_id: &str,
    role: ReloadRecoveryRole,
    directive: ReloadRecoveryDirective,
    reason: impl Into<String>,
    mode: RecoveryMode,
) -> Result<()> {
    let _guard = lock_store()?;
    if crate::turn_activity::session_is_stopped(session_id) {
        return Ok(());
    }
    let role_label = role.as_str();
    if peek_locked(session_id)?.is_some_and(|record| record.reload_id == reload_id) {
        return Ok(());
    }
    let record = ReloadRecoveryRecord {
        reload_id: reload_id.to_string(),
        session_id: session_id.to_string(),
        role,
        wake: matches!(mode, RecoveryMode::Wake),
        boundary_unstarted: match mode {
            RecoveryMode::Boundary(unstarted) => Some(unstarted),
            _ => None,
        },
        status: ReloadRecoveryStatus::Pending,
        directive,
        reason: reason.into(),
        created_at: chrono::Utc::now().to_rfc3339(),
        delivered_at: None,
        continuation_turn_id: uuid::Uuid::new_v4().to_string(),
        attempt: None,
        attempts: 0,
        outcome_reason: None,
        ask_tool_id: None,
    };
    let path = path_for_session(session_id)?;
    write_record(path.clone(), &record)?;
    crate::logging::info(&format!(
        "reload recovery store: persisted intent reload_id={} session={} role={} path={}",
        reload_id,
        session_id,
        role_label,
        path.display()
    ));
    Ok(())
}
