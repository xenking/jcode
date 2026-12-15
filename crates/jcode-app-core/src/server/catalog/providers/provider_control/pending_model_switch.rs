use super::*;
use crate::agent::pending_model_switch;

pub(super) async fn lock_unless_turn_running(
    agent: &Arc<Mutex<Agent>>,
    turn_running: bool,
) -> Option<tokio::sync::MutexGuard<'_, Agent>> {
    if let Ok(guard) = agent.try_lock() {
        return Some(guard);
    }
    if turn_running {
        return None;
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), agent.lock())
        .await
        .ok()
}

/// The request boundary applies the switch if another provider request starts
/// in this turn. Otherwise the deferred task applies it when the turn ends.
pub(super) fn defer_model_switch<F>(
    operation: &'static str,
    id: u64,
    model: String,
    session_id: &str,
    agent: &Arc<Mutex<Agent>>,
    client_event_tx: &mpsc::UnboundedSender<ServerEvent>,
    apply: F,
) where
    F: FnOnce(&mut Agent, &mpsc::UnboundedSender<ServerEvent>) + Send + 'static,
{
    let generation = pending_model_switch::enqueue(session_id, id, model, client_event_tx, apply);
    let session_id = session_id.to_owned();
    spawn_deferred_agent_mutation(
        operation,
        id,
        Arc::clone(agent),
        client_event_tx.clone(),
        move |agent, _| pending_model_switch::apply_deferred(agent, &session_id, generation),
    );
}
