use super::*;

impl ClientConnection {
    pub(super) async fn handle_queue_control(
        &mut self,
        request: Request,
        request_decoded_at: Instant,
    ) {
        let mut interrupt = false;
        let mut dispatch_if_idle = false;
        let mut explicit_send = false;
        let mut already_delivered = None;
        let mut removal = None;
        let mut edit_outcome = None;
        let (id, result) = match request {
            Request::QueuePrompt {
                id,
                client_id,
                content,
                images,
                attachments,
                mode,
                author,
                mut system_reminder,
                mut active_skill,
                run_skill,
            } => {
                let attachments = match super::super::super::attachment::normalize(attachments) {
                    Ok(attachments) => attachments,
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
                        return;
                    }
                };
                if let Some(name) = run_skill.as_deref() {
                    match self.prepare_typed_skill_turn(name, &content).await {
                        Ok(skill) => {
                            system_reminder = Some(match system_reminder {
                                Some(previous) => {
                                    format!("{previous}\n\n{}", skill.reminder)
                                }
                                None => skill.reminder,
                            });
                            active_skill = None;
                        }
                        Err(error) => {
                            send_client_event_best_effort(
                                &self.client_event_tx,
                                ServerEvent::Error {
                                    id,
                                    message: error.to_string(),
                                    retry_after_secs: None,
                                },
                                "client_lifecycle: queued skill invocation",
                            );
                            return;
                        }
                    }
                } else if let Some(name) = active_skill.as_deref() {
                    let working_dir = match queued_skill_working_dir(
                        &self.client_session_id,
                        &self.initial_working_dir,
                    ) {
                        Ok(working_dir) => working_dir,
                        Err(error) => {
                            if let Err(delivery_error) =
                                self.client_event_tx.send(ServerEvent::Error {
                                    id,
                                    message: format!("Cannot validate queued skill: {error}"),
                                    retry_after_secs: None,
                                })
                            {
                                crate::logging::debug(&format!(
                                    "Queue validation error receiver closed: {delivery_error}"
                                ));
                            }
                            return;
                        }
                    };
                    let skills = self.registry.skills();
                    let global = skills.read().await;
                    let effective = crate::skill::SkillRegistry::effective_for_working_dir(
                        &global,
                        Some(std::path::Path::new(&working_dir)),
                    );
                    if effective.get(name).is_none() {
                        send_client_event_best_effort(
                            &self.client_event_tx,
                            ServerEvent::QueuedPromptRejected {
                                id,
                                reason: crate::protocol::QueuedPromptRejection::UnknownSkill,
                                skill: name.to_owned(),
                            },
                            "client_lifecycle: QueuedPromptRejected",
                        );
                        return;
                    }
                }
                let mode = match (run_skill.is_some(), mode) {
                    (true, _) | (_, crate::protocol::QueuedPromptMode::Queue) => {
                        jcode_agent_runtime::QueuedMessageMode::Queue
                    }
                    (_, crate::protocol::QueuedPromptMode::Steer) => {
                        jcode_agent_runtime::QueuedMessageMode::Steer
                    }
                    (_, crate::protocol::QueuedPromptMode::AfterYield) => {
                        jcode_agent_runtime::QueuedMessageMode::AfterYield
                    }
                };
                let author = match author {
                    Some(jcode_session_types::MessageAuthor::Human) => {
                        Some(jcode_session_types::MessageAuthor::Automation {
                            source: "unverified socket".into(),
                        })
                    }
                    other => other,
                };
                dispatch_if_idle = true;
                // A queued prompt is a client's explicit input, like a
                // sent message: it lifts an earlier Stop, which only
                // fences automatic turns. While the stopped turn is
                // still exiting, the prompt is accepted now and the
                // Stop lifts when that turn exits. It is sent now, so
                // it starts even while the Stop holds the rest of the
                // queue.
                let after_stop = (!content.trim().is_empty() || !images.is_empty())
                    && crate::turn_activity::global()
                        .resume_after_exit(&self.client_session_id)
                        .unwrap_or_else(|error| {
                            crate::logging::info(&format!(
                                "queued prompt left the session stopped: {error}"
                            ));
                            false
                        });
                let result = self
                    .session_control
                    .enqueue_user_prompt_with_skill(
                        client_id.clone(),
                        content.clone(),
                        images,
                        mode,
                        system_reminder,
                        active_skill,
                        attachments,
                        author,
                    )
                    .map(|delivered| {
                        if let Some(name) = run_skill
                            && let Err(error) =
                                crate::skill::advice::record_used(&self.client_session_id, &name)
                        {
                            crate::logging::warn(&format!(
                                "Could not record queued skill use: {error:#}"
                            ));
                        }
                        if delivered {
                            already_delivered = Some((vec![client_id], content));
                        } else if after_stop
                            && let Err(error) = self.session_control.set_user_prompt_mode(
                                &client_id,
                                jcode_agent_runtime::QueuedMessageMode::AfterYield,
                                true,
                            )
                        {
                            // A retry of a prompt already running finds nothing to mark.
                            crate::logging::info(&format!(
                                "queued prompt after Stop kept its place: {error}"
                            ));
                        }
                    });
                (id, result)
            }
            Request::SetQueuedPromptMode {
                id,
                client_id,
                mode,
            } => {
                let mode = match mode {
                    crate::protocol::QueuedPromptMode::Steer => {
                        jcode_agent_runtime::QueuedMessageMode::Steer
                    }
                    crate::protocol::QueuedPromptMode::AfterYield => {
                        jcode_agent_runtime::QueuedMessageMode::AfterYield
                    }
                    crate::protocol::QueuedPromptMode::Queue => {
                        jcode_agent_runtime::QueuedMessageMode::Queue
                    }
                };
                dispatch_if_idle = true;
                // After a Stop, acting on a held prompt is an explicit
                // send of it, like "send now", whatever mode it picks.
                explicit_send = crate::turn_activity::session_is_stopped(&self.client_session_id);
                let (mode, prioritize) = if explicit_send {
                    (jcode_agent_runtime::QueuedMessageMode::AfterYield, true)
                } else {
                    (mode, false)
                };
                (
                    id,
                    self.session_control
                        .set_user_prompt_mode(&client_id, mode, prioritize),
                )
            }
            Request::InterruptQueuedPrompt { id, client_id } => {
                interrupt = true;
                explicit_send = true;
                (
                    id,
                    self.session_control.set_user_prompt_mode(
                        &client_id,
                        jcode_agent_runtime::QueuedMessageMode::AfterYield,
                        true,
                    ),
                )
            }
            Request::InterruptQueuedPrompts { id, ids } => {
                let result = self.session_control.interrupt_user_prompts(&ids).map(
                    |(pending, delivered)| {
                        interrupt = pending;
                        explicit_send = pending;
                        if !delivered.is_empty() {
                            already_delivered = Some((delivered, String::new()));
                        }
                    },
                );
                (id, result)
            }
            Request::GetQueuedPrompts { id } => {
                dispatch_if_idle = true;
                (id, Ok(()))
            }
            Request::RemoveQueuedPrompt {
                id,
                client_id: _,
                prompt_id,
            } => {
                let result = self
                    .session_control
                    .remove_user_prompt(&prompt_id)
                    .map(|outcome| {
                        removal = Some((prompt_id, outcome));
                    });
                (id, result)
            }
            Request::ReorderQueuedPrompts {
                id,
                client_id: _,
                order,
            } => (id, self.session_control.reorder_user_prompts(&order)),
            Request::SetQueuedPromptEditing {
                id,
                client_id: _,
                prompt_id,
                editing,
            } => (
                id,
                self.session_control.set_user_prompt_editing(
                    &prompt_id,
                    &self.client_connection_id,
                    editing,
                ),
            ),
            Request::EditQueuedPrompt {
                id,
                client_id: _,
                prompt_id,
                content,
                images,
                attachments,
            } => {
                let attachments = match super::super::super::attachment::normalize(attachments) {
                    Ok(attachments) => attachments,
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
                        return;
                    }
                };
                // A saved edit is an ordinary queued prompt again: if the
                // turn that was running has already ended, deliver it now.
                dispatch_if_idle = true;
                let result = self
                    .session_control
                    .edit_user_prompt(&prompt_id, content, images, attachments)
                    .map(|outcome| edit_outcome = Some((prompt_id, outcome)));
                (id, result)
            }
            _ => unreachable!(),
        };
        match result {
            Ok(()) => {
                if let Some((prompt_id, outcome)) = removal {
                    send_client_event_best_effort(
                        &self.client_event_tx,
                        ServerEvent::QueuedPromptRemoved {
                            id,
                            prompt_id,
                            outcome,
                        },
                        "client_lifecycle: QueuedPromptRemoved",
                    );
                } else if let Some((prompt_id, outcome)) = edit_outcome {
                    send_client_event_best_effort(
                        &self.client_event_tx,
                        ServerEvent::QueuedPromptEdited {
                            id,
                            prompt_id,
                            outcome,
                        },
                        "client_lifecycle: QueuedPromptEdited",
                    );
                } else {
                    send_client_event_best_effort(
                        &self.client_event_tx,
                        ServerEvent::Ack { id },
                        "client_lifecycle: Ack",
                    );
                }
                if let Some((client_ids, content)) = already_delivered {
                    send_client_event_best_effort(
                        &self.client_event_tx,
                        ServerEvent::SoftInterruptInjected {
                            author: None,
                            timestamp_ms: None,
                            content,
                            display_role: None,
                            point: "already_delivered".into(),
                            tools_skipped: None,
                            client_ids,
                        },
                        "client_lifecycle: SoftInterruptInjected",
                    );
                }
                if let Ok(prompts) = self.session_control.queued_user_prompts() {
                    send_client_event_best_effort(
                        &self.client_event_tx,
                        ServerEvent::QueuedPrompts {
                            id,
                            prompts: prompts.clone(),
                        },
                        "client_lifecycle: QueuedPrompts",
                    );
                    super::super::super::state::fanout_peer_client_event(
                        &self.env.swarm_members,
                        &self.client_session_id,
                        &self.client_connection_id,
                        ServerEvent::QueuedPrompts { id: 0, prompts },
                    )
                    .await;
                }
                // An explicit send lifts a Stop, at once or when the
                // stopped turn exits.
                if explicit_send
                    && let Err(error) =
                        crate::turn_activity::global().resume_after_exit(&self.client_session_id)
                {
                    crate::logging::warn(&format!(
                        "Explicit send left the session stopped: {error}"
                    ));
                }
                self.dispatch_after_queue_change(
                    interrupt,
                    dispatch_if_idle,
                    id,
                    request_decoded_at,
                )
                .await;
            }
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
            }
        }
    }
}
