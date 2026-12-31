use super::*;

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
