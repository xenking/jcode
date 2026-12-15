//! Remote turn-scoped event dispatch.

use super::*;

pub(in crate::tui::app) fn handle_server_event(
    app: &mut App,
    event: ServerEvent,
    remote: &mut impl RemoteEventState,
) -> bool {
    if let ServerEvent::Error { id, message, .. } = &event
        && let Some(index) = app
            .pending_queue_requests
            .iter()
            .position(|(request_id, _)| request_id == id)
    {
        let (_, payload) = app.pending_queue_requests.remove(index);
        if let Some(prompt) = payload {
            app.restore_failover_payload(app_mod::FallbackResendPayload {
                content: prompt.content,
                images: prompt.images,
                is_system: false,
                system_reminder: None,
                auto_retry: false,
                retry_attempts: 0,
                raw_input: None,
            });
        }
        app.push_display_message(DisplayMessage::error(format!(
            "Queue request failed: {message}"
        )));
        return true;
    }
    // Local capability registration is control traffic, even when a turn is
    // active. Process its acknowledgment before the scoped-turn terminal fence.
    if let ServerEvent::Ack { id } = &event
        && let Some(jarvis) = remote.finish_local_tools_request(*id, true)
    {
        if jarvis && crate::tui::jarvis::enabled() {
            app.set_status_notice("Jarvis voice replies ready");
            return true;
        }
        return false;
    }
    if let ServerEvent::Error { id, message, .. } = &event
        && let Some(jarvis) = remote.finish_local_tools_request(*id, false)
    {
        // Do not spin on a rejected registration (e.g. another owner).
        if jarvis && crate::tui::jarvis::enabled() {
            app.disable_jarvis();
        }
        app.push_display_message(DisplayMessage::error(format!(
            "Local tool registration failed: {message}. Voice replies are not ready."
        )));
        return true;
    }
    // Route mutation errors are control responses, not failed conversation
    // turns. Handle them before the scoped-turn terminal fence.
    if let ServerEvent::Error { id, message, .. } = &event
        && app.pending_automatic_failover_request_id == Some(*id)
    {
        super::super::fail_pending_automatic_failover(app, message);
        return true;
    }
    if let ServerEvent::Done { id } = &event
        && app.settle_ask_answer(*id, None)
    {
        return true;
    }
    let (event, identity) = match event {
        ServerEvent::TurnState {
            session_id,
            runtime_generation,
            turn_id,
            latest_turn_id,
        } => {
            if app.remote_turn_fence.bootstrap(
                session_id,
                runtime_generation,
                latest_turn_id,
                turn_id,
            ) {
                if !app
                    .deferred_stream_done_identity
                    .as_ref()
                    .is_some_and(|identity| app.remote_turn_fence.is_latest(identity))
                {
                    app.deferred_stream_done_id = None;
                    app.deferred_stream_done_identity = None;
                }
                if !app.remote_turn_fence.has_active_turn()
                    && app.current_message_id.is_none()
                    && app.deferred_stream_done_id.is_none()
                {
                    let changed = app.is_processing;
                    app.is_processing = false;
                    app.status = ProcessingStatus::Idle;
                    app.processing_started = None;
                    app.remote_resume_activity = None;
                    return changed;
                }
            }
            return false;
        }
        ServerEvent::TurnStarted { identity } => {
            app.reset_processing_interrupts();
            // A queued server turn can start before the prior turn's paced
            // output has drained. Settle that accepted terminal first, while
            // its identity is still current, instead of orphaning its local
            // request ID and letting it reject the new turn's Done.
            if let (Some(id), Some(previous)) = (
                app.deferred_stream_done_id,
                app.deferred_stream_done_identity.clone(),
            ) && app.remote_turn_fence.is_latest(&previous)
                && previous.runtime_generation == identity.runtime_generation
                && previous.turn_id < identity.turn_id
            {
                let ops = app.stream_buffer.flush();
                app.apply_stream_ops(ops);
                handle_server_event(
                    app,
                    ServerEvent::TurnEvent {
                        identity: previous,
                        text_frames: None,
                        event: Box::new(ServerEvent::Done { id }),
                    },
                    remote,
                );
            }
            let same_turn = app.remote_turn_fence.accepts(&identity);
            if !app.remote_turn_fence.start(&identity) {
                return false;
            }
            if !same_turn {
                app.deferred_stream_done_id = None;
                app.deferred_stream_done_identity = None;
                app.streaming.response_output.reset();
                app.record_rex_turn_outcome(None);
            }
            app.is_processing = true;
            app.processing_started.get_or_insert_with(Instant::now);
            app.last_stream_activity = Some(Instant::now());
            app.status = ProcessingStatus::Streaming;
            return true;
        }
        ServerEvent::TurnEvent {
            identity, event, ..
        } => {
            let paced_replay = matches!(&*event, ServerEvent::Done { .. })
                && app.deferred_stream_done_identity.as_ref() == Some(&identity)
                && app.remote_turn_fence.is_latest(&identity);
            if !(app.remote_turn_fence.accepts(&identity)
                || paced_replay
                || (matches!(&*event, ServerEvent::Interrupted)
                    && app.remote_turn_fence.is_latest(&identity)))
            {
                return false;
            }
            // Nested scopes could otherwise bypass this one validation boundary.
            if matches!(
                &*event,
                ServerEvent::TurnState { .. }
                    | ServerEvent::TurnStarted { .. }
                    | ServerEvent::TurnEvent { .. }
            ) {
                return false;
            }
            (*event, Some(identity))
        }
        event => (event, None),
    };
    if identity.is_none()
        && app.remote_turn_fence.scoped()
        && matches!(
            &event,
            ServerEvent::Interrupted
                | ServerEvent::TextDelta { .. }
                | ServerEvent::TextReplace { .. }
                | ServerEvent::TextSuffixReplace { .. }
                | ServerEvent::RetryRollback { .. }
                | ServerEvent::ReasoningDelta { .. }
                | ServerEvent::ReasoningDone { .. }
                | ServerEvent::ToolStart { .. }
                | ServerEvent::ToolInput { .. }
                | ServerEvent::ToolExec { .. }
                | ServerEvent::ToolDone { .. }
                | ServerEvent::BatchProgress { .. }
                | ServerEvent::ConnectionPhase { .. }
                | ServerEvent::UsageLimit { .. }
                | ServerEvent::StatusDetail { .. }
        )
    {
        return false;
    }
    let terminal = matches!(&event, ServerEvent::Done { .. } | ServerEvent::Error { .. });
    // Legacy control errors still use Error. Let their request-owned handlers
    // run, but never let an unscoped terminal settle an identity-aware turn.
    if terminal && identity.is_none() && app.remote_turn_fence.scoped() {
        if let ServerEvent::Error { id, message, .. } = &event {
            if app.pending_agent_model_request_id == Some(*id) {
                return handle_server_event_inner(app, event, remote);
            }
            if remote.finish_runtime_command(*id) {
                app.push_display_message(DisplayMessage::error(message.clone()));
                return true;
            }
        }
        if let ServerEvent::Done { id } | ServerEvent::Error { id, .. } = &event {
            if app.current_message_id == Some(*id) {
                if !app.remote_turn_fence.has_active_turn() {
                    // Validation/auth failures and synthetic control completions
                    // occur before turn acceptance, so they have no turn scope.
                    let rejected_id = *id;
                    let redraw = handle_server_event_inner(app, event, remote);
                    if !app.is_processing && app.current_message_id == Some(rejected_id) {
                        app.current_message_id = None;
                    }
                    return redraw;
                }
                if let ServerEvent::Error { message, .. } = &event {
                    let recovered = recover_rejected_queued_continuation(app);
                    if !recovered {
                        app.restore_failed_input_to_box();
                    }
                    app.clear_pending_remote_retry();
                    app.current_message_id = None;
                    remote.tool_events().clear();
                    // The rejected request never acquired this running turn.
                    // Preserve its stream, timing and identity-owned busy state.
                    app.is_processing = true;
                    if matches!(app.status, ProcessingStatus::Sending) {
                        app.status = ProcessingStatus::Thinking(Instant::now());
                    }
                    app.remote_resume_activity = Some(RemoteResumeActivity {
                        session_id: app.remote_session_id.as_deref().unwrap_or("").to_owned(),
                        observed_at: Instant::now(),
                        current_tool_name: None,
                    });
                    app.push_display_message(DisplayMessage::error(message.clone()));
                    return true;
                }
            }
            if app.usage_reset.invalidate_requests.remove(id).is_some() {
                app.usage_reset.refresh_usage = true;
                return true;
            }
        }
        return false;
    }
    let redraw = handle_server_event_inner(app, event, remote);
    if let Some(identity) = identity
        && terminal
    {
        if app.deferred_stream_done_id.is_some() {
            app.deferred_stream_done_identity = Some(identity);
        } else {
            app.remote_turn_fence.complete(&identity);
            app.deferred_stream_done_identity = None;
        }
    }
    redraw
}

/// Decide whether to defer applying remote session state because the server we
/// attached to is not running the binary we expect.
///
/// Precedence:
/// - The client independently measured the server's release version as strictly
///   older than its own clean release version -> defer. This wins even over the
///   server's own `server_has_update: Some(false)` self-report, because a stale
///   long-lived daemon legitimately reports "no newer binary to reload into"
///   (its `shared-server` channel still points at its own old build) while the
///   client can plainly see it is an older release. Trusting the server here is
///   exactly what left "current client, stale server" stuck (the daemon's reload
///   decision runs old code that can never drag itself forward). The newer
///   client is authoritative, so it defers and repairs the channel before
///   reloading.
/// - `Some(true)`: the server self-reported a newer binary on disk -> defer.
/// - `Some(false)`: the server is new enough to self-assess and found nothing
///   newer to reload into, AND the client could not prove it is older -> trust
///   it, do not fight it with a forced reload.
/// - `None`: the server is too old to self-report. Fall back to our own
///   client-side release-version comparison, which is the only signal that can
///   catch a pre-self-heal daemon.
pub(super) fn should_defer_history_for_runtime_identity_with_allow(
    server_has_update: Option<bool>,
    client_detected_stale: bool,
    allow_mismatch: bool,
) -> bool {
    if allow_mismatch {
        return false;
    }
    // A client-proven-older server always wins: never let an old daemon's
    // (locally correct but globally wrong) "no update" self-report veto the
    // client's own release-order comparison.
    if client_detected_stale {
        return true;
    }
    match server_has_update {
        Some(true) => true,
        Some(false) => false,
        None => false,
    }
}

// These gateway rejections require a different route or a later attempt, not
// another copy of the same prompt. Keep structured failover offers separate.
pub(super) fn hosted_route_rejection(message: &str) -> Option<&'static str> {
    let (_, failure) = message.split_once("turn failed (")?;
    let (_, detail) = failure.split_once("): turn execution or persistence failed: ")?;
    match detail.trim() {
        "selected serverless account is cooling down" => Some(
            "Jcode received your message, but this account is temporarily unavailable. Wait for it to recover or choose another account with /model.",
        ),
        "selected serverless account has exhausted its usage quota" => Some(
            "Jcode received your message, but this account is out of quota. Check /account for the reset or choose another account with /model.",
        ),
        detail
            if detail.starts_with("OpenAI API error 400 ")
                && detail.contains("not supported when using Codex with a ChatGPT account") =>
        {
            Some(
                "Jcode received your message, but this ChatGPT account cannot use the selected model. Choose a supported model with /model.",
            )
        }
        _ => None,
    }
}
