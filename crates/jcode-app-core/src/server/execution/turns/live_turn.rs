//! Server-initiated ("wake") turns for live sessions.
//!
//! Several server paths start a full conversation turn in a session without
//! that session's client sending a message: swarm DM/broadcast wake delivery,
//! background-task completion wakes, scheduled-task delivery, and post-reload
//! resume. Those turns must keep the same bookkeeping as client-initiated
//! turns, otherwise the swarm member status stays "ready/idle" while the agent
//! is actually streaming and attached TUIs never learn the turn finished.
//!
//! This module is the single shared implementation: it marks the member
//! `running` while the turn streams, flips it back to `ready` (with a
//! completion report) or `failed` at the end, and fans out a terminal
//! `Done`/`Error` event (id 0) so attached clients can settle the externally
//! started turn in their UI.

use super::turn_failover::process_reserved_locked_context_with_server_failover;

#[path = "deferred_wake.rs"]
pub(super) mod deferred_wake;
#[path = "worker_report.rs"]
mod worker_report;
use super::{
    SwarmEvent, SwarmMember, truncate_detail, update_member_status,
    update_member_status_with_report,
};
use crate::agent::Agent;
use crate::protocol::ServerEvent;
pub(super) use crate::wake_store::WakeInput as LiveTurnInput;
use deferred_wake::run_or_defer_wake;

use futures::FutureExt;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use tokio::sync::{Mutex, OwnedMutexGuard, RwLock, broadcast};

use super::SessionAgents;

/// Swarm bookkeeping handles needed to keep member status accurate around a
/// server-initiated turn.
#[derive(Clone)]
pub(super) struct LiveTurnSwarmContext {
    pub members: Arc<RwLock<HashMap<String, SwarmMember>>>,
    pub swarms_by_id: Arc<RwLock<HashMap<String, HashSet<String>>>>,
    pub event_history: Arc<RwLock<VecDeque<SwarmEvent>>>,
    pub event_counter: Arc<AtomicU64>,
    pub event_tx: broadcast::Sender<SwarmEvent>,
    elapsed_review_task: Option<String>,
}

impl LiveTurnSwarmContext {
    pub(super) fn new(
        members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
        swarms_by_id: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
        event_history: &Arc<RwLock<VecDeque<SwarmEvent>>>,
        event_counter: &Arc<AtomicU64>,
        event_tx: &broadcast::Sender<SwarmEvent>,
    ) -> Self {
        Self {
            members: Arc::clone(members),
            swarms_by_id: Arc::clone(swarms_by_id),
            event_history: Arc::clone(event_history),
            event_counter: Arc::clone(event_counter),
            event_tx: event_tx.clone(),
            elapsed_review_task: None,
        }
    }

    pub(super) fn for_elapsed_review(mut self, scope: String) -> Self {
        self.elapsed_review_task = Some(scope);
        self
    }
}

// Match the gateway's complete terminal, not arbitrary 409s or provider text
// quoting it. Tracked native sends may add a continuity fence. Leave that fence
// intact: this receipt can only suppress another timer, never authorize replay.
pub(super) fn hosted_login_denied(error: &anyhow::Error) -> bool {
    const PREFIX: &str = "turn failed (409 Conflict): turn execution or persistence failed: ";
    const UNCONFIRMED: &str = "hosted turn outcome unknown: could not confirm original turn";
    let detail = match error.chain().count() {
        1 => error.to_string(),
        2 if error.to_string() == UNCONFIRMED => error.root_cause().to_string(),
        _ => return false,
    };
    detail.strip_prefix(PREFIX) == Some(jcode_provider_core::recovery::HOSTED_LOGIN_REJECTED)
}

/// How long a wake waits for an agent that holds its lock but runs no turn.
const IDLE_LOCK_GRACE: std::time::Duration = std::time::Duration::from_millis(150);
const IDLE_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(5);

/// Reserve the agent lock for a wake without queueing behind a running turn.
///
/// A client that has only just attached briefly takes the agent lock for its
/// own bootstrap requests (history, catalog, queue refresh). A wake that lands
/// in that window used to see "busy" and fall back to a soft interrupt, which an
/// idle agent never drains, so the wake was lost until the next prompt. The
/// turn registry knows whether a turn really runs: only then is the lock
/// treated as busy at once. Otherwise wait a short, bounded grace period.
async fn lock_idle_agent(
    session_id: &str,
    agent: Arc<tokio::sync::Mutex<Agent>>,
) -> Option<OwnedMutexGuard<Agent>> {
    let deadline = tokio::time::Instant::now() + IDLE_LOCK_GRACE;
    loop {
        if let Ok(guard) = Arc::clone(&agent).try_lock_owned() {
            return Some(guard);
        }
        if crate::turn_cancel_registry::has_active_turn(session_id)
            || tokio::time::Instant::now() >= deadline
        {
            return None;
        }
        tokio::time::sleep(IDLE_LOCK_POLL).await;
    }
}

/// Reserve the live agent for `session_id` when the session has at least one
/// live client attachment and its agent is currently idle.
///
/// The returned guard *is* the reservation: it stays held until the tracked
/// turn finishes, so two concurrent wakes cannot both observe the agent as
/// idle and then serialize behind each other (#1152).
pub(super) async fn idle_live_agent(
    session_id: &str,
    sessions: &SessionAgents,
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
) -> Option<OwnedMutexGuard<Agent>> {
    let agent = super::worker_revive::live_or_revived_agent(session_id, sessions).await?;
    let agent = lock_idle_agent(session_id, agent).await?;
    drivable_agent(session_id, agent, swarm_members, false).await
}

/// Reserve the idle agent for a wake the session asked for itself: the result
/// of its own background `await_members`. Unlike [`idle_live_agent`] it does
/// not need a client attachment, and it restores the session from disk when
/// nothing holds it. A coordinator started by an automation (review-hub)
/// detaches as soon as its first prompt is delivered; without this, its await
/// result sat in a soft-interrupt queue until someone typed into it.
pub(super) async fn requested_wake_agent(
    session_id: &str,
    sessions: &SessionAgents,
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
) -> Option<OwnedMutexGuard<Agent>> {
    if crate::turn_activity::session_is_stopped(session_id) {
        return None;
    }
    let agent = super::worker_revive::live_or_revived_requested_agent(session_id, sessions).await?;
    let agent = lock_idle_agent(session_id, agent).await?;
    drivable_agent(session_id, agent, swarm_members, true).await
}

/// Keep `agent` only if this server may run a turn for it.
async fn drivable_agent(
    session_id: &str,
    agent: OwnedMutexGuard<Agent>,
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    requested: bool,
) -> Option<OwnedMutexGuard<Agent>> {
    // Headless workers never have a client attachment by design, and members
    // restored from disk after a server restart carry a closed placeholder
    // channel. Both are still server-drivable, so they must remain wakeable:
    // otherwise a wake falls back to a soft-interrupt queue that an idle agent
    // never drains, and the worker silently stays idle.
    let can_drive = {
        let members = swarm_members.read().await;
        members
            .get(session_id)
            .map(|member| {
                member.is_headless || !member.event_txs.is_empty() || !member.event_tx.is_closed()
            })
            .unwrap_or(false)
    };
    if !can_drive && !agent.restored_from_idle_unload && !requested {
        return None;
    }
    if agent.session_lease_blocked() {
        return None;
    }
    Some(agent)
}

/// Spawn `message` as a full tracked turn in a live session.
///
/// Mirrors the client-initiated turn lifecycle: the swarm member is marked
/// `running` before the turn starts and `ready` (with a completion report) or
/// `failed` when it finishes. A synthetic terminal `Done { id: 0 }` (or
/// `Error { id: 0, .. }`) is fanned out to attached clients so their UI can
/// finish rendering the externally started turn.
#[cfg(test)]
async fn spawn_tracked_live_turn(
    session_id: &str,
    agent: OwnedMutexGuard<Agent>,
    message: String,
    system_reminder: Option<String>,
    display_role: Option<crate::session::StoredDisplayRole>,
    status_detail: Option<String>,
    swarm: LiveTurnSwarmContext,
) -> bool {
    spawn_tracked_live_turn_with_images(
        session_id,
        agent,
        LiveTurnInput {
            message,
            images: Vec::new(),
            system_reminder,
            // Only server wakes default to a system notice. Mobile sends
            // bypass this wrapper and already fan out a PeerUserMessage.
            display_role: Some(display_role.unwrap_or(crate::session::StoredDisplayRole::System)),
            status_detail,
            report: None,
        },
        swarm,
    )
    .await
}

pub(super) enum LiveTurnError {
    Unavailable,
    // This is not lock contention. Only an explicit input may ask to check
    // the earlier receipt, and only on the runtime that refused admission.
    VerifyHosted(Arc<Mutex<Agent>>),
}

#[cfg(test)]
pub(super) async fn spawn_tracked_live_turn_with_images(
    session_id: &str,
    agent: OwnedMutexGuard<Agent>,
    input: LiveTurnInput,
    swarm: LiveTurnSwarmContext,
) -> bool {
    spawn_live_turn(session_id, agent, input, swarm, None, false).await
}

pub(super) async fn spawn_live_turn(
    session_id: &str,
    agent: OwnedMutexGuard<Agent>,
    input: LiveTurnInput,
    swarm: LiveTurnSwarmContext,
    delivery_id: Option<String>,
    inline_html: bool,
) -> bool {
    spawn_turn(
        session_id,
        agent,
        input,
        swarm,
        delivery_id,
        inline_html,
        None,
    )
    .await
    .is_ok()
}

pub(super) async fn spawn_mobile_turn(
    session_id: &str,
    agent: OwnedMutexGuard<Agent>,
    input: LiveTurnInput,
    swarm: LiveTurnSwarmContext,
    inline_html: bool,
    mobile_command: Option<uuid::Uuid>,
) -> Result<(), LiveTurnError> {
    spawn_turn(
        session_id,
        agent,
        input,
        swarm,
        None,
        inline_html,
        mobile_command,
    )
    .await
}

async fn spawn_turn(
    session_id: &str,
    mut agent: OwnedMutexGuard<Agent>,
    mut input: LiveTurnInput,
    swarm: LiveTurnSwarmContext,
    delivery_id: Option<String>,
    inline_html: bool,
    mobile_command: Option<uuid::Uuid>,
) -> Result<(), LiveTurnError> {
    use jcode_provider_core::recovery::{TurnStop, turn_stop};

    let _admission = crate::runtime_activity::global()
        .try_enter_session(session_id)
        .map_err(|_| LiveTurnError::Unavailable)?;
    if !matches!(agent.cache_pause_status(), Ok(None)) {
        return Err(LiveTurnError::Unavailable);
    }
    let turn_lease = agent.claim_server_turn().map_err(|error| {
        if turn_stop(&error.to_string()) == Some(TurnStop::Unknown) {
            LiveTurnError::VerifyHosted(Arc::clone(OwnedMutexGuard::mutex(&agent)))
        } else {
            LiveTurnError::Unavailable
        }
    })?;
    if swarm
        .members
        .read()
        .await
        .get(session_id)
        .is_some_and(|member| member.report_back_to_session_id.is_some())
    {
        agent.tap_inline_output();
    }
    update_member_status(
        session_id,
        "running",
        input.status_detail.take(),
        &swarm.members,
        &swarm.swarms_by_id,
        Some(&swarm.event_history),
        Some(&swarm.event_counter),
        Some(&swarm.event_tx),
    )
    .await;

    let (fallback, _) = tokio::sync::mpsc::unbounded_channel();
    let events = super::state::TurnEventChannel::new(
        session_id.to_string(),
        Arc::clone(&swarm.members),
        fallback,
        &turn_lease,
    );
    let event_tx = events.sender();
    let session_id = session_id.to_string();
    let (force_handle, force_registration) = futures::future::AbortHandle::new_pair();
    let force_guard = crate::turn_cancel_registry::register_force_stop(&session_id, force_handle);
    crate::runtime_activity::spawn_session(&session_id.clone(), async move {
        let mut force_guard = Some(force_guard);
        let start_message_index = agent.message_count();
        let review = swarm.elapsed_review_task.as_deref().map(|task_id| {
            (
                task_id,
                agent.provider_model_selection_generation(),
                crate::auth::auth_status_generation(),
            )
        });
        let pending_queue = agent.soft_interrupt_queue();
        let outcome = futures::future::Abortable::new(catch_live_turn_panic(async {
            if input.display_role.is_none() && delivery_id.is_none() {
                let turn = super::turn_failover::process_reserved_locked_message_with_server_failover(
                    &mut agent,
                    &turn_lease,
                    &input.message,
                    input.images,
                    input.system_reminder,
                    event_tx.clone(),
                );
                return crate::serverless_client::continuity::with_mobile_command(
                    &session_id,
                    mobile_command,
                    crate::tool::inline_html::ISSUER.scope(inline_html.then(|| session_id.clone()), turn),
                )
                .await;
            };
            process_reserved_locked_context_with_server_failover(
                &mut agent,
                &turn_lease,
                input,
                delivery_id.map(|id| vec![id]),
                event_tx.clone(),
            )
            .await
        }), force_registration).await;
        let aborted = outcome.is_err();
        let (result, stop_reason) = match outcome {
            Ok(result) => result,
            Err(_) => {
                for (id, name) in agent.repair_force_stopped_tools(start_message_index) {
                    let _ = event_tx.send(ServerEvent::ToolDone {
                        memory: None,
                        codemode: None,
                        ask: None,
                        id,
                        name,
                        output: "[Tool stopped by user]".into(),
                        error: Some("stopped by user".into()),
                    });
                }
                agent.finish_force_stopped_transcript_turn();
                let _ = event_tx.send(ServerEvent::TurnStopped {
                    reason: crate::protocol::TurnStopReason::Interrupted,
                    message: "Turn force stopped by user".into(),
                    provider_stop_reason: None,
                });
                let _ = event_tx.send(ServerEvent::Interrupted);
                (Ok(()), crate::protocol::TurnStopReason::Interrupted)
            }
        };
        let completion_report = agent.recent_assistant_output_tail_after(start_message_index);
        let mut reservation = agent;
        let pending = pending_queue.lock().map(|queue| queue.len()).unwrap_or(0);
        if pending > 0 {
            let _ = event_tx.send(ServerEvent::SoftInterruptQueue { pending });
        }
        match result {
            Ok(()) if interrupted_for_reload(&session_id) => {
                // The reload stopped this turn and persisted an intent so the
                // next daemon resumes it. A terminal status here would tell
                // `await_members` the worker finished, and this task keeps
                // running until the exec replaces the process image.
                crate::logging::info(&format!(
                    "Live turn for {session_id} interrupted by reload; leaving status for the recovered turn"
                ));
            }
            Ok(()) => {
                update_member_status_with_report(
                    &session_id,
                    "ready",
                    None,
                    completion_report,
                    &swarm.members,
                    &swarm.swarms_by_id,
                    Some(&swarm.event_history),
                    Some(&swarm.event_counter),
                    Some(&swarm.event_tx),
                )
                .await;
                // A peer can send immediately on Done, even when the model
                // never yielded. Only a forced stop still has cleanup to do.
                if !aborted {
                    drop(force_guard.take());
                }
                let _ = event_tx.send(ServerEvent::Done { id: 0 });
            }
            Err(error) => {
                if let Some((task_id, selection, auth)) = review
                    && reservation.provider_model_selection_generation() == selection
                    && !turn_lease.was_interrupted(&reservation.graceful_shutdown_signal())
                    && reservation.message_count() > start_message_index
                    && hosted_login_denied(&error)
                {
                    reservation.record_elapsed_review_denial(task_id, auth);
                }
                let message = crate::util::format_error_chain(&error);
                if let Err(persist_error) = reservation.persist_turn_error(&message) {
                    crate::logging::error(&format!(
                        "Could not persist failed live turn for {}: {:#}",
                        session_id, persist_error
                    ));
                }
                crate::logging::error(&format!(
                    "Server-initiated turn failed for live session {}: {}",
                    session_id, message
                ));
                update_member_status_with_report(
                    &session_id,
                    "failed",
                    Some(truncate_detail(&error.to_string(), 120)),
                    completion_report,
                    &swarm.members,
                    &swarm.swarms_by_id,
                    Some(&swarm.event_history),
                    Some(&swarm.event_counter),
                    Some(&swarm.event_tx),
                )
                .await;
                // A new send reacting to this failure must be eligible.
                drop(force_guard.take());
                let _ = event_tx.send(ServerEvent::TurnStopped {
                    reason: stop_reason,
                    message: message.clone(),
                    provider_stop_reason: None,
                });
                let _ = event_tx.send(ServerEvent::Error {
                    id: 0,
                    message,
                    retry_after_secs: None,
                });
            }
        }
        drop(reservation);
        events.finish().await;
        // TurnReleased can be the only wake available to a peer. Its
        // dispatcher must no longer see this supervisor as active.
        drop(force_guard);
        drop(turn_lease);
    })
    .map(|_| ())
    .ok_or(LiveTurnError::Unavailable)
}

/// A reload closes admission and persists a recovery intent for every turn it
/// interrupts before it signals them. Both together mean this turn's tail is
/// racing the exec, not reporting a finished turn.
fn interrupted_for_reload(session_id: &str) -> bool {
    crate::turn_activity::global().snapshot().admissions_closed
        && super::reload_recovery::has_pending_for_session(session_id)
}

/// Returns true when a live turn starts or durable deferred delivery owns it.
pub(super) async fn run_live_turn_if_idle(
    session_id: &str,
    message: &str,
    system_reminder: Option<String>,
    sessions: &SessionAgents,
    swarm: LiveTurnSwarmContext,
) -> bool {
    accept_live_wake(
        session_id,
        message,
        system_reminder,
        sessions,
        swarm,
        None,
        false,
    )
    .await
    .unwrap_or_else(|error| {
        crate::logging::error(&format!("Cannot accept wake for {session_id}: {error:#}"));
        false
    })
}

pub(super) async fn accept_live_wake(
    session_id: &str,
    message: &str,
    system_reminder: Option<String>,
    sessions: &SessionAgents,
    swarm: LiveTurnSwarmContext,
    delivery_id: Option<String>,
    forward_images: bool,
) -> anyhow::Result<bool> {
    let mut input = wake_input(message, system_reminder);
    if forward_images {
        input.display_role = Some(crate::session::StoredDisplayRole::Swarm);
    }
    run_or_defer_wake(session_id, input, sessions, swarm, delivery_id).await
}

/// A server-driven wake that may restore an unloaded session without a client
/// attachment, like a session's own await result. Used for a hosted worker's
/// budget decision after its daemon restarted and the live member is gone.
pub(in crate::server) async fn accept_driven_wake(
    session_id: &str,
    message: &str,
    sessions: &SessionAgents,
    swarm: LiveTurnSwarmContext,
    delivery_id: Option<String>,
) -> anyhow::Result<bool> {
    let mut input = wake_input(message, None);
    input.display_role = Some(crate::session::StoredDisplayRole::AutomaticWake(
        jcode_session_types::WakeKind::AwaitResolved.into(),
    ));
    run_or_defer_wake(session_id, input, sessions, swarm, delivery_id).await
}

/// A wake that could not start its own turn because the target's turn is
/// running or closing, and so waits in the target's soft-interrupt queue.
pub(super) struct QueuedWake {
    pub input: LiveTurnInput,
    pub source: jcode_agent_runtime::SoftInterruptSource,
    pub urgent: bool,
    pub delivery_id: String,
}

/// Queue a wake for a worker that could not start a wake turn, usually
/// because its turn is running. The next safe point of that turn injects it,
/// as with every busy wake. A turn that is already closing has no safe point
/// left, and the wake would wait for some unrelated later turn. So once the
/// agent is released, a message that is still queued runs its own wake turn.
/// Both paths hold the agent through the transcript commit and acknowledge
/// the queue entry only after that commit.
pub(super) async fn queue_wake_with_follow_up(
    session_id: &str,
    wake: QueuedWake,
    queues: &super::SessionInterruptQueues,
    sessions: &SessionAgents,
    swarm: LiveTurnSwarmContext,
) -> bool {
    let QueuedWake {
        input,
        source,
        urgent,
        delivery_id,
    } = wake;
    if let Some(queue) = queues.read().await.get(session_id).cloned()
        && queue.lock().is_ok_and(|pending| {
            pending
                .iter()
                .any(|message| message.client_id.as_deref() == Some(delivery_id.as_str()))
        })
    {
        return true;
    }
    let queued = super::session_control::steering_message(
        input.message.clone(),
        Vec::new(),
        urgent,
        source,
        Some(delivery_id.clone()),
    );
    if !super::session_control::queue_message_for_session(session_id, queued, queues, sessions)
        .await
    {
        return false;
    }
    let session_id = session_id.to_owned();
    let sessions = Arc::clone(sessions);
    tokio::spawn(async move {
        let activity = crate::turn_activity::global();
        loop {
            // The old turn's event publisher can hold its lease past the agent lock.
            activity.wait_new_turns_open(&session_id).await;
            activity.wait_until_idle(&session_id).await;
            if crate::turn_activity::session_is_stopped(&session_id) {
                return;
            }
            if activity.admissions_closed() {
                if let Err(error) = deferred_wake::defer_wake(
                    &session_id,
                    input,
                    &sessions,
                    swarm,
                    Some(delivery_id),
                ) {
                    crate::logging::error(&format!(
                        "Cannot defer image wake for {session_id}: {error:#}"
                    ));
                }
                return;
            }
            if let Some(agent) =
                super::worker_revive::live_or_revived_agent(&session_id, &sessions).await
            {
                let Some(agent) =
                    drivable_agent(&session_id, agent.lock_owned().await, &swarm.members, false)
                        .await
                else {
                    return;
                };
                if !agent.has_queued_soft_interrupt(&delivery_id) {
                    agent.restore_persisted_soft_interrupts();
                }
                if !agent.has_queued_soft_interrupt(&delivery_id)
                    || spawn_live_turn(
                        &session_id,
                        agent,
                        input.clone(),
                        swarm.clone(),
                        Some(delivery_id.clone()),
                        false,
                    )
                    .await
                {
                    return;
                }
            } else if !activity.admissions_closed() {
                return;
            }
            // Another start or a replacement may have won after the idle check.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    });
    true
}

pub(super) async fn accept_automatic_wake(
    session_id: &str,
    kind: jcode_session_types::WakeKind,
    message: &str,
    system_reminder: Option<String>,
    sessions: &SessionAgents,
    swarm: LiveTurnSwarmContext,
    delivery_id: Option<String>,
) -> anyhow::Result<bool> {
    let mut input = wake_input(message, system_reminder);
    input.display_role = Some(crate::session::StoredDisplayRole::AutomaticWake(
        kind.into(),
    ));
    run_or_defer_wake(session_id, input, sessions, swarm, delivery_id).await
}

/// A worker's terminal report. The typed meta, when present, names the report
/// so a retry or a restart replay settles against the same receipt.
pub(super) async fn accept_worker_report(
    session_id: &str,
    report: &crate::bus::SwarmWorkerReported,
    system_reminder: String,
    sessions: &SessionAgents,
    swarm: LiveTurnSwarmContext,
) -> anyhow::Result<bool> {
    let mut input = wake_input(&report.notification, Some(system_reminder));
    input.display_role = Some(crate::session::StoredDisplayRole::AutomaticWake(
        jcode_session_types::WakeKind::WorkerReported.into(),
    ));
    input.report = report.meta.clone();
    let delivery_id = report
        .meta
        .as_ref()
        .map(crate::bus::WorkerReportMeta::delivery_id);
    run_or_defer_wake(session_id, input, sessions, swarm, delivery_id).await
}

pub(super) fn wake_input(message: &str, system_reminder: Option<String>) -> LiveTurnInput {
    LiveTurnInput {
        message: message.to_owned(),
        images: Vec::new(),
        system_reminder,
        display_role: Some(crate::session::StoredDisplayRole::System),
        status_detail: Some(truncate_detail(message, 120)).filter(|detail| !detail.is_empty()),
        report: None,
    }
}

/// Catch only unwind panics. A killed process cannot emit a trustworthy event.
async fn catch_live_turn_panic<F>(turn: F) -> (anyhow::Result<()>, crate::protocol::TurnStopReason)
where
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    use crate::protocol::TurnStopReason;
    match std::panic::AssertUnwindSafe(turn).catch_unwind().await {
        Ok(result) => (result, TurnStopReason::Failure),
        Err(payload) => {
            let message = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .unwrap_or("unknown panic");
            (
                Err(anyhow::anyhow!("Processing task panicked: {}", message)),
                TurnStopReason::Crash,
            )
        }
    }
}

#[cfg(test)]
mod stop_reason_tests {
    use super::catch_live_turn_panic;
    use crate::protocol::TurnStopReason;

    #[tokio::test]
    async fn abnormal_stop_classifies_panics_without_parsing_error_strings() {
        let (result, reason) = catch_live_turn_panic(async { panic!("provider exploded") }).await;
        assert_eq!(reason, TurnStopReason::Crash);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("provider exploded")
        );
        let (result, reason) = catch_live_turn_panic(async {
            Err(anyhow::anyhow!(
                "Processing task panicked: just provider text"
            ))
        })
        .await;
        assert_eq!(reason, TurnStopReason::Failure);
        assert!(result.is_err());
        assert!(catch_live_turn_panic(async { Ok(()) }).await.0.is_ok());
    }
}

#[cfg(test)]
#[path = "../../services/background/live_context_tests.rs"]
mod context_tests;

#[cfg(test)]
mod durable_error_tests {
    use super::*;
    use crate::message::{Message, ToolDefinition};
    use crate::provider::{EventStream, Provider};
    use crate::session::Session;
    use crate::tool::Registry;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc;

    const FAILURE: &str = "invalid_request_error: No tool call found for function call output with call_id call_missing";

    #[derive(Default)]
    struct FailingProvider(AtomicU64);

    #[async_trait::async_trait]
    impl Provider for FailingProvider {
        async fn complete(
            &self,
            _: &[Message],
            _: &[ToolDefinition],
            _: &str,
            _: Option<&str>,
        ) -> anyhow::Result<EventStream> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(anyhow::anyhow!(FAILURE).context("mock HTTP 400"))
        }

        fn name(&self) -> &str {
            "mock"
        }

        fn fork(&self) -> Arc<dyn Provider> {
            Arc::new(Self::default())
        }
    }

    #[tokio::test]
    async fn failed_wake_error_is_durable_before_live_terminal_event() {
        check_failed_wake(false).await;
    }

    #[tokio::test]
    async fn durable_image_wake_records_the_delivery_receipt() {
        check_failed_wake(true).await;
    }

    #[allow(clippy::await_holding_lock)]
    async fn check_failed_wake(with_image: bool) {
        const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEklEQVR4nGMQmKAwQUCBAUIBABXOAwEi9/aDAAAAAElFTkSuQmCC";
        const DELIVERY_ID: &str = "image_delivery";
        let _lock = crate::storage::lock_test_env();
        let home = tempfile::tempdir().unwrap();
        struct RestoreHome(Option<std::ffi::OsString>);
        impl Drop for RestoreHome {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => crate::env::set_var("JCODE_HOME", value),
                    None => crate::env::remove_var("JCODE_HOME"),
                }
            }
        }
        let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
        crate::env::set_var("JCODE_HOME", home.path());
        let provider = Arc::new(FailingProvider::default());
        let mut agent = Agent::new(provider.clone(), Registry::empty());
        agent.set_memory_enabled(false);
        let session_id = agent.session_id().to_string();
        let agent = Arc::new(Mutex::new(agent));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let member = SwarmMember {
            session_id: session_id.clone(),
            event_tx,
            event_txs: HashMap::new(),
            working_dir: None,
            swarm_id: None,
            swarm_enabled: true,
            status: "ready".into(),
            detail: None,
            friendly_name: Some("failing-worker".into()),
            report_back_to_session_id: None,
            latest_completion_report: None,
            role: "agent".into(),
            joined_at: Instant::now(),
            last_status_change: Instant::now(),
            is_headless: true,
            output_tail: None,
            todo_progress: None,
            todo_items: Vec::new(),
            runtime: crate::protocol::SwarmMemberRuntime::default(),
            task_label: None,
        };
        let members = Arc::new(RwLock::new(HashMap::from([(session_id.clone(), member)])));
        let swarms_by_id = Arc::new(RwLock::new(HashMap::new()));
        let event_history = Arc::new(RwLock::new(VecDeque::new()));
        let event_counter = Arc::new(AtomicU64::new(0));
        let (swarm_event_tx, _) = broadcast::channel(16);
        let swarm = LiveTurnSwarmContext::new(
            &members,
            &swarms_by_id,
            &event_history,
            &event_counter,
            &swarm_event_tx,
        );
        let accepted = agent.lock().await.claim_server_turn().unwrap();
        assert!(
            !spawn_tracked_live_turn(
                &session_id,
                agent.clone().lock_owned().await,
                "must not compete".into(),
                None,
                Some(crate::session::StoredDisplayRole::System),
                None,
                swarm.clone(),
            )
            .await,
            "system display-role path must respect the accepted turn"
        );
        assert_eq!(provider.0.load(Ordering::SeqCst), 0);
        drop(accepted);
        let mut input = wake_input("wake worker", None);
        if with_image {
            input.images.push(("image/png".into(), PNG.into()));
        }
        assert!(
            spawn_live_turn(
                &session_id,
                agent.clone().lock_owned().await,
                input,
                swarm,
                with_image.then(|| DELIVERY_ID.to_owned()),
                false,
            )
            .await
        );

        let mut stopped = false;
        let mut wake_entries = 0;
        let check_wake_text = |content: &str| {
            if with_image {
                assert!(content.starts_with("wake worker"));
            } else {
                assert_eq!(content, "wake worker");
            }
        };
        let error_message = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = event_rx.recv().await.expect("live turn event stream");
                let payload = match event {
                    ServerEvent::TurnEvent { event, .. } => *event,
                    event => event,
                };
                match payload {
                    ServerEvent::SoftInterruptInjected {
                        content,
                        display_role,
                        client_ids,
                        ..
                    } => {
                        check_wake_text(&content);
                        assert_eq!(display_role.as_deref(), Some("system"));
                        assert!(!stopped, "input delivery must precede terminal events");
                        if !with_image || client_ids.iter().any(|id| id == DELIVERY_ID) {
                            wake_entries += 1;
                        }
                    }
                    ServerEvent::TurnStopped {
                        reason, message, ..
                    } => {
                        assert_eq!(reason, crate::protocol::TurnStopReason::Failure);
                        assert!(message.contains(FAILURE));
                        stopped = true;
                    }
                    ServerEvent::Error { id, message, .. } => {
                        assert_eq!(id, 0);
                        break message;
                    }
                    ServerEvent::Done { .. } => panic!("failed live turn emitted Done"),
                    _ => {}
                }
            }
        })
        .await
        .expect("failed live turn must terminate");
        assert!(stopped);
        assert!(!crate::turn_cancel_registry::turn_in_progress(&session_id));
        assert_eq!(wake_entries, 1);
        assert_eq!(error_message, format!("mock HTTP 400: {FAILURE}"));
        assert_eq!(provider.0.load(Ordering::SeqCst), 1);
        assert_eq!(members.read().await[&session_id].status, "failed");

        // Loading as soon as Error arrives must already show the error. This
        // exercises the actual spawn path, not only the persistence helper.
        let loaded = Session::load(&session_id).unwrap();
        if with_image {
            assert!(deferred_wake::has_receipt(loaded.iter_messages(), DELIVERY_ID).unwrap());
            assert!(loaded.iter_messages().any(|message| {
                message.content.iter().any(|block| {
                matches!(block, crate::message::ContentBlock::Image { data, .. } if data == PNG)
            })
            }));
        }
        assert_eq!(loaded.replay_events().len(), 1);
        assert!(
            !serde_json::to_string(&loaded.cloned_messages())
                .unwrap()
                .contains(FAILURE)
        );
        let history = crate::session::render_messages(&loaded);
        let failure = history
            .iter()
            .position(|message| message.role == "error")
            .unwrap();
        assert_eq!(history[failure].content, error_message);
        check_wake_text(&history[failure - 1].content);
        assert_eq!(
            history
                .iter()
                .filter(|message| message.role == "error")
                .count(),
            1
        );
        drop(agent.lock().await);
    }
}
