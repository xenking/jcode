use super::{
    ClientConnectionInfo, ClientDebugState, FileTouchService, SessionInterruptQueues, SwarmEvent,
    SwarmEventType, SwarmMember, VersionedPlan, record_swarm_event, remove_background_tool_signal,
    remove_session_channel_subscriptions, remove_session_from_swarm,
    remove_session_interrupt_queue, unregister_session_event_sender, update_member_status,
};
#[cfg(test)]
use crate::agent::Agent;
use anyhow::Result;
use jcode_agent_runtime::InterruptSignal;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{RwLock, broadcast, mpsc};

use super::SessionAgents;
type ChannelSubscriptions = Arc<RwLock<HashMap<String, HashMap<String, HashSet<String>>>>>;

/// Drop every editing hold this connection owns, keeping the prompts queued.
async fn release_editing_holds(
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    soft_interrupt_queues: &SessionInterruptQueues,
    session_id: &str,
    connection_id: &str,
) {
    let queue = soft_interrupt_queues.read().await.get(session_id).cloned();
    let Some(queue) = queue else {
        return;
    };
    if !crate::incoming_message::release_edits(session_id, &queue, connection_id) {
        return;
    }
    // A stopped or busy turn will not dispatch. Its peers still need to
    // see that the editor left and can take over the same prompt.
    if let Ok(prompts) = super::SessionControlHandle::queue_snapshot(&queue) {
        super::state::fanout_peer_client_event(
            swarm_members,
            session_id,
            connection_id,
            crate::protocol::ServerEvent::QueuedPrompts { id: 0, prompts },
        )
        .await;
    }
    crate::bus::Bus::global().publish(crate::bus::BusEvent::TurnReleased(session_id.to_owned()));
}

/// A sleeping observer holds the hosted session's OS lock until its next poll,
/// which stops an immediate reopen from watching the same turn. A reader that
/// an in-flight check has borrowed stays with that check.
fn release_hosted_reader(agent: &crate::agent::Agent) {
    if let Some(watch) = agent.hosted_watch.upgrade()
        && let Ok(mut reader) = watch.try_lock()
    {
        reader.take();
    }
}

const RELOAD_DISCONNECT_MARKER_MAX_AGE: Duration = Duration::from_secs(30);
pub(super) const IDLE_RECONNECT_GRACE: Duration = Duration::from_secs(30);

// The last registered event sender remains on the member after it detaches.
// It is therefore also an ownership witness: an old grace timer must not
// remove a successor's session even if that successor has disconnected again.
//
// A connection can also disconnect before its subscribe registered a swarm
// member at all (e.g. the window closed while subscribe was in flight). In
// that case an absent member is the original state, not evidence of a
// successor. Treating it as replaced made the grace loop return early and
// skip destructive cleanup, leaking the live Agent for the server's lifetime.
async fn attachment_was_replaced(
    members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    session_id: &str,
    original: &mpsc::UnboundedSender<crate::protocol::ServerEvent>,
    originally_registered: bool,
) -> bool {
    match members.read().await.get(session_id) {
        Some(member) => !member.event_tx.same_channel(original),
        None => originally_registered,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisconnectDisposition {
    Closed,
    Crashed,
    Reloading,
}

fn disconnect_disposition(disconnected_while_processing: bool) -> DisconnectDisposition {
    if !disconnected_while_processing {
        return DisconnectDisposition::Closed;
    }

    if crate::server::reload_marker_active(RELOAD_DISCONNECT_MARKER_MAX_AGE) {
        DisconnectDisposition::Reloading
    } else {
        DisconnectDisposition::Crashed
    }
}

fn disconnected_while_processing(
    client_is_processing: bool,
    processing_task: Option<&tokio::task::JoinHandle<()>>,
) -> bool {
    processing_task
        .map(|handle| !handle.is_finished())
        .unwrap_or(client_is_processing)
}

/// Capture EOF before agent cleanup, including turns retained after disconnect.
/// Explicit protocol Detach does not call this. Serializes with resume claims,
/// and removing the connection makes repeated cleanup idempotent.
pub(super) async fn record_transport_closed(
    session_id: &str,
    connection_id: &str,
    client_connections: &Arc<RwLock<HashMap<String, ClientConnectionInfo>>>,
) {
    let mut connections = client_connections.write().await;
    let removed = connections.remove(connection_id);
    if removed.is_some_and(|info| info.session_id == session_id)
        && !connections
            .values()
            .any(|info| info.session_id == session_id)
        && !crate::server::reload_marker_active(RELOAD_DISCONNECT_MARKER_MAX_AGE)
    {
        crate::session::record_window_closed(session_id);
    }
}

/// Release transport-owned state without changing the live session or turn.
pub(super) async fn detach_client_attachment(
    session_id: &str,
    connection_id: &str,
    debug_id: &str,
    client_connections: &Arc<RwLock<HashMap<String, ClientConnectionInfo>>>,
    client_debug_state: &Arc<RwLock<ClientDebugState>>,
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
) {
    client_debug_state.write().await.unregister(debug_id);
    client_connections.write().await.remove(connection_id);
    unregister_session_event_sender(swarm_members, session_id, connection_id).await;
}

#[expect(
    clippy::too_many_arguments,
    reason = "disconnect cleanup updates sessions, swarms, files, channels, debug state, and shutdown signals together"
)]
/// Returns the event task when a successor needs this lifecycle to finish its turn.
pub(super) async fn cleanup_client_connection(
    sessions: &SessionAgents,
    client_session_id: &str,
    client_is_processing: bool,
    continue_on_disconnect: bool,
    processing_task: &mut Option<tokio::task::JoinHandle<()>>,
    event_handle: tokio::task::JoinHandle<()>,
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    swarms_by_id: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    swarm_coordinators: &Arc<RwLock<HashMap<String, String>>>,
    swarm_plans: &Arc<RwLock<HashMap<String, VersionedPlan>>>,
    file_touch: &FileTouchService,
    channel_subscriptions: &ChannelSubscriptions,
    channel_subscriptions_by_session: &ChannelSubscriptions,
    client_debug_state: &Arc<RwLock<ClientDebugState>>,
    client_debug_id: &str,
    client_connections: &Arc<RwLock<HashMap<String, ClientConnectionInfo>>>,
    client_connection_id: &str,
    shutdown_signals: &Arc<RwLock<HashMap<String, InterruptSignal>>>,
    soft_interrupt_queues: &SessionInterruptQueues,
    event_history: &Arc<RwLock<std::collections::VecDeque<SwarmEvent>>>,
    event_counter: &Arc<std::sync::atomic::AtomicU64>,
    swarm_event_tx: &broadcast::Sender<SwarmEvent>,
    client_event_tx: &mpsc::UnboundedSender<crate::protocol::ServerEvent>,
    idle_reconnect_grace: Duration,
) -> Result<Option<tokio::task::JoinHandle<()>>> {
    let disposition = disconnect_disposition(disconnected_while_processing(
        client_is_processing,
        processing_task.as_ref(),
    ));
    let allow_reconnect = if disposition == DisconnectDisposition::Closed
        && !crate::session::session_exists(client_session_id)
    {
        let agent = sessions.get(client_session_id).await;
        agent.is_some_and(|agent| {
            agent
                .try_lock()
                .is_ok_and(|agent| agent.visible_conversation_message_count() == 0)
        })
    } else {
        false
    };
    if disposition == DisconnectDisposition::Closed {
        crate::agents_status::session_closed(client_session_id);
    }
    let (originally_registered, server_owned_worker) = {
        let members = swarm_members.read().await;
        let member = members.get(client_session_id);
        (
            member.is_some(),
            member.is_some_and(|member| member.is_headless),
        )
    };

    record_transport_closed(client_session_id, client_connection_id, client_connections).await;

    detach_client_attachment(
        client_session_id,
        client_connection_id,
        client_debug_id,
        client_connections,
        client_debug_state,
        swarm_members,
    )
    .await;

    // A connection that dropped while editing a queued prompt must not strand
    // it: release the hold so the queue can deliver it again.
    release_editing_holds(
        swarm_members,
        soft_interrupt_queues,
        client_session_id,
        client_connection_id,
    )
    .await;

    // A headless swarm worker is driven by the server, not by whoever is
    // viewing it. A Desktop/TUI viewer closing must only release its own
    // transport; tearing the worker down here stopped it mid-turn and dropped
    // it from its swarm, so the coordinator lost the worker for good.
    // A turn this connection did not start (reload recovery, swarm wake,
    // server failover) is owned by the server, like a headless worker's. Its
    // Agent must stay published: unpublishing it while the turn holds the only
    // strong handle made every reattach fail with "still has a runtime owner"
    // until the turn ended.
    let server_owned_turn = processing_task
        .as_ref()
        .is_none_or(|task| task.is_finished())
        && sessions
            .turn_observer(client_session_id)
            .is_some_and(|observer| observer.snapshot().1.is_some());
    let viewer = sessions.get(client_session_id).await.is_some_and(|agent| {
        agent
            .try_lock()
            .is_ok_and(|agent| agent.is_attached_for_view())
    });
    let stopped = crate::turn_activity::session_is_stopped(client_session_id);
    if stopped {
        let _slot = sessions.reserve(client_session_id).await;
        // Only retire an Agent that Stop has already closed. If cleanup arrives
        // sooner, Stop still needs the Agent to persist and clear its work.
        if let Some(agent) = sessions.get(client_session_id).await
            && tokio::time::timeout(Duration::from_secs(2), async {
                agent.lock().await.is_closed()
            })
            .await
            .is_ok_and(|closed| closed)
        {
            super::retire_stopped_session_if_unattached(
                sessions,
                soft_interrupt_queues,
                client_connections,
                client_session_id,
            )
            .await;
        }
    }
    if continue_on_disconnect || server_owned_worker || server_owned_turn || viewer || stopped {
        // Remote continuation is a session lifetime policy, not merely a
        // promise to finish the current turn. Idle coordinators must remain
        // addressable for worker reports and future wake turns after EOF.
        // Only transport-owned state was released above.
        if processing_task.is_some() {
            return Ok(Some(event_handle));
        }
        if viewer {
            let connections = client_connections.read().await;
            if !connections
                .values()
                .any(|info| info.session_id == client_session_id)
                && let Some(agent) = sessions.get(client_session_id).await
                && let Ok(agent) = agent.try_lock()
            {
                release_hosted_reader(&agent);
            }
        }
        event_handle.abort();
        return Ok(None);
    }

    // A client is a view onto a session, not the owner of its work. Closing or
    // reopening a Desktop panel, quitting the app or losing the socket in the
    // middle of a turn must not cancel that turn. Hand the live task back to
    // the lifecycle: it awaits the turn, records its completion, delivers
    // queued prompts and only then runs ordinary (non-crash) cleanup. The Agent
    // stays published meanwhile, so a reconnecting client attaches to the
    // running turn. Only a daemon reload, which ends the process anyway,
    // still interrupts it (mizaru, 2026-12-10 15:54).
    if disposition == DisconnectDisposition::Crashed
        && processing_task
            .as_ref()
            .is_some_and(|task| !task.is_finished())
    {
        crate::logging::info(&format!(
            "Client disconnected mid-turn; keeping the turn running for session {}",
            client_session_id
        ));
        return Ok(Some(event_handle));
    }

    if allow_reconnect {
        // Empty roots intentionally have no snapshot. A replacement UI/SDK
        // connection needs a bounded opportunity to reclaim the live Agent,
        // without creating history entries for every briefly opened panel.
        // No registry or agent lock is held across the wait. Processing/crash
        // cleanup never enters this path.
        event_handle.abort();
        crate::logging::info(&format!(
            "Retaining idle unsaved session {} for reconnect grace",
            client_session_id
        ));
        let deadline = tokio::time::Instant::now() + idle_reconnect_grace;
        loop {
            if attachment_was_replaced(
                swarm_members,
                client_session_id,
                client_event_tx,
                originally_registered,
            )
            .await
                || client_connections
                    .read()
                    .await
                    .values()
                    .any(|info| info.session_id == client_session_id)
            {
                return Ok(None);
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep_until(std::cmp::min(
                deadline,
                tokio::time::Instant::now() + Duration::from_millis(25),
            ))
            .await;
        }
    }

    tokio::task::yield_now().await;

    // Resume claims use this same lock before accessing the sessions map.
    // Keep it through destructive cleanup so a successor cannot be claimed
    // between the check and session/status/control-handle removal.
    let connections = client_connections.write().await;
    let successor_connected = connections
        .values()
        .any(|info| info.session_id == client_session_id);
    if successor_connected
        || (allow_reconnect
            && attachment_was_replaced(
                swarm_members,
                client_session_id,
                client_event_tx,
                originally_registered,
            )
            .await)
    {
        crate::logging::info(&format!(
            "Skipping destructive disconnect cleanup for {} because another client is still attached",
            client_session_id
        ));
        // The lifecycle, not the socket, owns completion bookkeeping. Return
        // its writer handle so it can retain and await the task using the same
        // continuation path as an explicitly detached remote turn. Merely
        // dropping the JoinHandle here would lose completion/status handling.
        if processing_task.is_some() {
            return Ok(Some(event_handle));
        }
        event_handle.abort();
        return Ok(None);
    }

    // A live processing task owns the agent mutex. Abort it before trying to
    // persist the disconnect disposition; otherwise cleanup waits two seconds,
    // times out, and leaves the durable session `Active` precisely when an
    // interrupted desktop turn must become `Crashed`.
    if let Some(handle) = processing_task.take() {
        handle.abort();
    }

    {
        crate::session::remove_reload_handoff(client_session_id);
        if let Some(agent_arc) = super::remove_session_entry(sessions, client_session_id).await {
            let lock_result =
                tokio::time::timeout(std::time::Duration::from_secs(2), agent_arc.lock()).await;

            match lock_result {
                Ok(mut agent) => {
                    release_hosted_reader(&agent);
                    agent.finish_concurrency_tracking_in_background();
                    match disposition {
                        DisconnectDisposition::Closed => {
                            agent.mark_closed();
                        }
                        DisconnectDisposition::Reloading => {
                            agent.mark_crashed(Some(
                                "Server reload interrupted processing".to_string(),
                            ));
                        }
                        DisconnectDisposition::Crashed => {
                            agent.mark_crashed(Some(
                                "Client disconnected while processing".to_string(),
                            ));
                        }
                    }

                    let memory_enabled = agent.memory_enabled()
                        && !crate::agent::Agent::read_session(&agent, |session| {
                            session.is_hidden_side_question()
                        });
                    // A reload disconnects every session at once; each would pay a sidecar call for a
                    // transcript that the reconnected session extracts later (upstream #2402).
                    let transcript = if memory_enabled
                        && disposition != DisconnectDisposition::Reloading
                        && !crate::server::reload_marker_active(RELOAD_DISCONNECT_MARKER_MAX_AGE)
                    {
                        Some(agent.build_transcript_for_extraction())
                    } else {
                        None
                    };
                    let sid = client_session_id.to_string();
                    let working_dir = agent.working_dir().map(|dir| dir.to_string());
                    drop(agent);
                    let event = match disposition {
                        DisconnectDisposition::Closed => {
                            crate::runtime_memory_log::RuntimeMemoryLogEvent::new(
                                "session_closed",
                                "client_disconnected",
                            )
                        }
                        DisconnectDisposition::Crashed => {
                            crate::runtime_memory_log::RuntimeMemoryLogEvent::new(
                                "session_crashed",
                                "client_disconnected_while_processing",
                            )
                        }
                        DisconnectDisposition::Reloading => {
                            crate::runtime_memory_log::RuntimeMemoryLogEvent::new(
                                "session_reloading",
                                "server_reload_disconnect",
                            )
                        }
                    }
                    .with_session_id(sid.clone())
                    .force_attribution();
                    crate::runtime_memory_log::emit_event(event);
                    if let Some(transcript) = transcript {
                        crate::memory_agent::trigger_final_extraction_with_dir(
                            transcript,
                            sid,
                            working_dir,
                        );
                    }
                }
                Err(_) => {
                    crate::logging::warn(&format!(
                        "Session {} cleanup timed out waiting for agent lock (stuck task); skipping graceful shutdown",
                        client_session_id
                    ));
                }
            }
        }
    }

    {
        let (status, detail) = match disposition {
            DisconnectDisposition::Closed => ("stopped", Some("disconnected".to_string())),
            DisconnectDisposition::Crashed => {
                ("crashed", Some("disconnect while running".to_string()))
            }
            DisconnectDisposition::Reloading => {
                ("stopped", Some("server reload in progress".to_string()))
            }
        };
        update_member_status(
            client_session_id,
            status,
            detail,
            swarm_members,
            swarms_by_id,
            Some(event_history),
            Some(event_counter),
            Some(swarm_event_tx),
        )
        .await;

        let (swarm_id, removed_name) = {
            let mut members = swarm_members.write().await;
            if let Some(member) = members.remove(client_session_id) {
                (member.swarm_id, member.friendly_name)
            } else {
                (None, None)
            }
        };
        crate::session_metrics::forget(client_session_id);
        super::live_status::forget(client_session_id);
        crate::session_effort::forget_session_effort(client_session_id);

        if let Some(ref swarm_id) = swarm_id {
            let departed_status = match disposition {
                DisconnectDisposition::Closed => Some("stopped"),
                DisconnectDisposition::Crashed => Some("failed"),
                DisconnectDisposition::Reloading => None,
            };
            if let Some(status) = departed_status {
                super::swarm_mutation_state::record_departure(
                    swarm_id,
                    client_session_id,
                    removed_name.as_deref(),
                    status,
                );
            }
            record_swarm_event(
                event_history,
                event_counter,
                swarm_event_tx,
                client_session_id.to_string(),
                removed_name.clone(),
                Some(swarm_id.clone()),
                SwarmEventType::MemberChange {
                    action: "left".to_string(),
                },
            )
            .await;
            remove_session_from_swarm(
                client_session_id,
                swarm_id,
                swarm_members,
                swarms_by_id,
                swarm_coordinators,
                swarm_plans,
            )
            .await;
        }
        remove_session_channel_subscriptions(
            client_session_id,
            channel_subscriptions,
            channel_subscriptions_by_session,
        )
        .await;
        file_touch.clear_session(client_session_id).await;
    }

    {
        let mut signals = shutdown_signals.write().await;
        signals.remove(client_session_id);
    }
    remove_background_tool_signal(client_session_id);
    remove_session_interrupt_queue(soft_interrupt_queues, client_session_id).await;

    drop(connections);
    event_handle.abort();
    Ok(None)
}

#[cfg(test)]
#[path = "window_closure_tests.rs"]
mod window_closure_tests;

#[cfg(test)]
#[path = "client_disconnect_grace_tests.rs"]
mod grace_tests;

#[cfg(test)]
mod tests {
    use super::{DisconnectDisposition, disconnect_disposition, disconnected_while_processing};

    #[test]
    fn idle_disconnect_is_closed() {
        assert_eq!(disconnect_disposition(false), DisconnectDisposition::Closed);
    }

    #[tokio::test]
    async fn completed_task_overrides_stale_processing_flag() {
        let task = tokio::spawn(async {});
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            disconnect_disposition(disconnected_while_processing(true, Some(&task))),
            DisconnectDisposition::Closed
        );
    }

    #[tokio::test]
    async fn unfinished_task_is_processing_even_without_cached_flag() {
        let task = tokio::spawn(std::future::pending::<()>());
        assert!(disconnected_while_processing(false, Some(&task)));
        task.abort();
        assert!(disconnected_while_processing(true, None));
        assert!(!disconnected_while_processing(false, None));
    }

    #[test]
    fn running_disconnect_without_reload_is_crash() {
        let _guard = crate::storage::lock_test_env();
        crate::server::clear_reload_marker();
        assert_eq!(disconnect_disposition(true), DisconnectDisposition::Crashed);
    }

    #[test]
    fn running_disconnect_during_reload_is_expected() {
        let _guard = crate::storage::lock_test_env();
        let runtime = tempfile::TempDir::new().expect("create runtime dir");
        crate::env::set_var("JCODE_RUNTIME_DIR", runtime.path());
        crate::server::clear_reload_marker();
        crate::server::write_reload_state(
            "test-request",
            "test-hash",
            crate::server::ReloadPhase::Starting,
            None,
        );
        assert_eq!(
            disconnect_disposition(true),
            DisconnectDisposition::Reloading
        );
        assert_eq!(disconnect_disposition(false), DisconnectDisposition::Closed);
        crate::server::clear_reload_marker();
        crate::env::remove_var("JCODE_RUNTIME_DIR");
    }

    #[test]
    fn running_disconnect_during_recent_socket_ready_reload_is_expected() {
        let _guard = crate::storage::lock_test_env();
        let runtime = tempfile::TempDir::new().expect("create runtime dir");
        crate::env::set_var("JCODE_RUNTIME_DIR", runtime.path());
        crate::server::clear_reload_marker();
        crate::server::write_reload_state(
            "test-request",
            "test-hash",
            crate::server::ReloadPhase::SocketReady,
            None,
        );
        assert_eq!(
            disconnect_disposition(true),
            DisconnectDisposition::Reloading
        );
        crate::server::clear_reload_marker();
        crate::env::remove_var("JCODE_RUNTIME_DIR");
    }
}
