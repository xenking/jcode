//! Requests about the attached session itself and liveness.

use super::*;

impl ClientConnection {
    pub(super) async fn session_requests(&mut self, request: Request) -> Result<Outcome> {
        match request {
            Request::Clear { id } => {
                if reject_if_agent_busy_for_request(
                    id,
                    "clear",
                    &self.client_session_id,
                    self.client_is_processing,
                    &self.agent,
                    &self.client_event_tx,
                ) {
                    return Ok(Outcome::SkipEpilogue);
                }
                self.agent = crate::hooks::with_client_terminal_env(
                    self.active_terminal_env.clone(),
                    handle_clear_session(
                        id,
                        self.client_selfdev,
                        &mut self.client_session_id,
                        &self.client_connection_id,
                        &self.agent,
                        &self.provider,
                        &self.registry,
                        &self.env.sessions,
                        &self.env.shutdown_signals,
                        &self.env.soft_interrupt_queues,
                        &self.env.client_connections,
                        &self.env.swarm_members,
                        &self.env.swarms_by_id,
                        &self.env.file_touch,
                        &self.env.channel_subscriptions,
                        &self.env.channel_subscriptions_by_session,
                        &self.env.swarm_plans,
                        &self.env.event_history,
                        &self.env.event_counter,
                        &self.env.swarm_event_tx,
                        &self.client_event_tx,
                    ),
                )
                .await;
                self.session_control = refresh_session_control_handle(
                    &self.client_session_id,
                    &self.agent,
                    &self.env.shutdown_signals,
                    &self.env.soft_interrupt_queues,
                )
                .await;
            }
            request @ (Request::Rewind { id, .. } | Request::RewindTranscript { id, .. }) => {
                if self.client_is_processing {
                    send_client_event_best_effort(
                        &self.client_event_tx,
                        ServerEvent::Error {
                            id,
                            message: "Cannot rewind while a turn is processing.".to_string(),
                            retry_after_secs: None,
                        },
                        "client_lifecycle: Error",
                    );
                    return Ok(Outcome::SkipEpilogue);
                }

                let rewind_result = {
                    let mut agent_guard = self.agent.lock().await;
                    match request {
                        Request::Rewind { message_index, .. } => {
                            agent_guard.rewind_to_message(message_index)
                        }
                        Request::RewindTranscript { target, .. } => {
                            agent_guard.rewind_transcript(&target)
                        }
                        _ => unreachable!(),
                    }
                };

                match rewind_result {
                    Ok(removed) => {
                        crate::logging::info(&format!(
                            "Rewound session {} (removed {})",
                            self.client_session_id, removed
                        ));
                        if handle_get_history(
                            id,
                            &self.client_session_id,
                            self.client_is_processing,
                            &self.agent,
                            &self.provider,
                            &self.env.sessions,
                            &self.env.client_connections,
                            &self.env.client_count,
                            &self.writer,
                            &self.env.server_name,
                            &self.env.server_icon,
                            None,
                            self.supports_pdf_panels,
                            self.supports_turn_identity,
                            None,
                        )
                        .await
                        .is_err()
                        {
                            return Ok(Outcome::Close);
                        }
                        // The truncated History replaces the client transcript
                        // (dropping the inline plan graph); re-send the plan so
                        // the diagram comes back.
                        send_swarm_plan_to_session(
                            &self.client_session_id,
                            &self.env.swarm_members,
                            &self.env.swarm_plans,
                        )
                        .await;
                    }
                    Err(message) => {
                        send_client_event_best_effort(
                            &self.client_event_tx,
                            ServerEvent::Error {
                                id,
                                message,
                                retry_after_secs: None,
                            },
                            "client_lifecycle: Error",
                        );
                    }
                }
            }
            Request::RewindUndo { id } => {
                if self.client_is_processing {
                    send_client_event_best_effort(
                        &self.client_event_tx,
                        ServerEvent::Error {
                            id,
                            message: "Cannot undo rewind while a turn is processing.".to_string(),
                            retry_after_secs: None,
                        },
                        "client_lifecycle: Error",
                    );
                    return Ok(Outcome::SkipEpilogue);
                }

                let undo_result = {
                    let mut agent_guard = self.agent.lock().await;
                    agent_guard.undo_rewind()
                };

                match undo_result {
                    Ok(restored) => {
                        crate::logging::info(&format!(
                            "Undid rewind for session {} (restored {})",
                            self.client_session_id, restored
                        ));
                        if handle_get_history(
                            id,
                            &self.client_session_id,
                            self.client_is_processing,
                            &self.agent,
                            &self.provider,
                            &self.env.sessions,
                            &self.env.client_connections,
                            &self.env.client_count,
                            &self.writer,
                            &self.env.server_name,
                            &self.env.server_icon,
                            None,
                            self.supports_pdf_panels,
                            self.supports_turn_identity,
                            None,
                        )
                        .await
                        .is_err()
                        {
                            return Ok(Outcome::Close);
                        }
                        // Same as rewind: restore the inline plan graph after
                        // the transcript replacement.
                        send_swarm_plan_to_session(
                            &self.client_session_id,
                            &self.env.swarm_members,
                            &self.env.swarm_plans,
                        )
                        .await;
                    }
                    Err(message) => {
                        send_client_event_best_effort(
                            &self.client_event_tx,
                            ServerEvent::Error {
                                id,
                                message,
                                retry_after_secs: None,
                            },
                            "client_lifecycle: Error",
                        );
                    }
                }
            }
            // Only a dedicated connection serves these; a session connection
            // must not pretend to.
            Request::DesktopStateGet { id, .. }
            | Request::DesktopStatePut { id, .. }
            | Request::DesktopStateSubscribe { id, .. } => {
                send_client_event_best_effort(
                    &self.client_event_tx,
                    ServerEvent::Error {
                        id,
                        message: "Desktop state needs a dedicated connection, not a session".into(),
                        retry_after_secs: None,
                    },
                    "client_lifecycle: desktop state on a session connection",
                );
            }
            Request::Ping { id } => {
                let event = super::super::session_connections::connection_presence_pong(
                    id,
                    &self.env.client_connections,
                    &self.env.swarm_members,
                );
                let json = encode_event(&event);
                let mut w = self.writer.lock().await;
                if w.write_all(json.as_bytes()).await.is_err() {
                    return Ok(Outcome::Close);
                }
            }
            Request::OpenrigHostIdentity { id } => {
                let mut event = super::super::session_connections::connection_presence_pong(
                    id,
                    &self.env.client_connections,
                    &self.env.swarm_members,
                );
                if let Some(host_id) =
                    super::super::client_lightweight_control::openrig_host_identity().await
                    && let ServerEvent::Pong { capabilities, .. } = &mut event
                {
                    capabilities.push(format!("openrig_self_host_id={host_id}"));
                }
                let json = encode_event(&event);
                let mut w = self.writer.lock().await;
                if w.write_all(json.as_bytes()).await.is_err() {
                    return Ok(Outcome::Close);
                }
            }
            Request::PrepareDisconnect { id } => {
                drop(crate::tool::sdk::ConnectionGuard(
                    self.client_connection_id.clone(),
                ));
                let json = encode_event(&ServerEvent::Done { id });
                let mut w = self.writer.lock().await;
                if w.write_all(json.as_bytes()).await.is_err() {
                    return Ok(Outcome::Close);
                }
            }
            Request::GetTodos { .. } => {
                let event =
                    super::super::client_writer::todos_snapshot_event(&self.client_session_id);
                self.last_pushed_todos = todos_event_key(&event);
                send_client_event_best_effort(
                    &self.client_event_tx,
                    event,
                    "client_lifecycle: forwarded event",
                );
            }
            Request::GetState { id } => {
                if handle_get_state(
                    id,
                    &self.client_session_id,
                    self.client_is_processing,
                    self.session_control.pending_soft_interrupt_count(),
                    self.stdin_attachment
                        .as_ref()
                        .filter(|attachment| attachment.session_is(&self.client_session_id))
                        .map(crate::tool::interactive::Attachment::pending_ask_ids),
                    &self.env.sessions,
                    &self.writer,
                )
                .await
                .is_err()
                {
                    return Ok(Outcome::Close);
                }
            }
            Request::CloseSession { id, session_id } => {
                match self.close_session(&session_id).await {
                    Ok(Some(dropped_queued_prompts)) => {
                        send_client_event_best_effort(
                            &self.client_event_tx,
                            ServerEvent::SessionClosed {
                                id,
                                session_id,
                                dropped_queued_prompts,
                            },
                            "client_lifecycle: SessionClosed",
                        );
                        return Ok(Outcome::SkipEpilogue);
                    }
                    Ok(None) => return Ok(Outcome::Close),
                    Err(error) => {
                        send_client_event_best_effort(
                            &self.client_event_tx,
                            ServerEvent::Error {
                                id,
                                message: error.to_string(),
                                retry_after_secs: None,
                            },
                            "client_lifecycle: Error",
                        );
                        return Ok(Outcome::SkipEpilogue);
                    }
                }
            }
            other => unreachable!("request {other:?} is not a session request"),
        }
        Ok(Outcome::Next)
    }

    /// Stop a session through the shared stop path, release it from memory,
    /// and detach this connection so a later attach reopens it from disk.
    async fn close_session(&mut self, session_id: &str) -> anyhow::Result<Option<u32>> {
        validate_close_target(&self.env, session_id).await?;
        let dropped = queued_user_prompt_count(&self.env, session_id).await;
        let sessions = Arc::clone(&self.env.sessions);
        let client_connections = Arc::clone(&self.env.client_connections);
        let swarm_members = Arc::clone(&self.env.swarm_members);
        let swarms_by_id = Arc::clone(&self.env.swarms_by_id);
        let swarm_coordinators = Arc::clone(&self.env.swarm_coordinators);
        let swarm_plans = Arc::clone(&self.env.swarm_plans);
        let channel_subscriptions = Arc::clone(&self.env.channel_subscriptions);
        let channel_subscriptions_by_session =
            Arc::clone(&self.env.channel_subscriptions_by_session);
        let event_history = Arc::clone(&self.env.event_history);
        let event_counter = Arc::clone(&self.env.event_counter);
        let swarm_event_tx = self.env.swarm_event_tx.clone();
        let soft_interrupt_queues = Arc::clone(&self.env.soft_interrupt_queues);
        let await_members_runtime = self.env.await_members_runtime.clone();
        let target = session_id.to_string();
        let stop = async move {
            let handles = crate::server::comm_session::stop_tree::StopTreeHandles {
                sessions: &sessions,
                client_connections: &client_connections,
                swarm_members: &swarm_members,
                swarms_by_id: &swarms_by_id,
                swarm_coordinators: &swarm_coordinators,
                swarm_plans: &swarm_plans,
                channel_subscriptions: &channel_subscriptions,
                channel_subscriptions_by_session: &channel_subscriptions_by_session,
                event_history: &event_history,
                event_counter: &event_counter,
                swarm_event_tx: &swarm_event_tx,
                soft_interrupt_queues: &soft_interrupt_queues,
                await_members_runtime: &await_members_runtime,
            };
            crate::server::comm_session::stop_tree::close_local_session(
                target,
                "Closed through the harness API".to_string(),
                &handles,
            )
            .await
        };
        tokio::pin!(stop);
        let stop_result = loop {
            tokio::select! {
                result = &mut stop => break result,
                done = self.processing_done_rx.recv() => {
                    if let Some(done) = done {
                        let completion = reconcile_processing_completions(
                            Some(done),
                            &mut self.processing_done_rx,
                            &mut ProcessingState {
                                client_is_processing: &mut self.client_is_processing,
                                message_id: &mut self.processing_message_id,
                                session_id: &mut self.processing_session_id,
                                task: &mut self.processing_task,
                            },
                            &self.client_connection_id,
                            &self.env.client_connections,
                            &SwarmStatusRefs {
                                members: &self.env.swarm_members,
                                swarms_by_id: &self.env.swarms_by_id,
                                event_history: &self.env.event_history,
                                event_counter: &self.env.event_counter,
                                event_tx: &self.env.swarm_event_tx,
                            },
                        )
                        .await;
                        if let Some(success) = completion
                            && self.client_session_id != session_id
                        {
                            dispatch_queued_prompt!(self, !success);
                        }
                    }
                }
            }
        };
        stop_result?;
        finalize_closed_session(&self.env, session_id).await;
        if self.client_session_id == session_id {
            crate::server::unregister_session_event_sender(
                &self.env.swarm_members,
                session_id,
                &self.client_connection_id,
            )
            .await;
            self.stdin_attachment = None;
            drop(crate::tool::sdk::ConnectionGuard(
                self.client_connection_id.clone(),
            ));
            let provider = Arc::clone(&self.provider);
            let registry = self.registry.clone();
            let working_dir = self.initial_working_dir.clone();
            let mut placeholder =
                crate::hooks::with_client_terminal_env(self.active_terminal_env.clone(), async {
                    crate::server::run_blocking_io(move || {
                        Agent::new_provisional_with_initial_working_dir(
                            provider,
                            registry,
                            Some(&working_dir),
                        )
                    })
                })
                .await;
            placeholder.set_memory_enabled(crate::config::config().features.memory);
            let new_id = placeholder.session_id().to_string();
            let friendly_name = placeholder.session_short_name().map(str::to_string);
            let session_control = SessionControlHandle::new(
                new_id.clone(),
                placeholder.soft_interrupt_queue(),
                placeholder.background_tool_signal(),
                placeholder.graceful_shutdown_signal(),
            )
            .with_provider(placeholder.provider_handle());
            let agent = Arc::new(Mutex::new(placeholder));
            self.env
                .sessions
                .register_new(new_id.clone(), Arc::clone(&agent))
                .await?;
            self.env
                .shutdown_signals
                .write()
                .await
                .insert(new_id.clone(), session_control.stop_current_turn_signal());
            register_session_interrupt_queue(
                &self.env.soft_interrupt_queues,
                &new_id,
                agent.lock().await.soft_interrupt_queue(),
            )
            .await;
            *self.env.global_session_id.write().await = new_id.clone();
            self.session_control = session_control;
            self.agent = agent;
            self.client_session_id = new_id.clone();
            self.friendly_name = friendly_name;
            self.provisional_session = true;
            let mut connections = self.env.client_connections.write().await;
            if let Some(info) = connections.get_mut(&self.client_connection_id) {
                info.session_id = new_id;
                info.is_processing = false;
                info.current_tool_name = None;
            }
            self.client_subscribed = false;
        }
        let detached =
            detach_other_connections(&self.env, session_id, &self.client_connection_id).await;
        let superseded = wait_for_detached_connections(
            &self.env,
            &detached,
            Some((&self.client_connection_id, &self.client_session_id)),
        )
        .await;
        release_close_fence(session_id);
        Ok((!superseded).then(|| dropped.min(u32::MAX as usize) as u32))
    }
}

async fn validate_close_target(env: &super::ClientEnv, session_id: &str) -> anyhow::Result<()> {
    if !env.sessions.contains(session_id).await
        && let Err(error) = crate::session::Session::load_startup_stub(session_id)
    {
        anyhow::bail!(
            "Unknown session '{session_id}' or session could not be loaded for attachment: {error:#}"
        );
    }
    Ok(())
}

async fn queued_user_prompt_count(env: &super::ClientEnv, session_id: &str) -> usize {
    let count = |item: &&jcode_agent_runtime::SoftInterruptMessage| {
        item.source == SoftInterruptSource::User && !item.mode.is_in_flight()
    };
    let queue = env
        .soft_interrupt_queues
        .read()
        .await
        .get(session_id)
        .cloned();
    if let Some(queue) = queue {
        return queue
            .lock()
            .map(|items| items.iter().filter(count).count())
            .unwrap_or(0);
    }
    if let Some(agent) = env.sessions.get(session_id).await
        && let Ok(guard) = agent.try_lock()
    {
        let queue = guard.soft_interrupt_queue();
        if let Ok(items) = queue.lock() {
            return items.iter().filter(count).count();
        }
    }
    crate::soft_interrupt_store::load(session_id)
        .map(|items| items.iter().filter(count).count())
        .unwrap_or(0)
}

async fn finalize_closed_session(env: &super::ClientEnv, session_id: &str) {
    drop(crate::server::remove_session_entry(&env.sessions, session_id).await);
    crate::server::remove_session_interrupt_queue(&env.soft_interrupt_queues, session_id).await;
    crate::server::remove_background_tool_signal(session_id);
    env.shutdown_signals.write().await.remove(session_id);
}

fn release_close_fence(session_id: &str) {
    if let Err(error) = crate::turn_activity::global().resume(session_id) {
        crate::logging::warn(&format!(
            "Could not release close stop fence for {session_id}: {error}"
        ));
    }
}

async fn detach_other_connections(
    env: &super::ClientEnv,
    session_id: &str,
    keep_connection_id: &str,
) -> Vec<String> {
    let mut disconnects = Vec::new();
    let mut stale_connections = Vec::new();
    {
        let mut connections = env.client_connections.write().await;
        for info in connections.values_mut() {
            if info.session_id == session_id && info.client_id != keep_connection_id {
                info.session_id.clear();
                info.is_processing = false;
                info.current_tool_name = None;
                stale_connections.push(info.client_id.clone());
                disconnects.push((info.client_id.clone(), info.disconnect_tx.clone()));
            }
        }
    }
    for connection_id in &stale_connections {
        crate::server::unregister_session_event_sender(
            &env.swarm_members,
            session_id,
            connection_id,
        )
        .await;
    }
    for (connection_id, disconnect) in disconnects {
        if disconnect.send(()).is_err() {
            crate::logging::debug(&format!(
                "Close could not notify detached connection {connection_id}"
            ));
        }
    }
    stale_connections
}

async fn wait_for_detached_connections(
    env: &super::ClientEnv,
    connection_ids: &[String],
    self_identity: Option<(&str, &str)>,
) -> bool {
    if connection_ids.is_empty() {
        return self_connection_detached(env, self_identity).await;
    }
    loop {
        let (remaining, superseded) = {
            let connections = env.client_connections.read().await;
            let remaining = connection_ids
                .iter()
                .filter(|connection_id| connections.contains_key(*connection_id))
                .count();
            let superseded = self_identity.is_some_and(|(connection_id, session_id)| {
                connections
                    .get(connection_id)
                    .is_some_and(|info| info.session_id != session_id)
            });
            (remaining, superseded)
        };
        if superseded {
            return true;
        }
        if remaining == 0 {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn self_connection_detached(
    env: &super::ClientEnv,
    self_identity: Option<(&str, &str)>,
) -> bool {
    let Some((connection_id, session_id)) = self_identity else {
        return false;
    };
    env.client_connections
        .read()
        .await
        .get(connection_id)
        .is_some_and(|info| info.session_id != session_id)
}

/// Close a session on a connection that has not subscribed to a session yet.
pub(super) async fn close_session_unattached(
    env: &super::ClientEnv,
    session_id: &str,
) -> anyhow::Result<u32> {
    validate_close_target(env, session_id).await?;
    let dropped = queued_user_prompt_count(env, session_id).await;
    let handles = crate::server::comm_session::stop_tree::StopTreeHandles {
        sessions: &env.sessions,
        client_connections: &env.client_connections,
        swarm_members: &env.swarm_members,
        swarms_by_id: &env.swarms_by_id,
        swarm_coordinators: &env.swarm_coordinators,
        swarm_plans: &env.swarm_plans,
        channel_subscriptions: &env.channel_subscriptions,
        channel_subscriptions_by_session: &env.channel_subscriptions_by_session,
        event_history: &env.event_history,
        event_counter: &env.event_counter,
        swarm_event_tx: &env.swarm_event_tx,
        soft_interrupt_queues: &env.soft_interrupt_queues,
        await_members_runtime: &env.await_members_runtime,
    };
    crate::server::comm_session::stop_tree::close_local_session(
        session_id.to_string(),
        "Closed through the harness API".to_string(),
        &handles,
    )
    .await?;
    finalize_closed_session(env, session_id).await;
    let detached = detach_other_connections(env, session_id, "").await;
    wait_for_detached_connections(env, &detached, None).await;
    release_close_fence(session_id);
    Ok(dropped.min(u32::MAX as usize) as u32)
}
