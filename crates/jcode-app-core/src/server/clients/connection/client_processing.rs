use super::*;
use crate::server::client_writer::send_client_event_best_effort;
use crate::server::session_manager::FailureCategory;
#[path = "../../client_account_retry.rs"]
pub(super) mod account_retry;

// A client request ID is not a turn identity: clients can reuse it after cancel.
pub(super) type ProcessingCompletion = (
    u64,
    Result<()>,
    Option<String>,
    tokio::task::Id,
    Option<crate::agent::TurnPublicationPin>,
);

/// Retire finished turns before interpreting a request against client-local state.
/// The task publishes completion before its terminal event, and never waits on
/// this actor. Joining it also closes the cross-thread gap between those sends:
/// a new turn cannot start before the old terminal is on the ordered stream.
pub(super) async fn reconcile_processing_completions(
    mut completion: Option<ProcessingCompletion>,
    receiver: &mut mpsc::UnboundedReceiver<ProcessingCompletion>,
    state: &mut ProcessingState<'_>,
    connection_id: &str,
    connections: &Arc<RwLock<HashMap<String, ClientConnectionInfo>>>,
    swarm: &SwarmStatusRefs<'_>,
) -> Option<bool> {
    let mut succeeded = None;
    while let Some((done_id, result, completion_report, owner, _finalization)) =
        completion.take().or_else(|| match receiver.try_recv() {
            Ok(completion) => Some(completion),
            Err(mpsc::error::TryRecvError::Empty) => None,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                crate::logging::debug("Processing completion channel disconnected");
                None
            }
        })
    {
        if Some(done_id) != *state.message_id
            || state.task.as_ref().map(|task| task.id()) != Some(owner)
        {
            crate::logging::warn(&format!(
                "Done event id={} doesn't match processing_message_id={:?}, dropping",
                done_id, state.message_id
            ));
            continue;
        }
        if let Some(task) = state.task.take()
            && let Err(error) = task.await
        {
            crate::logging::warn(&format!("Completed turn task failed: {error}"));
        }
        crate::logging::info(&format!(
            "Processing done for message id={}, result={}",
            done_id,
            if result.is_ok() { "ok" } else { "err" }
        ));
        *state.message_id = None;
        *state.client_is_processing = false;
        {
            let mut connections = connections.write().await;
            if let Some(info) = connections.get_mut(connection_id) {
                info.is_processing = false;
                info.current_tool_name = None;
            }
        }
        succeeded = Some(result.is_ok());
        let done_session = state.session_id.take();
        record_processing_completion(done_session.as_deref(), result, completion_report, swarm)
            .await;
    }
    succeeded
}

pub(super) async fn record_processing_completion(
    done_session: Option<&str>,
    result: Result<()>,
    completion_report: Option<String>,
    swarm: &SwarmStatusRefs<'_>,
) {
    match result {
        Ok(()) => {
            if let Some(session_id) = done_session {
                update_member_status_with_report(
                    session_id,
                    "ready",
                    None,
                    completion_report,
                    swarm.members,
                    swarm.swarms_by_id,
                    Some(swarm.event_history),
                    Some(swarm.event_counter),
                    Some(swarm.event_tx),
                )
                .await;
            }
        }
        Err(e) => {
            if let Some(session_id) = done_session {
                update_member_status_with_report(
                    session_id,
                    "failed",
                    Some(truncate_detail(&e.to_string(), 120)),
                    completion_report,
                    swarm.members,
                    swarm.swarms_by_id,
                    Some(swarm.event_history),
                    Some(swarm.event_counter),
                    Some(swarm.event_tx),
                )
                .await;
            }
            let retry_after_secs = e
                .downcast_ref::<StreamError>()
                .and_then(|se| se.retry_after_secs);
            if retry_after_secs.is_some() {
                crate::telemetry::record_error(crate::telemetry::ErrorCategory::RateLimited);
            } else {
                let msg = e.to_string();
                let lower = msg.to_lowercase();
                if lower.contains("timeout") {
                    crate::telemetry::record_error(
                        crate::telemetry::ErrorCategory::ProviderTimeout,
                    );
                } else if crate::provider::error_looks_like_credential_failure(&msg)
                    || lower.contains("403 forbidden")
                {
                    // Use the shared credential-failure classifier instead of a
                    // bare `contains("auth")`: that substring also matched
                    // unrelated errors (e.g. any message mentioning "author" or
                    // OAuth flow noise) and inflated the auth_failed telemetry
                    // counter.
                    crate::telemetry::record_error(crate::telemetry::ErrorCategory::AuthFailed);
                }
            }
        }
    }
}

/// Restore a reservation if its task is cancelled before recording the input.
struct QueuedPromptClaimGuard {
    queue: jcode_agent_runtime::SoftInterruptQueue,
    client_ids: Vec<String>,
    session_id: String,
}

fn explicit_routing_cancel(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<jcode_base::routing_service::RouteError>(),
            Some(jcode_base::routing_service::RouteError::Cancelled)
        )
    })
}

impl QueuedPromptClaimGuard {
    fn cancel(&self) -> anyhow::Result<()> {
        if self.client_ids.is_empty() {
            return Ok(());
        }
        let mut queue = self
            .queue
            .lock()
            .map_err(|_| anyhow::anyhow!("queue lock poisoned"))?;
        let before = queue.clone();
        queue.retain(|item| {
            !(item.source == jcode_agent_runtime::SoftInterruptSource::User
                && item.mode.is_in_flight()
                && item
                    .client_id
                    .as_ref()
                    .is_some_and(|id| self.client_ids.contains(id)))
        });
        if queue.len() == before.len() {
            return Ok(());
        }
        if let Err(error) = crate::soft_interrupt_store::overwrite(&self.session_id, &queue) {
            *queue = before;
            return Err(error);
        }
        Ok(())
    }
}

impl Drop for QueuedPromptClaimGuard {
    fn drop(&mut self) {
        if let Ok(mut queue) = self.queue.lock() {
            for item in queue.iter_mut().filter(|item| {
                item.source == jcode_agent_runtime::SoftInterruptSource::User
                    && item
                        .client_id
                        .as_ref()
                        .is_some_and(|id| self.client_ids.contains(id))
                    && item.mode.is_in_flight()
            }) {
                item.mode = if item.mode == jcode_agent_runtime::QueuedMessageMode::InFlightQueue {
                    jcode_agent_runtime::QueuedMessageMode::Queue
                } else {
                    jcode_agent_runtime::QueuedMessageMode::AfterYield
                };
            }
        }
    }
}

/// The replacement daemon starts only interrupted prompts when a client
/// reattaches. Mark every prompt that would have started now, had a runtime
/// update not paused new turns, and make sure that daemon can load the session.
fn keep_startable_after_update(
    session_id: &str,
    control: &SessionControlHandle,
    agent: &Arc<Mutex<Agent>>,
) {
    let marked = control.queued_user_prompts().and_then(|prompts| {
        let ids: Vec<String> = prompts
            .into_iter()
            .filter(|prompt| !prompt.editing)
            .map(|prompt| prompt.client_id)
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        control.interrupt_user_prompts(&ids)?;
        match agent.try_lock() {
            Ok(mut agent) => agent.persist_session_now(),
            Err(_) => Ok(()),
        }
    });
    if let Err(error) = marked {
        crate::logging::warn(&format!(
            "Queued prompts of {session_id} may not start after the update: {error:#}"
        ));
    }
}

fn join_queued_media(
    prompts: &[jcode_agent_runtime::SoftInterruptMessage],
) -> (String, Vec<(String, String)>) {
    static MARKER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\[(#?image|video) ([1-9][0-9]*)\]").expect("valid media marker")
    });
    let mut content = String::new();
    let mut media = Vec::new();
    let (mut images, mut videos) = (0, 0);
    for (index, prompt) in prompts.iter().enumerate() {
        if index != 0 {
            content.push_str("\n\n");
        }
        if prompt.images.is_empty() {
            content.push_str(&prompt.content);
            continue;
        }
        let (image_base, video_base) = (images, videos);
        let mut slots = Vec::with_capacity(prompt.images.len());
        for (mime, _) in &prompt.images {
            if mime.starts_with("video/") {
                videos += 1;
                slots.push(("video", videos));
            } else {
                images += 1;
                slots.push(("image", images));
            }
        }
        // Desktop numbers each kind separately. TUI markers use the mixed wire slot.
        let per_kind = MARKER.captures_iter(&prompt.content).any(|m| {
            let (_, [kind, digits]) = m.extract();
            let Ok(n) = digits.parse::<usize>() else {
                return false;
            };
            let count = if kind == "video" {
                videos - video_base
            } else {
                images - image_base
            };
            n <= count && (kind == "#image" || slots[n - 1].0 != kind)
        });
        let shifted = MARKER.replace_all(&prompt.content, |m: &regex::Captures<'_>| {
            let (marker, [kind, digits]) = m.extract();
            let Ok(n) = digits.parse::<usize>() else {
                return marker.to_owned();
            };
            let number = match slots.get(n - 1) {
                Some(&(slot, ordinal)) if !per_kind && kind == slot => ordinal,
                _ if kind == "video" && n <= videos - video_base => video_base + n,
                _ if kind != "video" && n <= images - image_base => image_base + n,
                _ => return marker.to_owned(),
            };
            format!("[{kind} {number}]")
        });
        content.push_str(&shifted);
        media.extend(prompt.images.iter().cloned());
    }
    (content, media)
}

/// Dispatch a daemon-owned prompt after the preceding turn has retired.
#[allow(clippy::too_many_arguments)]
pub(super) async fn start_next_queued_prompt(
    session_id: &str,
    state: &mut ProcessingState<'_>,
    control: &SessionControlHandle,
    agent: &Arc<Mutex<Agent>>,
    event_tx: &mpsc::UnboundedSender<ServerEvent>,
    done_tx: &mpsc::UnboundedSender<ProcessingCompletion>,
    terminal_env: Vec<(String, String)>,
    swarm: &SwarmStatusRefs<'_>,
    connections: &Arc<RwLock<HashMap<String, ClientConnectionInfo>>>,
    connection_id: &str,
    interrupted_only: bool,
    server_failover: bool,
    inline_html: bool,
) {
    if *state.client_is_processing || crate::turn_cancel_registry::has_active_turn(session_id) {
        return;
    }
    let activity = crate::turn_activity::global();
    // Admission is the only gate that keeps a Stop or a runtime hold from
    // turning a preserved queued prompt into a provider call. Never claim the
    // prompt before it succeeds: a refused dispatch must leave the user's input
    // in the durable queue for an explicit send to run later.
    let start_reservation = activity.admit_turn(session_id);
    let queued = control
        .queued_user_prompts()
        .map_or(0, |queued| queued.len());
    if start_reservation.is_err() {
        if !interrupted_only
            && activity.new_turns_paused(session_id)
            && !crate::turn_activity::session_is_stopped(session_id)
        {
            keep_startable_after_update(session_id, control, agent);
        }
        if queued > 0
            && let Some(announce) = activity.defer_if_held(session_id, queued)
            && announce
        {
            send_client_event_best_effort(
                event_tx,
                held_for_update_notice(),
                "client_processing: held for update",
            );
        }
        return;
    }
    let _start_reservation = start_reservation;
    if activity.admissions_closed() {
        return;
    }
    if let Ok(guard) = agent.try_lock()
        && guard.ensure_cache_protection_allows_request().is_err()
    {
        return;
    }
    let prompts = match control.take_user_prompt_batch(interrupted_only) {
        Ok(prompts) if !prompts.is_empty() => prompts,
        Ok(_) => return,
        Err(error) => {
            crate::logging::warn(&format!(
                "Failed to claim queued prompt for {session_id}: {error}"
            ));
            return;
        }
    };
    let client_ids: Vec<String> = prompts.iter().filter_map(|p| p.client_id.clone()).collect();
    let (content, images) = join_queued_media(&prompts);
    let reminders: Vec<_> = prompts
        .iter()
        .filter_map(|p| p.system_reminder.as_deref())
        .collect();
    {
        let mut connections = connections.write().await;
        if let Some(info) = connections.get_mut(connection_id) {
            info.is_processing = true;
            info.current_tool_name = None;
        }
    }
    const QUEUED_TURN_REQUEST_ID: u64 = 0;
    start_processing_message(
        ProcessingMessage {
            inline_html,
            jarvis_voice: false,
            resume_cache_pause: false,
            attachment_data: None,
            id: QUEUED_TURN_REQUEST_ID,
            queued_client_id: Some(client_ids),
            content,
            images,
            system_reminder: (!reminders.is_empty()).then(|| reminders.join("\n\n")),
            active_skill: None,
            pending_check: None,
            server_failover,
        },
        session_id,
        state,
        agent,
        event_tx,
        done_tx,
        terminal_env,
        swarm,
    )
    .await;
    if *state.message_id != Some(QUEUED_TURN_REQUEST_ID) {
        for prompt in prompts {
            if let Err(error) = control.restore_user_prompt(prompt) {
                crate::logging::error(&format!(
                    "Failed to restore queued prompt for {session_id}: {error}"
                ));
            }
        }
        let mut connections = connections.write().await;
        if let Some(info) = connections.get_mut(connection_id) {
            info.is_processing = false;
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keep request data and client state separate"
)]
pub(super) async fn append_context_message(
    id: u64,
    content: &str,
    images: Vec<(String, String)>,
    attachment_data: Option<jcode_session_types::MessageAttachments>,
    client_session_id: &str,
    client_is_processing: bool,
    agent: &Arc<Mutex<Agent>>,
    client_event_tx: &mpsc::UnboundedSender<ServerEvent>,
) {
    let Ok(mut agent) = agent.try_lock() else {
        send_agent_busy_error(
            id,
            "context_message",
            client_session_id,
            client_is_processing,
            client_event_tx,
        );
        return;
    };
    let result = agent.append_idle_context_message(content, images, attachment_data);
    let event = match result {
        Ok(()) => ServerEvent::ContextMessageAdded { id },
        Err(error) => ServerEvent::Error {
            id,
            message: crate::util::format_error_chain(&error),
            retry_after_secs: None,
        },
    };
    if let Err(error) = client_event_tx.send(event) {
        crate::logging::debug(&format!(
            "Client disconnected before event delivery: {error}"
        ));
    }
}

/// A send whose reload continuation reminder was already delivered is a pure
/// replay only when it carries no user content. A queued follow-up combined
/// with that reminder must still run (only the reminder is dropped).
fn delivered_replay_is_reminder_only(content: &str, image_count: usize) -> bool {
    content.trim().is_empty() && image_count == 0
}

fn pinned_quota_prompt(agent: &Agent, cause: &str, input: &str) -> Option<String> {
    let session = agent.session_for_history();
    if !crate::mobile_sync::is_account_quota_rejection(cause) || session.allow_account_failover {
        return None;
    }
    // A manual SetRoute can persist the provider's OAuth runtime key rather
    // than the transport. Check the live relay and exact saved binding.
    let provider = agent.provider_handle();
    let method = session.route_api_method()?;
    jcode_provider_core::oauth_account_label(method)?;
    if provider.name() != "serverless"
        || provider.automatic_account_failover()
        || session.model() != Some(provider.model().as_str())
        || provider.active_route_api_method().as_deref() != Some(method)
    {
        return None;
    }
    let chars = input.chars().count();
    Some(
        crate::provider::ProviderFailoverPrompt {
            from_provider: "serverless".into(),
            from_label: method.to_owned(),
            to_provider: "serverless".into(),
            to_label: "another login".into(),
            target_route: None,
            reason: cause.into(),
            estimated_input_chars: chars,
            estimated_input_tokens: chars.div_ceil(4),
        }
        .to_error_message(),
    )
}

#[tokio::test]
async fn pinned_quota_prompt_is_manual_and_only_for_the_rejected_pin() -> Result<()> {
    use crate::serverless_client::{
        SERVERLESS_GRANT_ENV, SERVERLESS_PROVIDER_ENV, SERVERLESS_TENANT_ENV, SERVERLESS_URL_ENV,
        SERVERLESS_VAULT_KEYS_ENV, ServerlessGatewayProvider,
    };
    use anyhow::Context;
    use jcode_env::EnvVarGuard;

    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new()?;
    let _env = [
        EnvVarGuard::set(SERVERLESS_URL_ENV, "http://127.0.0.1:1"),
        EnvVarGuard::set(SERVERLESS_TENANT_ENV, "test-retry"),
        EnvVarGuard::set(SERVERLESS_GRANT_ENV, "test-grant"),
        EnvVarGuard::set(SERVERLESS_PROVIDER_ENV, "openai"),
        EnvVarGuard::set(SERVERLESS_VAULT_KEYS_ENV, "openai:primary,openai:backup"),
        EnvVarGuard::set("JCODE_SAME_PROVIDER_ACCOUNT_FAILOVER", "true"),
    ];
    let mut agent = Agent::new(
        Arc::new(ServerlessGatewayProvider::from_env()?),
        crate::tool::Registry::empty(),
    );
    agent.set_model("openai-oauth@primary:gpt-6.3-astra")?;
    agent.append_user_context_message("private input", vec![], None)?;
    let quota = "turn failed (429 Too Many Requests): turn execution or persistence failed: selected serverless account has exhausted its usage quota";
    let error = pinned_quota_prompt(&agent, quota, "private input")
        .context("a rejected pin should offer manual failover")?;
    assert!(!error.contains("private input"));
    let offer = crate::provider::parse_failover_prompt_message(&error)
        .context("the manual failover offer should be parseable")?;
    assert_eq!(offer.from_label, "openai-oauth@primary");
    assert!(offer.target_route.is_none());
    assert_eq!(offer.reason, quota);
    for other in [
        "429 Too Many Requests",
        &format!("hosted turn not replayable: {quota}"),
        &format!("hosted turn outcome unknown: {quota}"),
    ] {
        assert!(pinned_quota_prompt(&agent, other, "private input").is_none());
    }
    agent.enable_account_failover()?;
    assert!(pinned_quota_prompt(&agent, quota, "private input").is_none());
    Ok(())
}

/// Return true when an already echoed input was reused on a new route.
#[allow(clippy::too_many_arguments)]
pub(super) async fn start_processing_message(
    message: ProcessingMessage,
    client_session_id: &str,
    state: &mut ProcessingState<'_>,
    agent: &Arc<Mutex<Agent>>,
    client_event_tx: &mpsc::UnboundedSender<ServerEvent>,
    processing_done_tx: &mpsc::UnboundedSender<ProcessingCompletion>,
    client_terminal_env: Vec<(String, String)>,
    swarm: &SwarmStatusRefs<'_>,
) {
    start_processing_message_with_retry(
        None,
        None,
        message,
        client_session_id,
        state,
        agent,
        client_event_tx,
        processing_done_tx,
        client_terminal_env,
        swarm,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
/// Return true when an already echoed input was reused on a new route.
pub(super) async fn start_processing_message_with_retry(
    sessions: Option<&SessionAgents>,
    retry: Option<&mut account_retry::AccountRetry>,
    mut message: ProcessingMessage,
    client_session_id: &str,
    state: &mut ProcessingState<'_>,
    agent: &Arc<Mutex<Agent>>,
    client_event_tx: &mpsc::UnboundedSender<ServerEvent>,
    processing_done_tx: &mpsc::UnboundedSender<ProcessingCompletion>,
    client_terminal_env: Vec<(String, String)>,
    swarm: &SwarmStatusRefs<'_>,
) -> bool {
    let id = message.id;
    let mut system_reminder = message.system_reminder.clone();
    if server_reload_starting() {
        crate::logging::info(&format!(
            "Rejecting new message for session {} because server reload is starting",
            client_session_id
        ));
        send_client_event_best_effort(
            client_event_tx,
            ServerEvent::Reloading {
                new_socket: None,
                reload_id: crate::server::recent_reload_state(std::time::Duration::from_secs(30))
                    .map(|state| state.request_id),
            },
            "client_processing: Reloading",
        );
        return false;
    }

    let reminder_already_delivered = match system_reminder.as_deref() {
        Some(reminder) => {
            match super::super::reload_recovery::is_delivered_continuation(
                client_session_id,
                reminder,
            ) {
                Ok(delivered) => delivered,
                Err(error) => {
                    crate::logging::warn(&format!(
                        "Failed to inspect reload recovery replay session={}: {}",
                        client_session_id, error
                    ));
                    false
                }
            }
        }
        None => false,
    };
    if reminder_already_delivered {
        if delivered_replay_is_reminder_only(&message.content, message.images.len()) {
            crate::logging::info(&format!(
                "Suppressing delivered reload recovery replay session={} id={}",
                client_session_id, id
            ));
            send_client_event_best_effort(
                client_event_tx,
                ServerEvent::Done { id },
                "client_processing: Done",
            );
            return false;
        }
        crate::logging::info(&format!(
            "Stripping delivered reload recovery reminder but keeping queued content session={} id={} content_chars={} images={}",
            client_session_id,
            id,
            message.content.chars().count(),
            message.images.len()
        ));
        system_reminder = None;
    }
    if (!message.content.trim().is_empty() || !message.images.is_empty())
        && let Err(error) = super::super::reload_recovery::supersede(client_session_id)
    {
        send_client_event_best_effort(
            client_event_tx,
            ServerEvent::Error {
                id,
                message: format!("Cannot supersede recovery: {error}"),
                retry_after_secs: None,
            },
            "client_processing: Error",
        );
        return false;
    }
    if !message.content.trim().is_empty() || !message.images.is_empty() {
        crate::server::runtime_ssh_loops::set_user_stopped(client_session_id, false);
    }
    if super::super::reload_recovery::wait_for_retired_attempt(client_session_id).await
        && state.task.is_none()
    {
        *state.client_is_processing = false;
    }
    if *state.client_is_processing {
        send_client_event_best_effort(
            client_event_tx,
            ServerEvent::Error {
                id,
                message: "Already processing a message".into(),
                retry_after_secs: None,
            },
            "client_processing: Error",
        );
        return false;
    }
    let owner = match message.pending_check.take() {
        Some(check) => match sessions {
            Some(sessions) => check.apply(agent, sessions, client_session_id).await,
            None => Err(anyhow::anyhow!(crate::serverless_client::UNVERIFIED)),
        },
        None => Ok(agent.lock().await),
    };
    let mut agent_guard = match owner {
        Ok(owner) => owner,
        Err(error) => {
            let _ = client_event_tx.send(ServerEvent::Error {
                id,
                message: error.to_string(),
                retry_after_secs: None,
            });
            return false;
        }
    };
    let explicit_resume = message.resume_cache_pause
        && message.queued_client_id.is_none()
        && (!message.content.trim().is_empty()
            || !message.images.is_empty()
            || message.attachment_data.is_some());
    if !explicit_resume && let Err(error) = agent_guard.ensure_cache_protection_allows_request() {
        send_client_event_best_effort(
            client_event_tx,
            ServerEvent::Error {
                id,
                message: error.to_string(),
                retry_after_secs: None,
            },
            "client_processing: cache protection",
        );
        return false;
    }
    let turn_lease = match agent_guard.claim_server_turn() {
        Ok(lease) => lease,
        Err(error) => {
            send_client_event_best_effort(
                client_event_tx,
                ServerEvent::Error {
                    id,
                    message: error.to_string(),
                    retry_after_secs: None,
                },
                "client_processing: Error",
            );
            return false;
        }
    };
    let attempt = match retry
        .map(|retry| retry.begin(&agent_guard, &message))
        .transpose()
    {
        Ok(attempt) => attempt.flatten(),
        Err(error) => {
            send_client_event_best_effort(
                client_event_tx,
                ServerEvent::Error {
                    id,
                    message: error.to_string(),
                    retry_after_secs: None,
                },
                "client_processing: account retry",
            );
            return false;
        }
    };
    let reuse = attempt.as_ref().is_some_and(|attempt| attempt.reuse);
    let ProcessingMessage {
        attachment_data,
        inline_html,
        jarvis_voice,
        resume_cache_pause: _,
        id: _,
        queued_client_id,
        content,
        images,
        system_reminder: _,
        active_skill,
        pending_check: _,
        server_failover,
    } = message;
    if !agent_guard.set_remote_active_skill(active_skill.clone()) {
        let skill_name = active_skill.as_deref().unwrap_or_default();
        send_client_event_best_effort(
            client_event_tx,
            ServerEvent::Error {
                id,
                message: crate::skill::unknown_skill_message(skill_name),
                retry_after_secs: None,
            },
            "client_processing: Error",
        );
        return false;
    }

    if explicit_resume && let Err(error) = agent_guard.resume_cache_protection_if_paused() {
        send_client_event_best_effort(
            client_event_tx,
            ServerEvent::Error {
                id,
                message: error.to_string(),
                retry_after_secs: None,
            },
            "client_processing: cache resume",
        );
        return false;
    }

    let deferred = if !content.trim().is_empty() || !images.is_empty() {
        super::super::cold_agent_wake::store_pending_for_user_turn(
            &mut agent_guard,
            client_session_id,
        )
    } else {
        Vec::new()
    };

    // A rejected request or a suppressed replay does not supersede the error.
    if let Some(sessions) = sessions.filter(|_| agent_guard.session_id() == client_session_id) {
        sessions.forget_turn_failure(client_session_id, None);
    }
    let sessions = sessions.map(Arc::downgrade);
    let status_title = agent_guard.session_display_title_or_name();
    drop(agent_guard);

    for message in deferred {
        super::super::fanout_session_event(
            swarm.members,
            client_session_id,
            ServerEvent::Notification {
                from_session: message.from_session,
                from_name: message.from_name,
                notification_type: crate::protocol::NotificationType::Message {
                    scope: Some("dm".into()),
                    channel: None,
                    tldr: None,
                },
                message: message.text,
            },
        )
        .await;
    }

    *state.client_is_processing = true;
    crate::agents_status::turn_started(client_session_id, &status_title);
    *state.message_id = Some(id);
    *state.session_id = Some(client_session_id.to_string());

    update_member_status(
        client_session_id,
        "running",
        Some(truncate_detail(&content, 120)),
        swarm.members,
        swarm.swarms_by_id,
        Some(swarm.event_history),
        Some(swarm.event_counter),
        Some(swarm.event_tx),
    )
    .await;

    let owned_worker = swarm
        .members
        .read()
        .await
        .get(client_session_id)
        .is_some_and(|member| member.report_back_to_session_id.is_some());
    if owned_worker {
        crate::agents_status::mark_worker(client_session_id);
    } else {
        crate::agents_status::load_plan_from_disk(client_session_id);
    }
    let (start_message_index, pending_queue, stop_signal) = {
        let mut agent_guard = agent.lock().await;
        if owned_worker {
            agent_guard.tap_inline_output();
        }
        (
            agent_guard.message_count(),
            agent_guard.soft_interrupt_queue(),
            agent_guard.graceful_shutdown_signal(),
        )
    };
    let agent = Arc::clone(agent);
    let report_agent = Arc::clone(&agent);
    let events = super::super::state::TurnEventChannel::new(
        client_session_id.to_string(),
        Arc::clone(swarm.members),
        client_event_tx.clone(),
        &turn_lease,
    );
    let tx = events.sender();
    let done_tx = processing_done_tx.clone();
    let push_session_id = client_session_id.to_string();
    crate::mobile_push::clear_cancelled(&push_session_id);
    let turn_started = Instant::now();
    crate::logging::info(&format!("Processing message id={} spawning task", id));
    let queued_claim = QueuedPromptClaimGuard {
        queue: pending_queue.clone(),
        client_ids: queued_client_id.clone().unwrap_or_default(),
        session_id: client_session_id.to_owned(),
    };
    let (force_handle, force_registration) = futures::future::AbortHandle::new_pair();
    let force_guard =
        crate::turn_cancel_registry::register_force_stop(client_session_id, force_handle);
    *state.task = crate::runtime_activity::spawn_session(client_session_id, async move {
        let _force_guard = force_guard;
        let queued_claim = queued_claim;
        let event_tx = tx.clone();
        let mut stop_reason = crate::protocol::TurnStopReason::Failure;
        let outcome = std::panic::AssertUnwindSafe(futures::future::Abortable::new(
            crate::hooks::with_client_terminal_env(
                client_terminal_env,
                crate::tool::inline_html::ISSUER.scope(
                    inline_html.then(|| push_session_id.clone()),
                    super::super::turn_failover::process_reserved_message_with_server_failover(
                        agent,
                        &turn_lease,
                        &content,
                        images,
                        system_reminder,
                        event_tx,
                        server_failover,
                        reuse,
                        jarvis_voice.then_some(crate::session::StoredDisplayRole::JarvisUser),
                        queued_client_id,
                        attachment_data,
                    ),
                ),
            ),
            force_registration,
        ))
        .catch_unwind()
        .await;
        let mut result = match outcome {
            Ok(Ok(result)) => result,
            Ok(Err(_aborted)) => {
                let mut stopped_agent = report_agent.lock().await;
                let stopped_tools = stopped_agent.repair_force_stopped_tools(start_message_index);
                for (id, name) in stopped_tools {
                    let _ = tx.send(ServerEvent::ToolDone {
                        memory: None,
                        codemode: None,
                        ask: None,
                        id,
                        name,
                        output: "[Tool stopped by user]".into(),
                        error: Some("stopped by user".into()),
                    });
                }
                stopped_agent.finish_force_stopped_transcript_turn();
                drop(stopped_agent);
                let _ = tx.send(ServerEvent::TurnStopped {
                    reason: crate::protocol::TurnStopReason::Interrupted,
                    message: "Turn force stopped by user".into(),
                    provider_stop_reason: None,
                });
                let _ = tx.send(ServerEvent::Interrupted);
                Ok(())
            }
            Err(panic_payload) => {
                stop_reason = crate::protocol::TurnStopReason::Crash;
                let msg = if let Some(text) = panic_payload.downcast_ref::<&str>() {
                    text.to_string()
                } else if let Some(text) = panic_payload.downcast_ref::<String>() {
                    text.clone()
                } else {
                    "unknown panic".to_string()
                };
                crate::logging::error(&format!(
                    "Processing task PANICKED for message id={}: {}",
                    id, msg
                ));
                Err(anyhow::anyhow!("Processing task panicked: {}", msg))
            }
        };
        if result.as_ref().err().is_some_and(explicit_routing_cancel)
            && let Err(error) = queued_claim.cancel()
        {
            result = Err(error.context(
                "Could not remove the cancelled prompt from the queue; it remains queued",
            ));
        }
        match &result {
            Ok(()) => crate::logging::info(&format!(
                "Processing task completed OK for message id={}",
                id
            )),
            Err(error) => crate::logging::warn(&format!(
                "Processing task completed with error for message id={}: {}",
                id, error
            )),
        }
        let _ = tx.send(ServerEvent::StatusDetail {
            detail: crate::protocol::turn_step_detail("waiting for agent to release session"),
        });
        let failure = result
            .as_ref()
            .err()
            .filter(|_| !server_reload_starting())
            .and_then(|error| FailureCategory::classify(stop_reason, error));
        let mut retry_ready = false;
        let mut quota_prompt = None;
        let (completion_report, push_body, push_title, push_dir, push_prompt) = {
            let mut agent = report_agent.lock().await;
            // EOF can discard the actor's completion queue. Capture the final
            // result here, before publishing the terminal, while this producer
            // still owns both the lease and the exact transcript tail.
            if let Some(category) = failure
                && (reuse || agent.message_count() > start_message_index)
                && let Some(sessions) = sessions.as_ref().and_then(std::sync::Weak::upgrade)
            {
                sessions.record_turn_failure(&push_session_id, &agent, &turn_lease, category);
            }
            if let (Some(attempt), Err(error)) = (attempt, &result) {
                let cause = crate::util::format_error_chain(error);
                retry_ready = attempt.failed(&agent, start_message_index, &cause);
                if retry_ready {
                    quota_prompt = pinned_quota_prompt(&agent, &cause, &content);
                }
                // An idle reload must not infer a continuation from the user
                // or tool-result row. Never journal the consent payload.
                if (quota_prompt.is_some()
                    || crate::network_retry::committed_hosted_quota_error(&cause))
                    && let Err(error) = agent.persist_turn_error(&cause)
                {
                    crate::logging::warn(&format!("Could not save quota stop: {error}"));
                }
            }
            let session = agent.session_for_history();
            let plan = crate::agents_status::plan_title(&push_session_id);
            let title = crate::mobile_sync::synced_session_title(session, plan.as_deref())
                .unwrap_or_else(|| session.display_name());
            let messages = session.iter_messages_from(start_message_index).as_slice();
            (
                agent.recent_assistant_output_tail_after(start_message_index),
                agent
                    .final_assistant_text_after(start_message_index)
                    .unwrap_or_default(),
                title.to_owned(),
                agent.working_dir().map(str::to_string),
                crate::mobile_push::turn_prompt(messages, &content),
            )
        };
        crate::agents_status::turn_finished(
            &push_session_id,
            result
                .as_ref()
                .err()
                .map(crate::util::format_error_chain)
                .as_deref(),
        );
        if result.is_ok() && !owned_worker {
            crate::agent::skill_advice::after_user_turn(
                Arc::clone(&report_agent),
                push_session_id.clone(),
            );
        }
        // Mobile push: fire-and-forget, skipped for user cancellation and for
        // swarm worker sessions (their coordinator reports instead).
        if !owned_worker && !crate::mobile_push::take_cancelled(&push_session_id) {
            let turn = crate::mobile_push::TurnDetails {
                elapsed: turn_started.elapsed(),
                prompt: push_prompt,
            };
            match &result {
                Ok(())
                    if crate::mobile_push::should_push_turn_done(
                        &push_session_id,
                        turn.elapsed,
                    ) =>
                {
                    crate::mobile_push::notify_turn(
                        crate::mobile_push::PushKind::TurnDone,
                        &push_session_id,
                        Some(&push_title),
                        &push_body,
                        Some(id),
                        push_dir.as_deref(),
                        Some(turn),
                    );
                }
                Ok(()) => crate::mobile_push::note_skipped(
                    crate::mobile_push::PushKind::TurnDone,
                    &format!(
                        "turn too short ({}s) for a non-iOS session",
                        turn.elapsed.as_secs()
                    ),
                ),
                Err(error) => crate::mobile_push::notify_turn(
                    crate::mobile_push::PushKind::TurnError,
                    &push_session_id,
                    Some(&push_title),
                    &crate::util::format_error_chain(error),
                    Some(id),
                    push_dir.as_deref(),
                    Some(turn),
                ),
            }
        }
        if server_failover
            && let Err(error) = &result
            && !error.is::<super::super::route_pins::PinFailure>()
        {
            let agent = report_agent.lock().await;
            if let Some(event) = super::super::turn_failover::usage_limit_event(
                &agent,
                &crate::util::format_error_chain(error),
                "stopped",
                None,
            ) {
                let _ = tx.send(event);
            }
        }
        // The initial History can omit detailed routes. A fast gateway rejection
        // can beat GetModelCatalog, leaving no named account to switch to. Put
        // the local snapshot ahead of that error on the same ordered channel.
        // Never hold the agent lock or delay an error on a slow catalog build.
        if retry_ready
            && let Ok(Some(catalog)) = tokio::time::timeout(
                Duration::from_millis(250),
                try_available_models_catalog_offloaded(&report_agent),
            )
            .await
            && let Some(event) = catalog.live_event()
            && tx.send(event.clone()).is_err()
        {
            crate::logging::debug("Client disconnected before account retry catalog delivery");
        }
        // Keep the terminal event on the same ordered fanout channel as the
        // stream. Sending it later from the owning client's event loop could
        // race ahead of the final MessageEnd for newly attached clients.
        if let Err(error) = &result {
            let _ = tx.send(ServerEvent::TurnStopped {
                reason: stop_reason,
                message: crate::util::format_error_chain(error),
                provider_stop_reason: None,
            });
        }
        let terminal_event = match &result {
            Ok(()) => ServerEvent::Done { id },
            Err(error) => ServerEvent::Error {
                id,
                message: quota_prompt.unwrap_or_else(|| crate::util::format_error_chain(error)),
                retry_after_secs: error
                    .downcast_ref::<StreamError>()
                    .and_then(|stream_error| stream_error.retry_after_secs),
            },
        };
        // Interrupts still queued here were never seen by this turn. Report
        // them on the ordered stream so a client can reconcile its own view.
        // Usually zero (the turn injects everything it can before ending), so
        // skip the event then and let clients default to zero.
        let pending = pending_queue.lock().map(|queue| queue.len()).unwrap_or(0);
        if pending > 0 {
            let _ = tx.send(ServerEvent::SoftInterruptQueue { pending });
        }
        // Publish completion first: observing Done/Error must imply that the
        // actor can reconcile this turn before dispatching the next request.
        // These sends do not await, and the terminal stays behind MessageEnd on
        // the same fanout channel (including for newly attached clients).
        // The actor owns final status publication after this task finishes.
        // Retain the reservation in its completion queue, so another connection
        // cannot start work before old ready/failed bookkeeping is settled.
        let _ = done_tx.send((
            id,
            result,
            completion_report,
            tokio::task::id(),
            Some(turn_lease.publication_pin()),
        ));
        let _ = tx.send(terminal_event);
        events.finish().await;
        // A cancel can land while this turn is still cleaning up, after its own
        // signal was unregistered and reset. Nothing else would disarm it, and
        // the next turn on this agent would then end before its first request.
        stop_signal.reset();
        drop(turn_lease);
    });
    reuse
}

/// Wraps a terminal event in the identity of the session's current (or latest)
/// turn, so a stale confirmation cannot be mistaken for a newer turn's.
pub(super) fn turn_scope(
    sessions: Option<&SessionAgents>,
    session_id: &str,
) -> impl Fn(ServerEvent) -> ServerEvent + Send + 'static {
    let identity = sessions
        .and_then(|sessions| sessions.turn_observer(session_id))
        .and_then(|observer| {
            let (latest, active) = observer.snapshot();
            active.or_else(|| {
                (latest > 0).then(|| crate::protocol::TurnIdentity {
                    runtime_generation: observer.runtime_generation().to_owned(),
                    turn_id: latest,
                })
            })
        });
    move |event| match &identity {
        Some(identity) => ServerEvent::TurnEvent {
            identity: identity.clone(),
            text_frames: None,
            event: Box::new(event),
        },
        None => event,
    }
}

/// A turn owned by another (possibly dead) connection publishes its terminal
/// events there, so the requester of the stop would never see one. Send the
/// requester `event` once the session has no running turn. Never earlier:
/// a detached stop is only confirmed when the turn has actually exited.
pub(super) fn confirm_detached_stop(
    session_id: &str,
    client_event_tx: &mpsc::UnboundedSender<ServerEvent>,
    event: ServerEvent,
) {
    let session_id = session_id.to_owned();
    let tx = client_event_tx.clone();
    tokio::spawn(async move {
        let idle = crate::turn_activity::global().wait_until_idle(&session_id);
        tokio::select! {
            () = idle => send_client_event_best_effort(&tx, event, "detached stop: Interrupted"),
            () = tx.closed() => {}
        }
    });
}

/// Tells the client its message waits for a runtime update, not for nothing.
pub(super) fn held_for_update_notice() -> ServerEvent {
    if let Some(hold) = crate::turn_activity::global().rollout_hold() {
        return ServerEvent::RolloutAdmission { hold: Some(hold) };
    }
    ServerEvent::Notification {
        from_session: "jcode".into(),
        from_name: Some("Update".into()),
        notification_type: crate::protocol::NotificationType::Message {
            scope: Some("update".into()),
            channel: None,
            tldr: None,
        },
        message: "Your message is queued behind a runtime update and will run when it finishes."
            .into(),
    }
}

pub(super) async fn cancel_processing_message(
    state: &mut ProcessingState<'_>,
    session_control: &SessionControlHandle,
    client_event_tx: &mpsc::UnboundedSender<ServerEvent>,
    swarm: &SwarmStatusRefs<'_>,
    request_id: Option<u64>,
    request_decoded_at: Option<Instant>,
    sessions: Option<&SessionAgents>,
) {
    if let Err(error) = super::super::reload_recovery::cancel(&session_control.session_id) {
        crate::logging::warn(&format!(
            "Cannot persist recovery Stop for {}: {error}",
            session_control.session_id
        ));
    }
    // Capture before cancellation releases the reservation. Modern clients
    // reject unscoped terminal events to protect newer turns from stale ones.
    let scoped = turn_scope(sessions, &session_control.session_id);
    let cancel_start = Instant::now();
    let session_label = state
        .session_id
        .as_deref()
        .unwrap_or(session_control.session_id.as_str())
        .to_string();
    // Stop can race reporting after the stream's guard has gone. Only discard
    // this turn's record, never a successor's failure.
    let identity = sessions
        .and_then(|sessions| sessions.turn_observer(&session_label))
        .and_then(|observer| observer.snapshot().1);
    let forget_cancelled_failure = || {
        if let (Some(sessions), Some(owner)) = (sessions, identity.as_ref()) {
            sessions.forget_turn_failure(&session_label, Some(owner));
        }
    };
    // Cancel only the addressed session. Workers have independent turns.
    crate::logging::info(&format!(
        "SERVER_INTERRUPT_CANCEL_RECEIVED request_id={:?} session={} control_session={} client_processing={} message_id={:?} has_task={} decoded_age_ms={:?}",
        request_id,
        session_label,
        session_control.session_id,
        *state.client_is_processing,
        *state.message_id,
        state.task.is_some(),
        request_decoded_at.map(|instant| instant.elapsed().as_millis())
    ));
    if let Some(mut handle) = state.task.take() {
        if handle.is_finished() {
            crate::logging::info(&format!(
                "SERVER_INTERRUPT_CANCEL_IGNORED_FINISHED request_id={:?} session={} message_id={:?} total_ms={}",
                request_id,
                session_label,
                *state.message_id,
                cancel_start.elapsed().as_millis()
            ));
            *state.task = Some(handle);
            return;
        }
        let cancel_epoch = session_control.request_cancel();
        crate::logging::info(&format!(
            "SERVER_INTERRUPT_CANCEL_SIGNALLED request_id={:?} session={} message_id={:?} wait_ms=500",
            request_id, session_label, *state.message_id
        ));
        match tokio::time::timeout(std::time::Duration::from_millis(500), &mut handle).await {
            Ok(_) => {
                crate::logging::info(&format!(
                    "SERVER_INTERRUPT_CANCEL_COOPERATIVE_DONE request_id={:?} session={} message_id={:?} elapsed_ms={}",
                    request_id,
                    session_label,
                    *state.message_id,
                    cancel_start.elapsed().as_millis()
                ));
            }
            Err(_) => {
                crate::logging::warn(&format!(
                    "SERVER_INTERRUPT_CANCEL_COOPERATIVE_TIMEOUT request_id={:?} session={} message_id={:?} elapsed_ms={} action=abort_task",
                    request_id,
                    session_label,
                    *state.message_id,
                    cancel_start.elapsed().as_millis()
                ));
                crate::turn_cancel_registry::force_stop(&session_label);
                match tokio::time::timeout(std::time::Duration::from_millis(500), &mut handle).await
                {
                    Ok(_) => crate::logging::info(&format!(
                        "SERVER_INTERRUPT_CANCEL_ABORT_RELEASED request_id={:?} session={} elapsed_ms={}",
                        request_id,
                        session_label,
                        cancel_start.elapsed().as_millis()
                    )),
                    Err(_) => {
                        *state.task = Some(handle);
                        return;
                    }
                }
            }
        }
        forget_cancelled_failure();
        // Only clear the cancel we fired: a newer cancel (repeated Esc, jade
        // relay, another connection) must not be erased before its target
        // observes it (issue #428).
        session_control.reset_cancel_if_epoch(cancel_epoch);
        *state.task = None;
        *state.client_is_processing = false;
        if let Some(session_id) = state.session_id.take() {
            update_member_status(
                &session_id,
                "stopped",
                Some("cancelled".to_string()),
                swarm.members,
                swarm.swarms_by_id,
                Some(swarm.event_history),
                Some(swarm.event_counter),
                Some(swarm.event_tx),
            )
            .await;
        }
        if let Some(message_id) = state.message_id.take() {
            send_client_event_best_effort(
                client_event_tx,
                scoped(ServerEvent::Interrupted),
                "client_processing: Interrupted",
            );
            send_client_event_best_effort(
                client_event_tx,
                scoped(ServerEvent::Done { id: message_id }),
                "client_processing: Done",
            );
            crate::logging::info(&format!(
                "SERVER_INTERRUPT_CANCEL_EVENTS_EMITTED request_id={:?} session={} interrupted=true done_id={} total_ms={}",
                request_id,
                session_label,
                message_id,
                cancel_start.elapsed().as_millis()
            ));
        }
    } else {
        crate::logging::warn(&format!(
            "SERVER_INTERRUPT_CANCEL_NO_LOCAL_TASK request_id={:?} session={} control_session={} client_processing={} message_id={:?}; signalling session cancel handle anyway",
            request_id,
            session_label,
            session_control.session_id,
            *state.client_is_processing,
            *state.message_id
        ));
        // Nothing is running anywhere for this session, so there is no turn to
        // interrupt and arming the signal can only harm the *next* one: the
        // deferred reset below runs 500ms later, and a message sent inside
        // that window starts with the cancel flag already set and dies
        // immediately, with no reply and no error. Report the interrupt and
        // stop. Sessions whose turn is owned by another connection still take
        // the signalling path, since the registry sees those turns.
        if !crate::turn_cancel_registry::has_active_turn(&session_control.session_id) {
            crate::logging::info(&format!(
                "SERVER_INTERRUPT_CANCEL_IDLE_NOOP request_id={:?} session={}",
                request_id, session_label
            ));
            *state.client_is_processing = false;
            send_client_event_best_effort(
                client_event_tx,
                scoped(ServerEvent::Interrupted),
                "client_processing: Interrupted",
            );
            if let Some(message_id) = state.message_id.take() {
                send_client_event_best_effort(
                    client_event_tx,
                    scoped(ServerEvent::Done { id: message_id }),
                    "client_processing: Done",
                );
            }
            return;
        }
        let cancel_epoch = session_control.request_cancel();
        forget_cancelled_failure();
        let reset_control = session_control.clone();
        tokio::spawn(async move {
            // The running turn is not owned by this connection (post-reload
            // recovery, server-initiated turn, or attach), so we cannot await
            // it. Clear the flag later so the *next* turn is not aborted by a
            // stale cancel, but only if no newer cancel fired in the meantime:
            // an unconditional reset here used to erase rapid repeated Esc
            // cancels before the busy turn observed them (issue #428).
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            // A reattached client may share the actual active turn's signal.
            // Clearing it here can erase an unobserved cancellation while a
            // long-running tool is still returning. The active-turn guard
            // resets that signal when the turn really exits. Detached signals
            // still need the bounded reset to avoid poisoning the next turn.
            let control_signal = reset_control.stop_current_turn_signal();
            let owned_by_active_turn =
                crate::turn_cancel_registry::active_turn_signals(&reset_control.session_id)
                    .iter()
                    .any(|signal| signal.same_instance(&control_signal));
            if !owned_by_active_turn {
                reset_control.reset_cancel_if_epoch(cancel_epoch);
            }
        });
        // The owning connection may be gone (reconnect), so confirm to the
        // requester once the turn has actually exited, never earlier.
        confirm_detached_stop(
            &session_control.session_id,
            client_event_tx,
            scoped(ServerEvent::Interrupted),
        );
    }
}

/// Remember the agent's current catalog as already delivered to this client.
pub(super) async fn record_available_models(
    agent: &Arc<Mutex<Agent>>,
    last: &mut PublishedCatalog,
) {
    if let Some(catalog) = try_available_models_catalog_offloaded(agent).await {
        last.record(&catalog);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn queue_soft_interrupt(
    id: u64,
    content: String,
    images: Vec<(String, String)>,
    urgent: bool,
    jarvis_voice: bool,
    client_id: Option<String>,
    session_control: &SessionControlHandle,
    client_event_tx: &mpsc::UnboundedSender<ServerEvent>,
) {
    let source = if jarvis_voice {
        SoftInterruptSource::JarvisUser
    } else {
        SoftInterruptSource::User
    };
    let content_bytes = content.len();
    let content_chars = content.chars().count();
    crate::logging::info(&format!(
        "SERVER_SOFT_INTERRUPT_QUEUE_REQUEST id={} session={} source={:?} urgent={} content_bytes={} content_chars={} client_id={}",
        id,
        session_control.session_id,
        source,
        urgent,
        content_bytes,
        content_chars,
        client_id.is_some()
    ));
    let queued =
        session_control.queue_soft_interrupt_with_id(content, images, urgent, source, client_id);
    let ack_queued = client_event_tx.send(ServerEvent::Ack { id }).is_ok();
    crate::logging::info(&format!(
        "SERVER_SOFT_INTERRUPT_QUEUE_RESULT id={} session={} queued={} ack_queued={}",
        id, session_control.session_id, queued, ack_queued
    ));
}

pub(super) fn cancel_soft_interrupts_by_id(
    id: u64,
    _session_id: &str,
    client_ids: &[String],
    session_control: &SessionControlHandle,
    client_event_tx: &mpsc::UnboundedSender<ServerEvent>,
) {
    let (cancelled, not_queued) = session_control.cancel_soft_interrupts_by_id(client_ids);
    send_client_event_best_effort(
        client_event_tx,
        ServerEvent::SoftInterruptsCancelled {
            id,
            cancelled,
            not_queued,
        },
        "client_processing: SoftInterruptsCancelled",
    );
}

pub(super) fn clear_soft_interrupts(
    id: u64,
    session_id: &str,
    session_control: &SessionControlHandle,
    client_event_tx: &mpsc::UnboundedSender<ServerEvent>,
) {
    crate::logging::info(&format!(
        "SERVER_SOFT_INTERRUPT_CLEAR_REQUEST id={} session={} control_session={}",
        id, session_id, session_control.session_id
    ));
    session_control.clear_soft_interrupts();
    let persisted_clear = match crate::soft_interrupt_store::clear(session_id) {
        Ok(()) => true,
        Err(err) => {
            crate::logging::warn(&format!(
                "SERVER_SOFT_INTERRUPT_CLEAR_PERSISTED_FAILED id={} session={} error={}",
                id, session_id, err
            ));
            false
        }
    };
    let ack_queued = client_event_tx.send(ServerEvent::Ack { id }).is_ok();
    crate::logging::info(&format!(
        "SERVER_SOFT_INTERRUPT_CLEAR_RESULT id={} session={} persisted_clear={} ack_queued={}",
        id, session_id, persisted_clear, ack_queued
    ));
}

pub(super) fn move_tool_to_background(
    id: u64,
    session_control: &SessionControlHandle,
    client_event_tx: &mpsc::UnboundedSender<ServerEvent>,
) {
    crate::logging::info(&format!(
        "SERVER_BACKGROUND_TOOL_REQUEST id={} session={}",
        id, session_control.session_id
    ));
    let running = crate::running_tool_registry::current(&session_control.session_id);
    // Fire regardless: the agent resets the signal before every tool wait, so
    // an idle fire is harmless, and this keeps the pre-#1778 behavior.
    let signalled = session_control.request_background_current_tool();
    let ack_queued = client_event_tx.send(ServerEvent::Ack { id }).is_ok();
    let running = running.filter(|_| signalled);
    let moved = running.is_some();
    let (tool_call_id, tool_name) = match running {
        Some(tool) => (Some(tool.call_id), Some(tool.name)),
        None => (None, None),
    };
    send_client_event_best_effort(
        client_event_tx,
        ServerEvent::BackgroundToolResult {
            id,
            moved,
            tool_call_id,
            tool_name,
        },
        "client_processing: BackgroundToolResult",
    );
    crate::logging::info(&format!(
        "SERVER_BACKGROUND_TOOL_RESULT id={} session={} signalled={} ack_queued={}",
        id, session_control.session_id, signalled, ack_queued
    ));
}

#[cfg(test)]
#[path = "client_processing_delivered_replay_tests.rs"]
mod delivered_replay_tests;

#[cfg(test)]
#[path = "client_processing_queued_claim_tests.rs"]
mod queued_claim_tests;
