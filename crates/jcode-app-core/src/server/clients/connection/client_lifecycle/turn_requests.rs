//! Requests that start, steer or stop a turn.

use super::*;

pub(super) enum QueueWake {
    Recheck,
    Resume,
    Interrupt,
}

impl ClientConnection {
    pub(super) async fn dispatch_after_queue_change(
        &mut self,
        wake: QueueWake,
        id: u64,
        request_decoded_at: Instant,
    ) {
        if matches!(wake, QueueWake::Resume | QueueWake::Interrupt)
            && let Err(error) =
                crate::turn_activity::global().resume_after_exit(&self.client_session_id)
        {
            crate::logging::warn(&format!("Explicit send left the session stopped: {error}"));
        }
        if matches!(wake, QueueWake::Interrupt)
            && (self.client_is_processing
                || crate::turn_cancel_registry::has_active_turn(&self.client_session_id))
        {
            cancel_processing_message(
                &mut ProcessingState {
                    client_is_processing: &mut self.client_is_processing,
                    message_id: &mut self.processing_message_id,
                    session_id: &mut self.processing_session_id,
                    task: &mut self.processing_task,
                },
                &self.session_control,
                &self.client_event_tx,
                &SwarmStatusRefs {
                    members: &self.env.swarm_members,
                    swarms_by_id: &self.env.swarms_by_id,
                    event_history: &self.env.event_history,
                    event_counter: &self.env.event_counter,
                    event_tx: &self.env.swarm_event_tx,
                },
                Some(id),
                Some(request_decoded_at),
                Some(&self.env.sessions),
            )
            .await;
            // A cooperatively cancelled task may have published a
            // completion retaining the turn reservation. Release it
            // before attempting to start the selected prompt.
            reconcile_processing_completions(
                None,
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
        }

        match wake {
            QueueWake::Recheck => self.recheck_queued_prompt().await,
            QueueWake::Resume | QueueWake::Interrupt => {
                dispatch_queued_prompt!(self, true);
            }
        }
    }

    // Match direct sends. Existing pins survive registry refreshes, but
    // never persist a new, unknown mode in the queue during an update.
    pub(super) async fn known_queued_skill(&self, name: &str) -> anyhow::Result<bool> {
        if self.agent.try_lock().is_ok_and(|agent| {
            agent
                .session_for_history()
                .pinned_skill_names()
                .iter()
                .any(|pin| pin == name)
        }) {
            return Ok(true);
        }
        let dir = queued_skill_working_dir(&self.client_session_id, &self.initial_working_dir)?;
        let skills = self.registry.skills();
        let global = skills.read().await;
        let registry = crate::skill::SkillRegistry::effective_for_working_dir(
            &global,
            Some(std::path::Path::new(&dir)),
        );
        Ok(registry.get(name).is_some())
    }

    /// While a runtime update drains, a message for an idle session waits in the
    /// durable prompt queue instead of starting a turn the drain would have to
    /// wait for. The release, or a new daemon after the client reconnects,
    /// delivers it exactly once. Returns whether the message was taken.
    #[expect(
        clippy::too_many_arguments,
        reason = "Preserve the message payload during handoff"
    )]
    async fn park_behind_update(
        &mut self,
        id: u64,
        content: &str,
        images: &[(String, String)],
        system_reminder: Option<String>,
        active_skill: Option<String>,
        client_id: Option<String>,
        attachments: Vec<jcode_session_types::Attachment>,
    ) -> bool {
        use jcode_agent_runtime::QueuedMessageMode::AfterYield;
        if !crate::turn_activity::global().new_turns_paused(&self.client_session_id) {
            return false;
        }
        if let Some(name) = active_skill.as_deref() {
            let error = match self.known_queued_skill(name).await {
                Ok(true) => None,
                Ok(false) => Some(crate::skill::unknown_skill_message(name)),
                Err(error) => Some(format!("Cannot validate queued skill: {error}")),
            };
            if let Some(message) = error {
                send_client_event_best_effort(
                    &self.client_event_tx,
                    ServerEvent::Error {
                        id,
                        message,
                        retry_after_secs: None,
                    },
                    "client_lifecycle: held skill",
                );
                return true;
            }
            // A registry read may yield until after the admission release.
            if !crate::turn_activity::global().new_turns_paused(&self.client_session_id) {
                return false;
            }
        }
        let client_id = client_id.unwrap_or_else(|| crate::id::new_id("held"));
        let queued = self
            .session_control
            .enqueue_user_prompt_with_skill(
                client_id,
                content.to_owned(),
                images.to_vec(),
                AfterYield,
                system_reminder,
                active_skill,
                attachments,
                None,
                !crate::todo::is_auto_poke_message(content),
            )
            .and_then(|_| {
                // Explicit fresh input is already armed at insertion. Only an
                // observed yield allows the pre-existing FIFO to follow it.
                if super::super::state::turn_stop_log::last_turn_yielded(&self.client_session_id)
                    == Some(true)
                {
                    self.session_control.park_for_update()?;
                }
                Ok(())
            });
        if let Err(error) = queued {
            send_client_event_best_effort(
                &self.client_event_tx,
                ServerEvent::Error {
                    id,
                    message: format!("Could not queue the message behind the update: {error:#}"),
                    retry_after_secs: None,
                },
                "client_lifecycle: Error",
            );
            return true;
        }
        // A session that never ran a turn has no file yet. The replacement daemon
        // can deliver this prompt only to a session it can load by id. A locked
        // agent is running a turn, which persists the session itself.
        if let Ok(mut agent) = self.agent.try_lock()
            && let Err(error) = agent.persist_session_now()
        {
            crate::logging::warn(&format!(
                "Could not persist session {} for a prompt parked behind an update: {error:#}",
                self.client_session_id
            ));
        }
        if let Ok(prompts) = self.session_control.queued_user_prompts() {
            if crate::turn_activity::global()
                .defer_if_held(&self.client_session_id, prompts.len())
                .is_some()
            {
                send_client_event_best_effort(
                    &self.client_event_tx,
                    held_for_update_notice(),
                    "client_lifecycle: held for update",
                );
            } else {
                crate::bus::Bus::global().publish(crate::bus::BusEvent::TurnReleased(
                    self.client_session_id.clone(),
                ));
            }
            send_client_event_best_effort(
                &self.client_event_tx,
                ServerEvent::QueuedPrompts {
                    id,
                    prompts: prompts.clone(),
                },
                "client_lifecycle: QueuedPrompts",
            );
            super::super::state::fanout_peer_client_event(
                &self.env.swarm_members,
                &self.client_session_id,
                &self.client_connection_id,
                ServerEvent::QueuedPrompts { id: 0, prompts },
            )
            .await;
        }
        send_client_event_best_effort(
            &self.client_event_tx,
            ServerEvent::Done { id },
            "client_lifecycle: Done",
        );
        true
    }

    pub(super) async fn turn_requests(
        &mut self,
        request: Request,
        ctx: RequestContext<'_>,
    ) -> Result<Outcome> {
        let RequestContext {
            request_decoded_at, ..
        } = ctx;
        let pending_check = match super::super::client_session::PendingCheck::prepare(
            &request,
            self.client_is_processing,
            &mut self.stopped_submission,
            &self.client_session_id,
            &self.agent,
            &self.env.sessions,
        )
        .await
        {
            Ok(check) => check,
            Err(message) => {
                send_client_event_best_effort(
                    &self.client_event_tx,
                    ServerEvent::Error {
                        id: request.id(),
                        message: message.into(),
                        retry_after_secs: None,
                    },
                    "client_lifecycle: Error",
                );
                return Ok(Outcome::SkipEpilogue);
            }
        };
        match request {
            Request::Message {
                jarvis_voice,
                resume_cache_pause,
                id,
                mut content,
                mut images,
                attachments,
                system_reminder,
                active_skill,
                no_reply,
                reconcile_turn: _,
            } => {
                if pending_check.is_none()
                    && !no_reply
                    && !self.client_is_processing
                    && !attachments.is_empty()
                    && crate::turn_activity::global().new_turns_paused(&self.client_session_id)
                {
                    let queued = match super::super::attachment::normalize(attachments.clone()) {
                        Ok(queued) => queued,
                        Err(error) => {
                            send_client_event_best_effort(
                                &self.client_event_tx,
                                ServerEvent::Error {
                                    id,
                                    message: format!("Invalid attachment: {error:#}"),
                                    retry_after_secs: None,
                                },
                                "client_lifecycle: Error",
                            );
                            return Ok(Outcome::SkipEpilogue);
                        }
                    };
                    if self
                        .park_behind_update(
                            id,
                            &content,
                            &images,
                            system_reminder.clone(),
                            active_skill.clone(),
                            None,
                            queued,
                        )
                        .await
                    {
                        return Ok(Outcome::SkipEpilogue);
                    }
                }
                let mut attachment_data = None;
                if !attachments.is_empty() {
                    let prepared =
                        crate::session::session_path(&self.client_session_id).and_then(|path| {
                            super::super::attachment::prepare(
                                &path.with_extension("attachments"),
                                attachments,
                            )
                        });
                    match prepared {
                        Ok(prepared) => {
                            let display_content = content.clone();
                            prepared.apply_to(&mut content);
                            if !prepared.items.is_empty() {
                                attachment_data = Some(jcode_session_types::MessageAttachments {
                                    display_content,
                                    items: prepared.items,
                                });
                            }
                            images.extend(prepared.images);
                        }
                        Err(error) => {
                            send_client_event_best_effort(
                                &self.client_event_tx,
                                ServerEvent::Error {
                                    id,
                                    message: format!("Invalid attachment: {error:#}"),
                                    retry_after_secs: None,
                                },
                                "client_lifecycle: Error",
                            );
                            return Ok(Outcome::SkipEpilogue);
                        }
                    }
                }
                if !no_reply
                    && crate::tool::interactive::answer_with_text(
                        &self.client_session_id,
                        &content,
                        images.clone(),
                    )
                {
                    send_client_event_best_effort(
                        &self.client_event_tx,
                        ServerEvent::Done { id },
                        "client_lifecycle: Done",
                    );
                    return Ok(Outcome::SkipEpilogue);
                }
                if no_reply {
                    append_context_message(
                        id,
                        &content,
                        images,
                        attachment_data,
                        &self.client_session_id,
                        self.client_is_processing,
                        &self.agent,
                        &self.client_event_tx,
                    )
                    .await;
                    return Ok(Outcome::SkipEpilogue);
                }
                if (!content.trim().is_empty() || !images.is_empty())
                    && !crate::todo::is_auto_poke_message(&content)
                    && let Err(error) =
                        crate::turn_activity::global().resume(&self.client_session_id)
                {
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
                let start_reservation = (!self.client_is_processing)
                    .then(|| crate::turn_activity::global().admit_turn(&self.client_session_id));
                if pending_check.is_some()
                    && let Some(Err(error)) = &start_reservation
                {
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
                if pending_check.is_none()
                    && matches!(start_reservation, Some(Err(_)))
                    && self
                        .park_behind_update(
                            id,
                            &content,
                            &images,
                            system_reminder.clone(),
                            active_skill.clone(),
                            None,
                            Vec::new(),
                        )
                        .await
                {
                    return Ok(Outcome::SkipEpilogue);
                }
                if !self.client_is_processing {
                    // A live resume cannot replace stdin routing while the old
                    // turn owns the agent. Restore it when this client starts a
                    // later turn, without reviving any disconnected prompt.
                    if self.continue_on_disconnect
                        && let Ok(mut agent) = self.agent.try_lock()
                    {
                        agent.set_stdin_request_tx(self.stdin_req_tx.clone());
                    }
                    let mut connections = self.env.client_connections.write().await;
                    if let Some(info) = connections.get_mut(&self.client_connection_id) {
                        info.is_processing = true;
                        info.current_tool_name = None;
                    }
                }
                let peer_content = if let Some(data) = &attachment_data {
                    let mut display = data.display_content.clone();
                    for item in &data.items {
                        let label = match item {
                            jcode_session_types::StoredAttachment::File { name, .. } => {
                                format!("[{name}]")
                            }
                            jcode_session_types::StoredAttachment::PastedText { text, anchor } => {
                                if let Some(anchor) = anchor {
                                    let marker = jcode_session_types::paste_marker(*anchor);
                                    let label = jcode_session_types::paste_label(*anchor, text);
                                    if display.contains(&marker) {
                                        display = display.replacen(&marker, &label, 1);
                                        continue;
                                    }
                                    label
                                } else {
                                    format!("[Pasted text, {} lines]", text.lines().count().max(1))
                                }
                            }
                            jcode_session_types::StoredAttachment::Unknown => continue,
                        };
                        if !display.is_empty() {
                            display.push('\n');
                        }
                        display.push_str(&label);
                    }
                    display
                } else {
                    content.clone()
                };
                let reused_input = super::client_processing::start_processing_message_with_retry(
                    Some(&self.env.sessions),
                    Some(&mut self.account_retry),
                    ProcessingMessage {
                        inline_html: crate::tool::inline_html::advertised(
                            self.connection_client_name.as_deref(),
                        ),
                        attachment_data,
                        jarvis_voice,
                        resume_cache_pause,
                        id,
                        queued_client_id: None,
                        content,
                        images,
                        system_reminder,
                        active_skill,
                        pending_check,
                        server_failover: self.supports_server_failover,
                    },
                    &self.client_session_id,
                    &mut ProcessingState {
                        client_is_processing: &mut self.client_is_processing,
                        message_id: &mut self.processing_message_id,
                        session_id: &mut self.processing_session_id,
                        task: &mut self.processing_task,
                    },
                    &self.agent,
                    &self.client_event_tx,
                    &self.processing_done_tx,
                    self.active_terminal_env.clone(),
                    &SwarmStatusRefs {
                        members: &self.env.swarm_members,
                        swarms_by_id: &self.env.swarms_by_id,
                        event_history: &self.env.event_history,
                        event_counter: &self.env.event_counter,
                        event_tx: &self.env.swarm_event_tx,
                    },
                )
                .await;
                drop(start_reservation);
                // Other windows attached to this session only see the turn's
                // stream events, never the message that started it. Tell them
                // so the prompt (or auto-poke notice) shows up everywhere.
                if !self.client_is_processing
                    && let Some(info) = self
                        .env
                        .client_connections
                        .write()
                        .await
                        .get_mut(&self.client_connection_id)
                {
                    info.is_processing = false;
                }
                if !reused_input
                    && self.processing_message_id == Some(id)
                    && !peer_content.trim().is_empty()
                {
                    super::super::state::fanout_peer_client_event(
                        &self.env.swarm_members,
                        &self.client_session_id,
                        &self.client_connection_id,
                        if jarvis_voice {
                            ServerEvent::SoftInterruptInjected {
                                author: None,
                                timestamp_ms: None,
                                content: peer_content,
                                display_role: Some("jarvis_user".into()),
                                point: "turn_start".into(),
                                tools_skipped: None,
                                client_ids: Vec::new(),
                            }
                        } else {
                            ServerEvent::PeerUserMessage {
                                content: peer_content,
                            }
                        },
                    )
                    .await;
                }
            }
            Request::CancelRollout { id, rollout_id } => {
                let event = match crate::server::rollout::cancel(&rollout_id) {
                    Ok(()) => ServerEvent::Done { id },
                    Err(error) => ServerEvent::Error {
                        id,
                        message: error.to_string(),
                        retry_after_secs: None,
                    },
                };
                send_client_event_best_effort(
                    &self.client_event_tx,
                    event,
                    "client_lifecycle: cancel rollout",
                );
            }
            Request::Cancel { id } => {
                cancel_processing_message(
                    &mut ProcessingState {
                        client_is_processing: &mut self.client_is_processing,
                        message_id: &mut self.processing_message_id,
                        session_id: &mut self.processing_session_id,
                        task: &mut self.processing_task,
                    },
                    &self.session_control,
                    &self.client_event_tx,
                    &SwarmStatusRefs {
                        members: &self.env.swarm_members,
                        swarms_by_id: &self.env.swarms_by_id,
                        event_history: &self.env.event_history,
                        event_counter: &self.env.event_counter,
                        event_tx: &self.env.swarm_event_tx,
                    },
                    Some(id),
                    Some(request_decoded_at),
                    Some(&self.env.sessions),
                )
                .await;
                if !self.client_is_processing {
                    let mut connections = self.env.client_connections.write().await;
                    if let Some(info) = connections.get_mut(&self.client_connection_id) {
                        info.is_processing = false;
                        info.current_tool_name = None;
                    }
                }
            }
            Request::RetryEgress { .. } => {
                crate::egress_wait::retry_now(&self.client_session_id);
            }
            Request::FinishNow { id } => {
                if !crate::turn_cancel_registry::request_finish(
                    &self.client_session_id,
                    "Requested by the user",
                ) {
                    send_client_event_best_effort(
                        &self.client_event_tx,
                        ServerEvent::Error {
                            id,
                            message: "No active turn to finish.".into(),
                            retry_after_secs: None,
                        },
                        "client_lifecycle: FinishNow",
                    );
                }
            }
            Request::SoftInterrupt {
                jarvis_voice,
                id,
                content,
                images,
                urgent,
                client_id,
            } => {
                if (!content.trim().is_empty() || !images.is_empty())
                    && !crate::todo::is_auto_poke_message(&content)
                    && let Err(error) =
                        crate::turn_activity::global().resume(&self.client_session_id)
                {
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
                if crate::tool::interactive::answer_with_text(
                    &self.client_session_id,
                    &content,
                    images.clone(),
                ) {
                    send_client_event_best_effort(
                        &self.client_event_tx,
                        ServerEvent::SoftInterruptInjected {
                            author: None,
                            timestamp_ms: None,
                            content,
                            display_role: None,
                            point: "ask_answer".to_string(),
                            tools_skipped: None,
                            client_ids: client_id.into_iter().collect(),
                        },
                        "client_lifecycle: SoftInterruptInjected",
                    );
                    return Ok(Outcome::SkipEpilogue);
                }
                // A soft interrupt has somewhere to go only while a turn is
                // active. When the session is idle, queueing it would strand
                // the user's prompt until an unrelated future message starts
                // a turn. Claim the idle session and process it as the next
                // user message instead. The connection-map claim is atomic
                // with the cross-client busy check, so two attachments cannot
                // both decide that the same session is idle.
                let receipt_reservation = if pending_check.is_some() {
                    match crate::turn_activity::global().admit_turn(&self.client_session_id) {
                        Ok(reservation) => Some(reservation),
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
                } else {
                    None
                };
                let start_idle_turn = {
                    let mut connections = self.env.client_connections.write().await;
                    let active_turn_registered =
                        !crate::turn_cancel_registry::active_turn_signals(&self.client_session_id)
                            .is_empty();
                    let session_connection_busy = connections.values().any(|info| {
                        info.session_id == self.client_session_id && info.is_processing
                    });
                    let start = should_start_idle_soft_interrupt(
                        self.client_is_processing,
                        active_turn_registered,
                        session_connection_busy,
                    );
                    if start && let Some(info) = connections.get_mut(&self.client_connection_id) {
                        info.is_processing = true;
                    }
                    start
                };
                if start_idle_turn
                    && pending_check.is_none()
                    && self
                        .park_behind_update(
                            id,
                            &content,
                            &images,
                            None,
                            None,
                            client_id.clone(),
                            Vec::new(),
                        )
                        .await
                {
                    let mut connections = self.env.client_connections.write().await;
                    if let Some(info) = connections.get_mut(&self.client_connection_id) {
                        info.is_processing = false;
                    }
                } else if start_idle_turn {
                    let accepted_content = content.clone();
                    super::client_processing::start_processing_message_with_retry(
                        Some(&self.env.sessions),
                        None,
                        ProcessingMessage {
                            inline_html: crate::tool::inline_html::advertised(
                                self.connection_client_name.as_deref(),
                            ),
                            attachment_data: None,
                            jarvis_voice,
                            resume_cache_pause: false,
                            id,
                            queued_client_id: None,
                            content,
                            images,
                            system_reminder: None,
                            active_skill: None,
                            pending_check,
                            server_failover: self.supports_server_failover,
                        },
                        &self.client_session_id,
                        &mut ProcessingState {
                            client_is_processing: &mut self.client_is_processing,
                            message_id: &mut self.processing_message_id,
                            session_id: &mut self.processing_session_id,
                            task: &mut self.processing_task,
                        },
                        &self.agent,
                        &self.client_event_tx,
                        &self.processing_done_tx,
                        self.active_terminal_env.clone(),
                        &SwarmStatusRefs {
                            members: &self.env.swarm_members,
                            swarms_by_id: &self.env.swarms_by_id,
                            event_history: &self.env.event_history,
                            event_counter: &self.env.event_counter,
                            event_tx: &self.env.swarm_event_tx,
                        },
                    )
                    .await;
                    // Ack only confirms receipt, not injection. TUI callers
                    // have no SDK client_id, but still retain a queued preview
                    // until this pickup event. Publish only after acceptance:
                    // a rejected prompt must remain recoverable by its caller.
                    if self.processing_message_id == Some(id) {
                        send_client_event_best_effort(
                            &self.client_event_tx,
                            ServerEvent::SoftInterruptInjected {
                                author: None,
                                timestamp_ms: None,
                                content: accepted_content,
                                display_role: jarvis_voice.then(|| "jarvis_user".to_owned()),
                                point: "turn_start".to_string(),
                                tools_skipped: None,
                                client_ids: client_id.into_iter().collect(),
                            },
                            "client_lifecycle: SoftInterruptInjected",
                        );
                    }
                    if !self.client_is_processing {
                        let mut connections = self.env.client_connections.write().await;
                        if let Some(info) = connections.get_mut(&self.client_connection_id) {
                            info.is_processing = false;
                        }
                    }
                } else if pending_check.is_some() {
                    send_client_event_best_effort(
                        &self.client_event_tx,
                        ServerEvent::Error {
                            id,
                            message: crate::serverless_client::UNVERIFIED.into(),
                            retry_after_secs: None,
                        },
                        "client_lifecycle: Error",
                    );
                } else {
                    queue_soft_interrupt(
                        id,
                        content,
                        images,
                        urgent,
                        jarvis_voice,
                        client_id,
                        &self.session_control,
                        &self.client_event_tx,
                    );
                }
                drop(receipt_reservation);
            }
            Request::CancelSoftInterrupts { id, .. }
                if self.session_control.needs_queue_refresh() =>
            {
                send_client_event_best_effort(
                    &self.client_event_tx,
                    ServerEvent::Error {
                        id,
                        message: "Session queue unavailable while reconnecting".into(),
                        retry_after_secs: None,
                    },
                    "client_lifecycle: Error",
                );
            }
            Request::CancelSoftInterrupts { id, client_ids } => match client_ids {
                Some(client_ids) => cancel_soft_interrupts_by_id(
                    id,
                    &self.client_session_id,
                    &client_ids,
                    &self.session_control,
                    &self.client_event_tx,
                ),
                None => clear_soft_interrupts(
                    id,
                    &self.client_session_id,
                    &self.session_control,
                    &self.client_event_tx,
                ),
            },
            Request::BackgroundTasks { id, .. } => {
                let reply = ServerEvent::Error {
                    id,
                    message: "Background task inspection requires a separate connection".into(),
                    retry_after_secs: None,
                };
                send_client_event_best_effort(&self.client_event_tx, reply, "background tasks");
            }
            Request::BackgroundTool { id } => {
                move_tool_to_background(id, &self.session_control, &self.client_event_tx);
            }
            other => unreachable!("request {other:?} is not a turn request"),
        }
        Ok(Outcome::Next)
    }
}
