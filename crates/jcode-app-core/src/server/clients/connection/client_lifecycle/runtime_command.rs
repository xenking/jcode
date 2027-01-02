//! Runtime commands a client asks the daemon to run.

use super::*;

pub(super) struct SkillTurn {
    pub(super) reminder: String,
    is_mode: bool,
}

impl ClientConnection {
    fn stored_receipt(&self, call_id: &str, handle: &str) -> Result<crate::session::StoredResult> {
        let session = &self.client_session_id;
        if !self.client_subscribed
            || !self.peer.has_same_user_credentials()
            || !crate::tool::creation_allows(session, "read_result")
            || !crate::tool::session_allows_tool(session, "read_result")
            || crate::tool::sdk::custom(session, "read_result")
        {
            anyhow::bail!("Stored result access denied");
        }
        let agent = self.agent.try_lock()?;
        if agent.session_id() != session || !agent.registry().turn_allows("read_result") {
            anyhow::bail!("Stored result session or turn changed");
        }
        Agent::read_session(&agent, |session| session.stored_result(call_id, handle))
            .ok_or_else(|| anyhow::anyhow!("Missing or invalid stored result receipt"))
    }

    async fn stored_result(&self, args: &[String]) -> Result<serde_json::Value> {
        let [call_id, handle] = args else {
            anyhow::bail!("Expected a call ID and result handle");
        };
        let receipt = self.stored_receipt(call_id, handle)?;
        let (receipt, text) =
            tokio::task::spawn_blocking(move || receipt.read().map(|text| (receipt, text)))
                .await??;
        if self.stored_receipt(call_id, handle)? != receipt {
            anyhow::bail!("Stored result receipt changed during read");
        }
        Ok(serde_json::json!({
            "session_id": self.client_session_id, "call_id": call_id, "handle": handle,
            "bytes": text.len(), "text": text
        }))
    }

    async fn prepare_skill_turn(&self, name: &str, arguments: &str) -> Result<SkillTurn> {
        let working_dir =
            queued_skill_working_dir(&self.client_session_id, &self.initial_working_dir)?;
        let working_dir = std::path::Path::new(&working_dir);
        let skills = self.registry.skills();
        let global = skills.read().await;
        let registry =
            crate::skill::SkillRegistry::effective_for_working_dir(&global, Some(working_dir));
        let skill = registry
            .get(name)
            .ok_or_else(|| anyhow::anyhow!(crate::skill::unknown_skill_message(name)))?;
        let base_dir = skill.path.parent().unwrap_or(working_dir).display();
        let instructions = skill.render_prompt(arguments, Some(working_dir));
        Ok(SkillTurn {
            reminder: format!(
                "The user invoked /{name}. Apply it to the current task only. Existing session modes remain unchanged.\n\n**Base directory**: {base_dir}\n\n{}",
                instructions.trim(),
            ),
            is_mode: skill.is_mode(),
        })
    }

    pub(super) async fn prepare_typed_skill_turn(
        &self,
        name: &str,
        content: &str,
    ) -> Result<SkillTurn> {
        let arguments = content
            .strip_prefix("/skill:")
            .and_then(|value| value.strip_prefix(name))
            .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
            .ok_or_else(|| {
                anyhow::anyhow!("Queued skill invocation does not match /skill:{name}")
            })?;
        self.prepare_skill_turn(name, arguments.trim()).await
    }

    async fn enqueue_suggested_skill(
        &self,
        suggestion_id: &str,
    ) -> Result<(serde_json::Value, String, bool)> {
        let session_id = &self.client_session_id;
        let snapshot = crate::agent::skill_advice::snapshot(session_id);
        let Some(suggestion) = snapshot
            .suggestion
            .as_ref()
            .filter(|suggestion| suggestion.id == suggestion_id)
        else {
            return stale_suggestion(snapshot);
        };
        let skill = self.prepare_skill_turn(&suggestion.skill, "").await?;
        let queued = crate::skill::advice::accept_after_enqueue(session_id, suggestion_id, || {
            crate::turn_activity::global().resume(session_id)?;
            self.session_control.enqueue_user_prompt_with_skill(
                format!("skill-suggestion-{suggestion_id}"),
                format!("/skill:{}", suggestion.skill),
                Vec::new(),
                jcode_agent_runtime::QueuedMessageMode::Queue,
                Some(skill.reminder),
                None,
                Vec::new(),
                None,
                false,
            )?;
            Ok(())
        })?;
        let snapshot = crate::agent::skill_advice::snapshot(session_id);
        let Some(name) = queued else {
            return stale_suggestion(snapshot);
        };
        crate::local_usage::record(
            crate::local_usage::Kind::SkillActivation,
            &name,
            crate::local_usage::Surface::current(),
        );
        let mut data = serde_json::to_value(snapshot)?;
        data["changed"] = serde_json::json!(true);
        data["accepted"] = serde_json::json!({"skill": name, "is_mode": skill.is_mode});
        Ok((data, format!("Queued /{name} for a one-off turn."), true))
    }

    async fn publish_skill_run_queue(&mut self) {
        if let Ok(prompts) = self.session_control.queued_user_prompts() {
            let event = ServerEvent::QueuedPrompts { id: 0, prompts };
            send_client_event_best_effort(&self.client_event_tx, event.clone(), "skill run queue");
            super::super::state::fanout_peer_client_event(
                &self.env.swarm_members,
                &self.client_session_id,
                &self.client_connection_id,
                event,
            )
            .await;
        }
        dispatch_queued_prompt!(self, false);
    }

    pub(super) async fn runtime_command_requests(&mut self, request: Request) -> Result<Outcome> {
        match request {
            Request::RuntimeCommand { id, command, args } => {
                if command == "stored_result" {
                    let reply = match self.stored_result(&args).await {
                        Ok(data) => ServerEvent::RuntimeCommandResult {
                            id,
                            command,
                            data,
                            message: String::new(),
                        },
                        Err(_) => ServerEvent::Error {
                            id,
                            message: "Stored result unavailable for this session".into(),
                            retry_after_secs: None,
                        },
                    };
                    write_direct_event(&self.writer, &reply).await?;
                    return Ok(Outcome::Next);
                }
                let mut queued_skill_run = false;
                let result: anyhow::Result<(serde_json::Value, String)> = async {
                    if command == "acknowledge_turn" {
                        anyhow::ensure!(self.supports_turn_identity && self.current_client_instance_id.is_some() && !self.client_is_processing,
                            "Use the original idle desktop window to acknowledge the tool outcome.");
                        return super::super::client_session::acknowledge_hosted_turn(&self.agent, &self.env.sessions, &self.client_session_id, &args).await;
                    }
                    let loop_busy = super::super::runtime_ssh_loops::handles(&command)
                        && (self.client_is_processing || crate::turn_cancel_registry::has_active_turn(&self.client_session_id));
                    if let Some(result) = super::super::runtime_ssh_loops::control_for_turn(&self.client_session_id, &command, &args, loop_busy)? {
                        return Ok(result);
                    }
                    // Supplemental SSH/cloud commands intentionally precede the shared
                    // enum parser so new host workflows do not require a wire-enum release.
                    if super::super::runtime_ssh_sessions::handles(&command)
                        || super::super::runtime_ssh_loops::handles(&command)
                        || super::super::runtime_ssh_accounts::handles(&command)
                        || super::super::runtime_ssh_host::handles(&command)
                    {
                        if loop_busy {
                            anyhow::bail!("Session is busy. Stop/status are available now. Start or resume after the current turn.");
                        }
                        let mut guard = self.agent.try_lock().map_err(|_| anyhow::anyhow!("Session is busy. Retry this command after the current turn."))?;
                        if super::super::runtime_ssh_sessions::handles(&command) {
                            return super::super::runtime_ssh_sessions::execute(&mut guard, &command, &args).await;
                        }
                        if super::super::runtime_ssh_loops::handles(&command) {
                            return super::super::runtime_ssh_loops::execute(&mut guard, &command, &args).await;
                        }
                        if super::super::runtime_ssh_accounts::handles(&command) {
                            return super::super::runtime_ssh_accounts::execute(&mut guard, &command, &args).await;
                        }
                        return super::super::runtime_ssh_host::execute(&mut guard, &command, &args).await;
                    }
                    let parsed: jcode_harness_api::RuntimeCommand = serde_json::from_value(serde_json::json!(command))?;
                    if parsed == jcode_harness_api::RuntimeCommand::Info && args == ["mobile_session"] {
                        return super::super::mobile_local::mobile_session_info(&self.env.sessions, &self.client_session_id).await;
                    }
                    if parsed == jcode_harness_api::RuntimeCommand::FollowupPolicy && args.is_empty() {
                        return super::super::run_blocking_io(|| {
                            super::super::runtime_ssh_loops::read_followup_policy_command(&self.client_session_id)
                        });
                    }
                    if parsed == jcode_harness_api::RuntimeCommand::WorkerBudget {
                        anyhow::ensure!(self.peer.has_same_user_credentials(), "worker_budget requires an authenticated owner connection");
                        return crate::server::comm_session::worker_budget_control::owner_command(&self.client_session_id, &args);
                    }
                    if parsed == jcode_harness_api::RuntimeCommand::BackgroundOutput {
                        return super::super::runtime_commands::background_output(crate::background::global(), &self.client_session_id, &args).await;
                    }
                    if parsed == jcode_harness_api::RuntimeCommand::Usage {
                        let (anthropic, openai) = super::super::account_usage::runtime_snapshot().await;
                        let message = super::super::runtime_commands::usage_report(&anthropic, &openai);
                        return Ok((serde_json::json!({"anthropic": anthropic, "openai": openai}), message));
                    }
                    if parsed == jcode_harness_api::RuntimeCommand::SkillSuggestion {
                        if let [action, suggestion_id] = args.as_slice()
                            && action == "accept"
                        {
                            let (data, message, queued) = self.enqueue_suggested_skill(suggestion_id).await?;
                            queued_skill_run = queued;
                            return Ok((data, message));
                        }
                        return super::super::runtime_commands::skill_suggestion(&self.client_session_id, &args);
                    }
                    if parsed == jcode_harness_api::RuntimeCommand::ServerReload {
                        if !args.is_empty() { anyhow::bail!("Server reload accepts no arguments. Forced reload is intentionally not exposed."); }
                        send_client_event_best_effort(&self.client_event_tx, ServerEvent::RuntimeCommandResult { id, command: command.clone(),
                            data: serde_json::json!({"requested": true, "force": false}),
                            message: "Requested a state-preserving server upgrade if a newer binary is available. Watch reload progress for completion.".into() }, "client_lifecycle: RuntimeCommandResult");
                        handle_reload(id, false, &self.client_session_id, &self.agent, &self.env.swarm_members, &self.client_event_tx).await;
                        return Ok((serde_json::Value::Null, String::new()));
                    }
                    if matches!(parsed, jcode_harness_api::RuntimeCommand::Continue | jcode_harness_api::RuntimeCommand::ResumeAll) {
                        if !args.is_empty() { anyhow::bail!("This command accepts no arguments"); }
                        let (tx, mut rx) = mpsc::unbounded_channel();
                        super::actions::handle_resume_all_sessions(id, &self.env.sessions, &self.env.swarm_members, &self.env.swarms_by_id,
                            &self.env.event_history, &self.env.event_counter, &self.env.swarm_event_tx, &tx).await;
                        while let Ok(event) = rx.try_recv() {
                            if let ServerEvent::ResumeAllResult { resumed, skipped, message, resumed_sessions, .. } = event {
                                return Ok((serde_json::json!({"resumed": resumed, "skipped": skipped, "resumed_sessions": resumed_sessions}), message));
                            }
                        }
                        anyhow::bail!("Runtime did not report continuation outcome");
                    }
                    if parsed == jcode_harness_api::RuntimeCommand::RefreshModelList {
                        if !args.is_empty() { anyhow::bail!("This command accepts no arguments"); }
                        self.provider.refresh_model_catalog().await?;
                        crate::bus::Bus::global().publish_models_updated();
                        let guard = self.agent.try_lock().map_err(|_| anyhow::anyhow!("Catalog refreshed, but session is busy. Open the model picker after the turn."))?;
                        let data = serde_json::json!({"refreshed": true, "models": guard.available_models_for_switching(), "routes": guard.model_routes()});
                        return Ok((data, "Provider model catalog refreshed.".into()));
                    }
                    if parsed == jcode_harness_api::RuntimeCommand::Swarm {
                        if let Some(enabled) = super::super::runtime_commands::boolean_action(&args, self.swarm_enabled, false)? {
                            if reject_if_agent_busy_for_request(id, "runtime_command", &self.client_session_id, self.client_is_processing, &self.agent, &self.client_event_tx) {
                                return Ok((serde_json::Value::Null, String::new()));
                            }
                            let (tx, mut rx) = mpsc::unbounded_channel();
                            super::actions::handle_set_feature(id, crate::protocol::FeatureToggle::Swarm, enabled, &self.agent,
                                &self.client_session_id, &mut self.swarm_enabled, &self.env, &tx).await;
                            while let Ok(event) = rx.try_recv() {
                                if let ServerEvent::Error { message, .. } = event { anyhow::bail!("{message}"); }
                            }
                        }
                        let members = self.env.swarm_members.read().await;
                        let member = members.get(&self.client_session_id);
                        let data = serde_json::json!({"enabled": self.swarm_enabled, "config_default": crate::config::config().features.swarm,
                            "swarm_id": member.and_then(|m| m.swarm_id.as_deref()), "role": member.map(|m| &m.role)});
                        return Ok((data.clone(), serde_json::to_string_pretty(&data)?));
                    }
                    if parsed == jcode_harness_api::RuntimeCommand::Subscription {
                        if !args.is_empty() && args != ["status".to_string()] { anyhow::bail!("Usage: subscription [status]"); }
                        let data = if crate::subscription_catalog::has_credentials() {
                            serde_json::to_value(crate::subscription_api::fetch_subscription_me().await?)?
                        } else { serde_json::json!({"signed_in": false, "status": "not_signed_in"}) };
                        return Ok((data.clone(), serde_json::to_string_pretty(&data)?));
                    }
                    let mut guard = self.agent.try_lock().map_err(|e| anyhow::Error::new(e).context("Session is busy. Retry this runtime command after the current turn."))?;
                    if parsed == jcode_harness_api::RuntimeCommand::PersistentBudget {
                        anyhow::ensure!(self.client_subscribed && guard.session_id() == self.client_session_id,
                            "Persistent budget requires the attached session");
                        anyhow::ensure!(args.is_empty() || !self.client_is_processing,
                            "Session is busy. Change the duration after the current turn.");
                    }
                    super::super::runtime_commands::execute(&mut guard, parsed, &args, self.swarm_enabled, serde_json::Value::Null).await
                }.await;
                match result {
                    Ok((mut data, message)) if !data.is_null() => {
                        let next_prompt = super::super::runtime_ssh_loops::handles(&command)
                            .then(|| data.as_object_mut()?.remove("next_prompt"))
                            .flatten()
                            .and_then(|value| value.as_str().map(str::to_owned));
                        if next_prompt.is_some() {
                            data["started"] = serde_json::json!(true);
                        }
                        send_client_event_best_effort(
                            &self.client_event_tx,
                            ServerEvent::RuntimeCommandResult {
                                id,
                                command,
                                data,
                                message,
                            },
                            "client_lifecycle: RuntimeCommandResult",
                        );
                        if queued_skill_run {
                            self.publish_skill_run_queue().await;
                        }
                        if let Some(content) = next_prompt {
                            // The execute closure has returned and dropped its
                            // Agent guard. Reuse the actual message lifecycle:
                            // processing state, task ownership, fanout, cancel,
                            // failover, completion and disconnected continuation.
                            if self.provisional_session {
                                self.agent.lock().await.activate_concurrency_tracking();
                                self.provisional_session = false;
                            }
                            if !self.client_is_processing {
                                if self.continue_on_disconnect
                                    && let Ok(mut guard) = self.agent.try_lock()
                                {
                                    guard.set_stdin_request_tx(self.stdin_req_tx.clone());
                                }
                                let mut connections = self.env.client_connections.write().await;
                                if let Some(info) = connections.get_mut(&self.client_connection_id)
                                {
                                    info.is_processing = true;
                                    info.current_tool_name = None;
                                }
                            }
                            start_processing_message(
                                ProcessingMessage {
                                    inline_html: crate::tool::inline_html::advertised(
                                        self.connection_client_name.as_deref(),
                                    ),
                                    jarvis_voice: false,
                                    resume_cache_pause: false,
                                    attachment_data: None,
                                    id,
                                    queued_client_id: None,
                                    content,
                                    images: Vec::new(),
                                    system_reminder: None,
                                    active_skill: None,
                                    pending_check: None,
                                    server_failover: true,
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
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        send_client_event_best_effort(
                            &self.client_event_tx,
                            ServerEvent::Error {
                                id,
                                message: error.to_string(),
                                retry_after_secs: error
                                    .is::<tokio::sync::TryLockError>()
                                    .then_some(1),
                            },
                            "client_lifecycle: Error",
                        );
                    }
                }
            }
            other => unreachable!("request {other:?} is not a runtime_command request"),
        }
        Ok(Outcome::Next)
    }
}

fn stale_suggestion(
    snapshot: crate::protocol::SkillAdvice,
) -> Result<(serde_json::Value, String, bool)> {
    let mut data = serde_json::to_value(snapshot)?;
    data["changed"] = serde_json::json!(false);
    Ok((
        data,
        "That suggestion is no longer pending.".to_owned(),
        false,
    ))
}
