use super::available_models_cache::PublishedCatalog;
use super::client_comm::{
    handle_comm_channel_members, handle_comm_list, handle_comm_list_channels, handle_comm_message,
    handle_comm_read, handle_comm_share, handle_comm_subscribe_channel,
    handle_comm_unsubscribe_channel,
};
use super::client_comm_swarms::{
    handle_comm_focus_session, handle_comm_list_sessions, handle_comm_list_swarms,
    handle_comm_set_swarm_label,
};
use super::client_disconnect_cleanup::{cleanup_client_connection, detach_client_attachment};
use super::client_lifecycle_logging::{
    ServerRequestLifecycleFields, interrupt_request_log_fields, is_client_disconnect,
    request_payload_summary, request_type_from_line, request_type_is_read_only,
    server_request_lifecycle_fields,
};
use super::client_lightweight_control::{
    LightweightControlContext, handle_lightweight_control_request, parse_swarm_spawn_mode,
};
use super::client_session::{
    duplicate_live_attach_error, handle_clear_session, handle_reload, handle_resume_session,
    handle_subscribe, may_take_over_unshared_owner,
};
use super::client_state::{
    HistoryPayloadMode, handle_get_compacted_history, handle_get_history, handle_get_model_catalog,
    handle_get_state, handle_history_image_chunk, handle_history_page, handle_prompt_previews,
    handle_session_images,
};
use super::client_writer::{
    event_for_transport, send_client_event_best_effort, write_direct_event,
};
use super::comm_await::{CommAwaitMembersContext, handle_comm_await_members};
use super::comm_control::{
    handle_client_debug_command, handle_client_debug_response, handle_comm_assign_next,
    handle_comm_assign_role, handle_comm_assign_task, handle_comm_task_control,
};
use super::comm_plan::{
    handle_comm_approve_plan, handle_comm_propose_plan, handle_comm_reject_plan,
};
use super::comm_session::{handle_comm_spawn, handle_comm_stop};
use super::comm_sync::{
    CommResyncPlanContext, handle_comm_plan_status, handle_comm_read_context,
    handle_comm_resync_plan, handle_comm_status, handle_comm_summary,
};
use super::provider_control::{
    handle_cycle_model, handle_invalidate_anthropic_usage, handle_invalidate_openai_usage,
    handle_notify_auth_changed, handle_refresh_auth, handle_refresh_models,
    handle_set_compaction_mode, handle_set_compaction_threshold, handle_set_context_cap,
    handle_set_model, handle_set_premium_mode, handle_set_reasoning_effort, handle_set_route,
    handle_set_service_tier, handle_set_transport, handle_switch_anthropic_account,
    handle_switch_openai_account, try_available_models_catalog_offloaded,
};
use super::{
    AwaitMembersRuntime, ClientConnectionInfo, ClientDebugState, FileTouchService,
    SessionControlHandle, SessionInterruptQueues, SharedContext, SwarmEvent, SwarmMember,
    SwarmMutationRuntime, VersionedPlan, format_structured_completion_report,
    register_session_interrupt_queue, send_swarm_plan_to_session, truncate_detail,
    update_member_status, update_member_status_with_report, update_member_status_with_report_tldr,
};
use crate::agent::Agent;
use crate::bus::{Bus, BusEvent};
use crate::id;
use crate::protocol::{Request, ServerEvent, decode_request, encode_event, encode_event_into};
use crate::provider::Provider;
use crate::tool::Registry;
use crate::transport::Stream;
use anyhow::Result;
use futures::FutureExt;
use jcode_agent_runtime::{InterruptSignal, SoftInterruptSource, StreamError};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, RwLock, broadcast, mpsc};

use super::{SessionAgents, publish_compaction_completion};
type ChannelSubscriptions = Arc<RwLock<HashMap<String, HashMap<String, HashSet<String>>>>>;
const RELOAD_STARTING_GUARD_MAX_AGE: Duration = Duration::from_secs(30);
const REQUEST_HANDLER_STALL_THRESHOLDS_MS: [u64; 3] = [2_000, 10_000, 60_000];
const FIRST_SUBSCRIBE_RESERVATION_TIMEOUT: Duration = Duration::from_secs(30);

macro_rules! dispatch_queued_prompt {
    ($conn:expr, $interrupted_only:expr) => {{
        let surface =
            crate::local_usage::Surface::from_client_name($conn.connection_client_name.as_deref());
        surface
            .scope(start_next_queued_prompt(
                &$conn.client_session_id,
                &mut ProcessingState {
                    client_is_processing: &mut $conn.client_is_processing,
                    message_id: &mut $conn.processing_message_id,
                    session_id: &mut $conn.processing_session_id,
                    task: &mut $conn.processing_task,
                },
                &$conn.session_control,
                &$conn.agent,
                &$conn.client_event_tx,
                &$conn.processing_done_tx,
                $conn.active_terminal_env.clone(),
                &SwarmStatusRefs {
                    members: &$conn.env.swarm_members,
                    swarms_by_id: &$conn.env.swarms_by_id,
                    event_history: &$conn.env.event_history,
                    event_counter: &$conn.env.event_counter,
                    event_tx: &$conn.env.swarm_event_tx,
                },
                &$conn.env.client_connections,
                &$conn.client_connection_id,
                $interrupted_only,
                $conn.supports_server_failover,
                crate::tool::inline_html::advertised($conn.connection_client_name.as_deref()),
            ))
            .await
    }};
}

#[path = "client_lifecycle/actions.rs"]
pub(in crate::server) mod actions;
#[path = "client_lifecycle/attach_requests.rs"]
mod attach_requests;
#[path = "client_lifecycle/client_bus_updates.rs"]
mod client_bus_updates;
#[path = "client_lifecycle/connection.rs"]
mod connection;
#[path = "client_lifecycle/connection_loop.rs"]
mod connection_loop;
#[path = "client_lifecycle/hosted_focus.rs"]
mod hosted_focus;
use client_bus_updates::ClientBusUpdates;
#[path = "client_lifecycle/dispatch.rs"]
mod dispatch;
#[path = "client_lifecycle/outcome.rs"]
mod outcome;
#[path = "client_lifecycle/peer.rs"]
mod peer;
use peer::Peer;
#[path = "client_lifecycle/runtime_command.rs"]
mod runtime_command;
#[path = "client_lifecycle/session_name.rs"]
mod session_name;
#[path = "client_lifecycle/session_requests.rs"]
mod session_requests;
#[path = "client_lifecycle/settings_requests.rs"]
mod settings_requests;
#[path = "client_lifecycle/turn_requests.rs"]
mod turn_requests;
use connection::{ClientConnection, Handshake};
use outcome::{Outcome, RequestContext};
#[path = "client_lifecycle/comm_dispatch.rs"]
mod comm_dispatch;
#[path = "client_subscribe_context.rs"]
mod subscribe_context;
use subscribe_context::*;

struct ProcessingMessage {
    pending_check: Option<Box<super::client_session::PendingCheck>>,
    inline_html: bool,
    attachment_data: Option<jcode_session_types::MessageAttachments>,
    jarvis_voice: bool,
    resume_cache_pause: bool,
    id: u64,
    queued_client_id: Option<Vec<String>>,
    content: String,
    images: Vec<(String, String)>,
    system_reminder: Option<String>,
    active_skill: Option<String>,
    /// Retry on the next pool account after a usage limit (API clients).
    server_failover: bool,
}

// A client request ID is not a turn identity: clients can reuse it after cancel.
type ProcessingCompletion = (
    u64,
    Result<()>,
    Option<String>,
    tokio::task::Id,
    Option<crate::agent::TurnPublicationPin>,
);

struct ProcessingState<'a> {
    client_is_processing: &'a mut bool,
    message_id: &'a mut Option<u64>,
    session_id: &'a mut Option<String>,
    task: &'a mut Option<tokio::task::JoinHandle<()>>,
}

struct SwarmStatusRefs<'a> {
    members: &'a Arc<RwLock<HashMap<String, SwarmMember>>>,
    swarms_by_id: &'a Arc<RwLock<HashMap<String, HashSet<String>>>>,
    event_history: &'a Arc<RwLock<std::collections::VecDeque<SwarmEvent>>>,
    event_counter: &'a Arc<std::sync::atomic::AtomicU64>,
    event_tx: &'a broadcast::Sender<SwarmEvent>,
}

#[path = "request_watchdog.rs"]
mod request_watchdog;
use request_watchdog::{
    RequestHandlerWatchdog, RequestHandlerWatchdogContext, log_request_lifecycle_handled,
    reject_if_agent_busy_for_request, send_agent_busy_error, should_start_idle_soft_interrupt,
};
#[path = "client_event_control.rs"]
mod client_event_control;
use client_event_control::*;

fn queued_skill_working_dir(session_id: &str, initial_working_dir: &str) -> anyhow::Result<String> {
    match crate::session::Session::load(session_id) {
        Ok(session) => Ok(session
            .working_dir()
            .map(str::to_owned)
            .unwrap_or_else(|| initial_working_dir.to_owned())),
        // An untouched, newly attached session has no snapshot yet. Its validated
        // connection working directory remains authoritative until first save.
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(initial_working_dir.to_owned())
        }
        Err(error) => Err(error),
    }
}

/// The shared server state one client connection reads and mutates. Cloning
/// the handles is cheap, so every connection owns its own bundle.
pub(super) struct ClientEnv {
    pub(super) sessions: SessionAgents,
    pub(super) provider_template: Arc<dyn Provider>,
    pub(super) global_session_id: Arc<RwLock<String>>,
    pub(super) client_count: Arc<RwLock<usize>>,
    pub(super) client_connections: Arc<RwLock<HashMap<String, ClientConnectionInfo>>>,
    pub(super) swarm_members: Arc<RwLock<HashMap<String, SwarmMember>>>,
    pub(super) swarms_by_id: Arc<RwLock<HashMap<String, HashSet<String>>>>,
    pub(super) shared_context: Arc<RwLock<HashMap<String, HashMap<String, SharedContext>>>>,
    pub(super) swarm_plans: Arc<RwLock<HashMap<String, VersionedPlan>>>,
    pub(super) swarm_coordinators: Arc<RwLock<HashMap<String, String>>>,
    pub(super) file_touch: FileTouchService,
    pub(super) channel_subscriptions: ChannelSubscriptions,
    pub(super) channel_subscriptions_by_session: ChannelSubscriptions,
    pub(super) client_debug_state: Arc<RwLock<ClientDebugState>>,
    pub(super) client_debug_response_tx: broadcast::Sender<(u64, String)>,
    pub(super) event_history: Arc<RwLock<std::collections::VecDeque<SwarmEvent>>>,
    pub(super) event_counter: Arc<std::sync::atomic::AtomicU64>,
    pub(super) swarm_event_tx: broadcast::Sender<SwarmEvent>,
    pub(super) server_name: String,
    pub(super) server_icon: String,
    pub(super) mcp_pool: Arc<crate::mcp::SharedMcpPool>,
    pub(super) shutdown_signals: Arc<RwLock<HashMap<String, InterruptSignal>>>,
    pub(super) soft_interrupt_queues: SessionInterruptQueues,
    pub(super) await_members_runtime: AwaitMembersRuntime,
    pub(super) swarm_mutation_runtime: SwarmMutationRuntime,
}

impl ClientEnv {
    /// The bundle for a connection accepted by the running server.
    pub(super) fn from_handles(
        handles: &super::ServerHandles,
        mcp_pool: Arc<crate::mcp::SharedMcpPool>,
    ) -> Self {
        Self {
            sessions: Arc::clone(&handles.sessions),
            provider_template: Arc::clone(&handles.provider),
            global_session_id: Arc::clone(&handles.session_id),
            client_count: Arc::clone(&handles.client_count),
            client_connections: Arc::clone(&handles.client_connections),
            swarm_members: Arc::clone(&handles.swarm_state.members),
            swarms_by_id: Arc::clone(&handles.swarm_state.swarms_by_id),
            shared_context: Arc::clone(&handles.shared_context),
            swarm_plans: Arc::clone(&handles.swarm_state.plans),
            swarm_coordinators: Arc::clone(&handles.swarm_state.coordinators),
            file_touch: handles.file_touch.clone(),
            channel_subscriptions: Arc::clone(&handles.channel_subscriptions),
            channel_subscriptions_by_session: Arc::clone(&handles.channel_subscriptions_by_session),
            client_debug_state: Arc::clone(&handles.client_debug_state),
            client_debug_response_tx: handles.client_debug_response_tx.clone(),
            event_history: Arc::clone(&handles.event_history),
            event_counter: Arc::clone(&handles.event_counter),
            swarm_event_tx: handles.swarm_event_tx.clone(),
            server_name: handles.identity.name.clone(),
            server_icon: handles.identity.icon.clone(),
            mcp_pool,
            shutdown_signals: Arc::clone(&handles.shutdown_signals),
            soft_interrupt_queues: Arc::clone(&handles.soft_interrupt_queues),
            await_members_runtime: handles.await_members_runtime.clone(),
            swarm_mutation_runtime: handles.swarm_mutation_runtime.clone(),
        }
    }
}

#[cfg(test)]
fn handle_client<'a>(
    stream: Stream,
    env: ClientEnv,
    session_bound: Option<&'a mut bool>,
) -> impl Future<Output = Result<()>> + use<'a> {
    handle_client_with_peer(stream, env, session_bound, false)
}

pub(super) async fn handle_client_with_peer(
    stream: Stream,
    env: ClientEnv,
    session_bound: Option<&mut bool>,
    phone_gateway: bool,
) -> Result<()> {
    let sessions = Arc::clone(&env.sessions);
    let handler_start = Instant::now();
    let peer = if phone_gateway {
        Peer::PhoneGateway
    } else {
        Peer::of(&stream)
    };
    let (reader, writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let writer = Arc::new(Mutex::new(writer));
    let mut line = String::new();

    let (initial_request, initial_working_dir) = 'initial: loop {
        let mut initial_request = loop {
            line.clear();
            let n = match reader.read_line(&mut line).await {
                Ok(n) => n,
                Err(error) => {
                    crate::logging::error(&format!(
                        "Client read error before initialization: {}",
                        error
                    ));
                    return Ok(());
                }
            };
            if n == 0 {
                return Ok(());
            }
            if line.trim().is_empty() {
                continue;
            }

            match decode_request(&line) {
                Ok(request) => {
                    let request = match request {
                        Request::CloseSession { id, session_id } => {
                            let event =
                                match session_requests::close_session_unattached(&env, &session_id)
                                    .await
                                {
                                    Ok(dropped_queued_prompts) => ServerEvent::SessionClosed {
                                        id,
                                        session_id,
                                        dropped_queued_prompts,
                                    },
                                    Err(error) => ServerEvent::Error {
                                        id,
                                        message: error.to_string(),
                                        retry_after_secs: None,
                                    },
                                };
                            write_direct_event(&writer, &event).await?;
                            continue;
                        }
                        request => request,
                    };
                    if let Request::GetUsageStats { id, query } = request {
                        return write_direct_event(
                            &writer,
                            &crate::server::usage_stats::reply(id, query).await,
                        )
                        .await;
                    }
                    if let Request::BackgroundTasks {
                        id,
                        session_id,
                        task_id,
                        cancel,
                        keep_open,
                    } = request
                    {
                        let reply = super::background_task_inspection::handle(
                            id,
                            &session_id,
                            task_id.as_deref(),
                            cancel,
                        )
                        .await;
                        write_direct_event(&writer, &reply).await?;
                        if keep_open && !cancel {
                            continue;
                        }
                        return Ok(());
                    }
                    if request.is_desktop_state_request() {
                        return match crate::desktop_state::DesktopStateHub::global() {
                            Ok(hub) => {
                                let mut writer = writer.lock().await;
                                super::desktop_state_stream::serve(
                                    request,
                                    &mut reader,
                                    &mut *writer,
                                    hub,
                                )
                                .await
                            }
                            Err(error) => {
                                crate::logging::warn(&format!("desktop state store: {error:#}"));
                                write_direct_event(
                                    &writer,
                                    &ServerEvent::DesktopStateRejected {
                                        id: request.id(),
                                        reason: crate::protocol::DesktopStateRejection::Unavailable,
                                        message: "the Desktop state store is unavailable".into(),
                                    },
                                )
                                .await
                            }
                        };
                    }
                    if !request.is_lightweight_control_request() {
                        crate::logging::info(&format!(
                            "[TIMING] handle_client initial request read: bytes={}, handler_to_read={}ms",
                            line.len(),
                            handler_start.elapsed().as_millis()
                        ));
                    }
                    if request.is_lightweight_control_request() {
                        let keep_connection_open = matches!(
                            request,
                            Request::Ping { .. }
                                | Request::OpenrigHostIdentity { .. }
                                | Request::SessionContextBreakdown { .. }
                                | Request::SessionShakeTools { .. }
                        );
                        handle_lightweight_control_request(
                            request,
                            Arc::clone(&writer),
                            LightweightControlContext {
                                sessions: &sessions,
                                global_session_id: &env.global_session_id,
                                provider_template: &env.provider_template,
                                swarm_members: &env.swarm_members,
                                swarms_by_id: &env.swarms_by_id,
                                shared_context: &env.shared_context,
                                swarm_plans: &env.swarm_plans,
                                swarm_coordinators: &env.swarm_coordinators,
                                file_touch: &env.file_touch,
                                channel_subscriptions: &env.channel_subscriptions,
                                channel_subscriptions_by_session: &env
                                    .channel_subscriptions_by_session,
                                client_connections: &env.client_connections,
                                event_history: &env.event_history,
                                event_counter: &env.event_counter,
                                swarm_event_tx: &env.swarm_event_tx,
                                mcp_pool: &env.mcp_pool,
                                soft_interrupt_queues: &env.soft_interrupt_queues,
                                await_members_runtime: &env.await_members_runtime,
                                swarm_mutation_runtime: &env.swarm_mutation_runtime,
                            },
                        )
                        .await?;
                        // Native SSH probes daemon capability before sending its
                        // Subscribe on this same stream. Ping must not consume the
                        // connection, unlike the other one-shot control requests.
                        if keep_connection_open {
                            continue;
                        }
                        return Ok(());
                    }
                    break request;
                }
                Err(error) => {
                    write_direct_event(
                        &writer,
                        &ServerEvent::Error {
                            id: 0,
                            message: format!("Invalid request: {}", error),
                            retry_after_secs: None,
                        },
                    )
                    .await?;
                }
            }
        };

        match resolve_target_subscribe_working_dir(
            &mut initial_request,
            &sessions,
            &env.swarm_members,
        )
        .await
        .and_then(|()| initial_subscribe_working_dir(&initial_request))
        {
            Ok(working_dir) => break 'initial (initial_request, working_dir),
            Err(message) => {
                write_direct_event(
                    &writer,
                    &ServerEvent::Error {
                        id: initial_request.id(),
                        message,
                        retry_after_secs: None,
                    },
                )
                .await?;
            }
        }
    };
    let supports_turn_identity = matches!(
        &initial_request,
        Request::Subscribe {
            supports_turn_identity: true,
            ..
        }
    );
    let supports_video_attachments = matches!(
        &initial_request,
        Request::Subscribe { client_name: Some(name), .. }
            | Request::ResumeSession { client_name: Some(name), .. }
            if super::client_writer::video_attachments_advertised(name)
    );
    let initialization_activity = Some(crate::runtime_activity::global().try_enter()?);
    let first_resume_slot = match &initial_request {
        Request::Subscribe {
            target_session_id: Some(target),
            ..
        } => {
            let reserve = tokio::time::timeout(
                FIRST_SUBSCRIBE_RESERVATION_TIMEOUT,
                sessions.reserve(target),
            );
            tokio::pin!(reserve);
            let slot = tokio::select! {
                biased;
                next = reader.fill_buf() => {
                    if next?.is_empty() {
                        return Ok(());
                    }
                    reserve.await
                }
                slot = &mut reserve => slot,
            };
            Some(slot.map_err(|_| anyhow::anyhow!("Timed out waiting to subscribe to {target}"))?)
        }
        _ => None,
    };
    // A target another connection still owns, with no published runtime to
    // share, is refused here: `establish` would otherwise fork a provider and
    // build a registry and agent for a placeholder that the rejection in
    // `handle_resume_session` immediately closes again.
    if let Request::Subscribe {
        id,
        target_session_id: Some(target),
        client_instance_id,
        client_has_local_history,
        allow_session_takeover,
        ..
    } = &initial_request
        && !sessions.contains(target).await
        && (crate::session::session_exists(target) || crate::session::has_reload_handoff(target))
    {
        let owner = {
            let connections = env.client_connections.read().await;
            connections
                .values()
                .find(|info| info.session_id == *target)
                .cloned()
        };
        if let Some(owner) = owner
            && !may_take_over_unshared_owner(
                *allow_session_takeover,
                *client_has_local_history,
                client_instance_id.as_deref(),
                owner.client_instance_id.as_deref(),
            )
        {
            crate::logging::warn(&format!(
                "Rejecting duplicate live attach for session {target} before building a temporary session because {} is already attached",
                owner.client_id
            ));
            return write_direct_event(&writer, &duplicate_live_attach_error(*id, target)).await;
        }
    }
    let active_terminal_env = initial_subscribe_terminal_env(&initial_request);

    let handshake = Handshake {
        reader,
        writer,
        line,
        peer,
        supports_turn_identity,
        supports_video_attachments,
        initial_working_dir,
        initialization_activity,
        active_terminal_env,
    };
    let mut connection =
        ClientConnection::establish(env, handshake, &initial_request, session_bound).await?;
    let result = connection.run((initial_request, first_resume_slot)).await;
    connection.teardown(result).await
}

/// A single coalesced refresh, with bounded polling while a turn holds the agent.
/// Keep retrying until idle rather than losing the last catalog update of a turn.
/// A build that itself fails (the catalog kept changing underneath it) is not
/// polled forever: after a few attempts the next `ModelsUpdated` re-arms it.
#[derive(Default)]
struct ModelCatalogRetry {
    deadline: Option<tokio::time::Instant>,
    attempts: u32,
    failures: u32,
}

const MAX_FAILED_CATALOG_BUILDS: u32 = 3;

impl ModelCatalogRetry {
    fn queue(&mut self) {
        self.deadline.get_or_insert_with(tokio::time::Instant::now);
    }

    fn busy(&mut self) {
        let millis = 100u64 << self.attempts.min(4);
        self.attempts = self.attempts.saturating_add(1);
        self.deadline = Some(tokio::time::Instant::now() + Duration::from_millis(millis));
    }

    fn failed(&mut self) {
        self.failures += 1;
        if self.failures >= MAX_FAILED_CATALOG_BUILDS {
            self.complete();
        } else {
            self.busy();
        }
    }

    fn complete(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
#[path = "specs/client_lifecycle_catalog_retry_tests.rs"]
mod model_catalog_retry_tests;

#[path = "client_cancellation.rs"]
mod client_cancellation;
use client_cancellation::{cancel_processing_message, confirm_detached_stop, turn_scope};
#[path = "client_processing.rs"]
mod client_processing;
use client_processing::{
    append_context_message, cancel_soft_interrupts_by_id, clear_soft_interrupts,
    held_for_update_notice, move_tool_to_background, queue_soft_interrupt,
    reconcile_processing_completions, record_available_models, record_processing_completion,
    start_next_queued_prompt, start_processing_message,
};

/// Process a message and stream events (mpsc channel - per-client)
#[cfg(test)]
pub(super) async fn process_message_streaming_mpsc(
    agent: Arc<Mutex<Agent>>,
    content: &str,
    images: Vec<(String, String)>,
    system_reminder: Option<String>,
    event_tx: tokio::sync::mpsc::UnboundedSender<ServerEvent>,
) -> Result<()> {
    let mut agent = agent.lock().await;
    process_locked_message_streaming_mpsc(&mut agent, content, images, system_reminder, event_tx)
        .await
}

/// Same as [`process_message_streaming_mpsc`] for a caller that already holds
/// the agent lock (e.g. a wake turn that reserved the idle agent up front, see
/// #1152).
#[cfg(test)]
pub(super) async fn process_locked_message_streaming_mpsc(
    agent: &mut Agent,
    content: &str,
    images: Vec<(String, String)>,
    system_reminder: Option<String>,
    event_tx: tokio::sync::mpsc::UnboundedSender<ServerEvent>,
) -> Result<()> {
    let lease = agent.claim_server_turn()?;
    super::turn_execution::process_reserved_message_streaming_mpsc(
        agent,
        &lease,
        content,
        images,
        system_reminder,
        event_tx,
        None,
        None,
    )
    .await
}

/// `Ok(false)`: a turn holds the agent, retry later. `Err`: the build failed.
async fn publish_available_models_for_client(
    agent: &Arc<Mutex<Agent>>,
    tx: &mpsc::UnboundedSender<ServerEvent>,
    last: &mut PublishedCatalog,
    connection_id: &str,
) -> Result<bool> {
    let Some((catalog, ())) = super::available_models_cache::try_for_agent(agent, |_| ()).await?
    else {
        return Ok(false);
    };
    if last.covers(&catalog) {
        return Ok(true);
    }
    if let Some(event) = catalog.live_event() {
        let _ = tx.send(event.clone());
    } else {
        crate::logging::warn(&format!(
            "Skipping oversized catalog for connection {} ({} bytes)",
            connection_id, catalog.encoded_len
        ));
    }
    last.record(&catalog);
    Ok(true)
}

#[cfg(test)]
#[path = "specs/client_lifecycle_tests.rs"]
mod tests;

#[path = "connection_metadata.rs"]
mod connection_metadata;
use connection_metadata::*;

#[cfg(test)]
#[path = "specs/client_lifecycle_metadata_tests.rs"]
mod metadata_tests;

#[cfg(test)]
#[path = "client_target_attach_tests.rs"]
mod target_attach_tests;
