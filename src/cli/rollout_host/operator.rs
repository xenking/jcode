use super::{control_socket, daemon_control};
use anyhow::{Context, Result};

pub(super) fn cancel_rollout() -> Result<()> {
    let journal = crate::server::rollout::read_journal()?
        .filter(|journal| !journal.phase.terminal())
        .context("no active rollout to cancel")?;
    let socket = control_socket(&journal.socket)?;
    daemon_control(&socket, &format!("server:rollout_cancel:{}", journal.id))?;
    println!("Cancellation requested for {}", journal.id);
    Ok(())
}

pub(super) fn rollout_status() -> Result<serde_json::Value> {
    use crate::server::rollout;
    let gate = rollout::try_handoff_gate()?;
    let journal = rollout::status()?;
    if journal
        .as_ref()
        .is_none_or(|journal| journal.phase.terminal())
        && gate.is_some()
        && rollout::try_preparation_lock()?.is_none()
        && let Some(preparation) = rollout::read_preparation()?
    {
        let mut value = serde_json::to_value(preparation)?;
        value["phase"] = serde_json::json!("preparing");
        return Ok(value);
    }
    drop(gate);
    if let Some(journal) = &journal
        && (matches!(
            journal.phase,
            rollout::Phase::Waiting
                | rollout::Phase::Draining
                | rollout::Phase::ExecPending
                | rollout::Phase::Serving
        ) || (journal.phase.terminal() && !journal.blockers.is_empty()))
        && let Ok(socket) = control_socket(&journal.socket)
        && let Ok(live) = daemon_control(&socket, "server:rollout_status")
        && live["id"] == journal.id
    {
        return Ok(live);
    }
    Ok(serde_json::to_value(journal)?)
}
