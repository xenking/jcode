use super::live_turn::{LiveTurnSwarmContext, idle_live_agent, spawn_live_turn, wake_input};
use crate::server::{ServerHandles, SessionAgents};
use crate::todo::await_dependency::now_unix_ms as now_ms;
use crate::wake_store::reminders::{
    self as store, Queue, interval_ms, remove_subject, scan_queues,
};
use jcode_session_types::StoredDisplayRole;
use std::time::Duration;

pub(in crate::server) fn start(
    handles: &ServerHandles,
    shutdown: tokio_util::sync::CancellationToken,
) {
    let Some(interval) = interval_ms() else {
        return;
    };
    let backstop = crate::config::config().server.reminder_backstop_minutes;
    let backstop = (backstop > 0).then(|| backstop.saturating_mul(60_000));
    let sessions = handles.sessions.clone();
    let swarm = LiveTurnSwarmContext::new(
        &handles.swarm_state.members,
        &handles.swarm_state.swarms_by_id,
        &handles.event_history,
        &handles.event_counter,
        &handles.swarm_event_tx,
    );
    tokio::spawn(async move {
        // An overdue persisted queue waits a fresh interval on daemon reload.
        let startup = now_ms();
        let mut startup_deadlines = scan_queues()
            .into_iter()
            .filter_map(|(id, queue)| (queue.deadline() <= startup).then_some(id))
            .collect::<std::collections::HashSet<_>>();
        loop {
            let mut delay: Option<u64> = None;
            for (session, queue) in scan_queues() {
                let now = now_ms();
                let deadline = if startup_deadlines.contains(&session) {
                    queue.deadline().max(startup.saturating_add(interval))
                } else {
                    queue.deadline()
                };
                let next = if deadline <= now {
                    startup_deadlines.remove(&session);
                    if flush(&session, queue, &sessions, &swarm, now, interval, backstop).await {
                        interval
                    } else if crate::turn_cancel_registry::has_active_turn(&session) {
                        1_000
                    } else {
                        30_000
                    }
                } else {
                    deadline - now
                };
                delay = Some(delay.map_or(next, |delay| delay.min(next)));
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = store::changed() => {},
                _ = async {
                    match delay {
                        Some(delay) => tokio::time::sleep(Duration::from_millis(delay)).await,
                        None => std::future::pending().await,
                    }
                } => {},
            }
        }
    });
}

async fn flush(
    session: &str,
    queue: Queue,
    sessions: &SessionAgents,
    swarm: &LiveTurnSwarmContext,
    now: u64,
    interval: u64,
    backstop: Option<u64>,
) -> bool {
    let pending = queue.prepare(session, now, backstop, |worker| {
        crate::server::swarm_watchdog::stalled_for_secs(worker).is_some()
    });
    if pending.needs_turn() {
        let Some(agent) = idle_live_agent(session, sessions, &swarm.members).await else {
            return false;
        };
        // An owner/completion turn may have reset the deadline while we waited for admission.
        let (kinds, message, long_review) = match pending.message_if_due(session) {
            Ok(Some(message)) => message,
            Ok(None) => return false,
            Err(error) => {
                crate::logging::debug(&format!(
                    "Cannot recheck reminders for {session}: {error:#}"
                ));
                return true;
            }
        };
        if crate::config::config().server.wake_mode == crate::config::WakeMode::External {
            drop(agent);
            if !crate::server::background_tasks::emit_external_wake(
                session,
                "reminder_digest",
                &message,
                &swarm.members,
            )
            .await
            {
                return false;
            }
        } else {
            let mut input = wake_input(&message, None);
            input.display_role = Some(StoredDisplayRole::AutomaticWake(kinds));
            if !spawn_live_turn(session, agent, input, swarm.clone(), None).await {
                return false;
            }
        }
        if long_review {
            if let Err(error) = crate::todo::take_long_session_review_if_due(session) {
                crate::logging::warn(&format!(
                    "Cannot mark long-session review delivered for {session}: {error:#}"
                ));
            }
            remove_subject(session, "todo-review");
        }
    }
    pending.acknowledge(session, interval);
    true
}

#[cfg(test)]
pub(in crate::server) fn deadline(session: &str) -> Option<u64> {
    store::load_for_test(session)
        .ok()
        .map(|queue| queue.deadline())
}

#[cfg(test)]
pub(in crate::server) async fn flush_at(
    session: &str,
    sessions: &SessionAgents,
    swarm: &LiveTurnSwarmContext,
    now: u64,
) -> bool {
    let queue = store::load_for_test(session).unwrap();
    now >= queue.deadline()
        && flush(
            session,
            queue,
            sessions,
            swarm,
            now,
            900_000,
            Some(7_200_000),
        )
        .await
}
