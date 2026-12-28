use super::live_turn::{LiveTurnSwarmContext, idle_live_agent, spawn_live_turn, wake_input};
use crate::reminder_queue::{self as store, Queue, interval_ms, remove_subject, scan_queues};
use crate::server::{ServerHandles, SessionAgents};
use crate::todo::await_dependency::now_unix_ms as now_ms;
use jcode_session_types::{StoredDisplayRole, WakeKind};
use std::time::Duration;

const RELOAD_GRACE_MS: u64 = 2_000;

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
    tokio::spawn(run(sessions, swarm, shutdown, interval, backstop));
}

pub(super) async fn run(
    sessions: SessionAgents,
    swarm: LiveTurnSwarmContext,
    shutdown: tokio_util::sync::CancellationToken,
    interval: u64,
    backstop: Option<u64>,
) {
    let startup = now_ms();
    let grace_ends = startup.saturating_add(RELOAD_GRACE_MS);
    loop {
        let mut delay: Option<u64> = None;
        for (session, queue) in scan_queues() {
            let now = now_ms();
            let deadline = if queue.deadline() <= startup {
                grace_ends
            } else {
                queue.deadline()
            };
            let next = if deadline <= now {
                let active_turn = crate::turn_cancel_registry::has_active_turn(&session);
                if flush(&session, queue, &sessions, &swarm, now, interval, backstop).await {
                    interval
                } else if active_turn || crate::turn_cancel_registry::has_active_turn(&session) {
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
    let pending = queue.prepare(session, now, backstop, |task| {
        crate::background::global().is_still_stalled(task)
    });
    if pending.needs_turn() {
        // An external operator owns turn scheduling, so it needs no local agent.
        let external =
            crate::config::config().server.wake_mode == crate::config::WakeMode::External;
        let agent = if external {
            None
        } else {
            let Some(agent) = idle_live_agent(session, sessions, &swarm.members).await else {
                return false;
            };
            Some(agent)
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
        let delivered = match agent {
            None => {
                crate::server::background_tasks::emit_external_wake(
                    session,
                    "reminder_digest",
                    &message,
                    &swarm.members,
                )
                .await
            }
            Some(agent) => {
                let elapsed_review = if kinds.iter().eq([WakeKind::BackgroundElapsed]) {
                    let scope = pending
                        .elapsed_review_tasks()
                        .collect::<Vec<_>>()
                        .join("\0");
                    (!scope.is_empty()).then_some(scope)
                } else {
                    None
                };
                if elapsed_review
                    .as_deref()
                    .is_some_and(|scope| agent.elapsed_review_denied(scope))
                {
                    pending.acknowledge(session, interval);
                    return true;
                }
                let swarm = match elapsed_review {
                    Some(scope) => swarm.clone().for_elapsed_review(scope),
                    None => swarm.clone(),
                };
                let mut input = wake_input(&message, None);
                input.display_role = Some(StoredDisplayRole::AutomaticWake(kinds));
                spawn_live_turn(session, agent, input, swarm, None, false).await
            }
        };
        if !delivered {
            return false;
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
