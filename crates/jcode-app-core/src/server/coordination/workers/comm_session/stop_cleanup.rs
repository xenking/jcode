use super::{
    Arc, ClientConnectionInfo, HashMap, RwLock, ServerEvent, SessionAgents, SessionInterruptQueues,
    SwarmMember, mpsc, resolve_stop_target_session,
};
use crate::server::{
    await_members_state::stopped_member, retire_stopped_session_if_unattached, run_blocking_io,
};
use std::time::Duration;

async fn stop_receipt_reservation<'a>(
    sessions: &'a SessionAgents,
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    swarm_id: &str,
    target: &str,
) -> Option<crate::server::session_manager::SessionReservation<'a>> {
    let exact_id = target.trim();
    // A receipt cannot stand in for authorizing a live or reattached target.
    let slot = sessions.try_reserve(exact_id)?;
    (!sessions.contains(exact_id).await
        && !swarm_members.read().await.contains_key(exact_id)
        && run_blocking_io(|| {
            stopped_member(swarm_id, exact_id).is_some_and(|(session_id, _)| session_id == exact_id)
        }))
    .then_some(slot)
}

pub(super) async fn resolve_or_report_stop(
    sessions: &SessionAgents,
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    swarm_id: &str,
    target: &str,
    id: u64,
    client: &mpsc::UnboundedSender<ServerEvent>,
) -> Option<String> {
    match resolve_stop_target_session(swarm_id, target, swarm_members).await {
        Ok(session) => Some(session),
        Err(message) => {
            if let Some(_reservation) =
                stop_receipt_reservation(sessions, swarm_members, swarm_id, target).await
            {
                // There is no caller to acknowledge if the client disconnected.
                drop(client.send(ServerEvent::Done { id }));
            } else {
                drop(client.send(ServerEvent::Error {
                    id,
                    message,
                    retry_after_secs: None,
                }));
            }
            None
        }
    }
}

pub(super) async fn close_stopped_session(
    sessions: &SessionAgents,
    soft_interrupt_queues: &SessionInterruptQueues,
    client_connections: &RwLock<HashMap<String, ClientConnectionInfo>>,
    session: &str,
) -> anyhow::Result<()> {
    let _slot = tokio::time::timeout(Duration::from_secs(2), sessions.reserve(session))
        .await
        .map_err(|_| anyhow::anyhow!("Timed out reserving stopped session '{session}'"))?;
    let agent = { sessions.get(session).await };
    let mut agent = match agent {
        Some(agent) => Some(
            tokio::time::timeout(Duration::from_secs(2), agent.lock_owned())
                .await
                .map_err(|_| anyhow::anyhow!("Timed out closing stopped session '{session}'"))?,
        ),
        None => None,
    };
    let registered_queue = soft_interrupt_queues.read().await.get(session).cloned();
    let agent_queue = agent.as_ref().map(|agent| agent.soft_interrupt_queue());
    for queue in registered_queue.into_iter().chain(agent_queue) {
        queue
            .lock()
            .map_err(|_| {
                anyhow::anyhow!(
                    "Cannot clear queued work for stopped session '{session}': queue lock poisoned"
                )
            })?
            .clear();
    }
    // mark_closed snapshots the live queue. Empty both sources first,
    // even for an unloaded worker that has only a persisted queue.
    crate::soft_interrupt_store::clear(session)?;
    crate::reminder_queue::cancel(session)?;
    crate::server::live_turn::deferred_wake::cancel_deferred_wakes(session)?;
    if let Some(agent) = agent.as_mut() {
        agent.mark_coordinator_stopped();
    } else if crate::session::session_exists(session) {
        run_blocking_io(|| {
            let mut stored = crate::session::Session::load(session)?;
            if !matches!(stored.status(), crate::session::SessionStatus::Closed) {
                stored.mark_closed_unregistered();
                stored.save()?;
            }
            Ok::<_, anyhow::Error>(())
        })?;
    }
    drop(agent);
    crate::session_env::remove_session_env(session);
    retire_stopped_session_if_unattached(
        sessions,
        soft_interrupt_queues,
        client_connections,
        session,
    )
    .await;
    Ok(())
}
