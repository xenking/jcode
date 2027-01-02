//! Requests that change a session's model, route, environment or features.

use super::*;
use anyhow::Context;
use std::path::PathBuf;

impl ClientConnection {
    /// A turn of this session is running, from any client; a held agent lock alone is not one.
    fn turn_running(&self) -> bool {
        self.client_is_processing
            || crate::turn_cancel_registry::has_active_turn(&self.client_session_id)
    }

    pub(super) async fn settings_requests(&mut self, request: Request) -> Result<Outcome> {
        match request {
            Request::CycleModel { id, direction } => {
                let _order = self.env.sessions.reserve(&self.client_session_id).await;
                let turn_running = self.turn_running();
                handle_cycle_model(
                    id,
                    direction,
                    turn_running,
                    &self.client_session_id,
                    &self.agent,
                    &self.client_event_tx,
                )
                .await;
            }
            Request::RefreshModels { id } => {
                handle_refresh_models(id, &self.provider, &self.agent, &self.client_event_tx).await;
            }
            Request::SetPremiumMode { id, mode } => {
                handle_set_premium_mode(id, mode, &self.agent, &self.client_event_tx).await;
            }
            Request::SetModel { id, model } => {
                let _order = self.env.sessions.reserve(&self.client_session_id).await;
                self.account_retry = Default::default();
                let turn_running = self.turn_running();
                handle_set_model(
                    id,
                    model,
                    turn_running,
                    &self.client_session_id,
                    &self.agent,
                    &self.client_event_tx,
                )
                .await;
            }
            Request::CancelPendingModelChange { id } => {
                crate::agent::pending_model_switch::cancel(
                    &self.client_session_id,
                    id,
                    &self.client_event_tx,
                );
            }
            Request::SetRoute {
                id,
                selection,
                automatic_failover,
                retry_failed_input,
            } => {
                let _order = self.env.sessions.reserve(&self.client_session_id).await;
                let turn_running = self.turn_running();
                self.account_retry
                    .select(&selection, automatic_failover || retry_failed_input);
                handle_set_route(
                    id,
                    selection,
                    automatic_failover,
                    turn_running,
                    &self.client_session_id,
                    &self.agent,
                    &self.client_event_tx,
                )
                .await;
            }
            Request::SetCompactionThreshold {
                id,
                threshold_tokens,
                session_id,
            } => {
                let target_agent = self.env.sessions.get(&session_id).await;
                if let Some(target_agent) = target_agent {
                    handle_set_compaction_threshold(
                        id,
                        session_id,
                        threshold_tokens,
                        &target_agent,
                        &self.client_event_tx,
                    )
                    .await;
                } else {
                    send_client_event_best_effort(
                        &self.client_event_tx,
                        ServerEvent::Error {
                            id,
                            message: "target session not found".to_string(),
                            retry_after_secs: None,
                        },
                        "client_lifecycle: Error",
                    );
                }
            }
            Request::SetContextCap {
                id,
                max_context_tokens,
                session_id,
            } => {
                let target_agent = self.env.sessions.get(&session_id).await;
                if let Some(target_agent) = target_agent {
                    handle_set_context_cap(
                        id,
                        session_id,
                        max_context_tokens,
                        &target_agent,
                        &self.client_event_tx,
                    )
                    .await;
                } else {
                    send_client_event_best_effort(
                        &self.client_event_tx,
                        ServerEvent::Error {
                            id,
                            message: "target session not found".to_string(),
                            retry_after_secs: None,
                        },
                        "client_lifecycle: Error",
                    );
                }
            }
            Request::SetReasoningEffort {
                id,
                effort,
                target_session_id,
            } => {
                let effective_target = target_session_id
                    .as_deref()
                    .unwrap_or(&self.client_session_id);
                // Unlike idle changes, live effort writes can bypass the agent lock.
                // Order them with route/model requests through publication.
                let _order = self.env.sessions.reserve(effective_target).await;
                let is_swarm_worker = self
                    .env
                    .swarm_members
                    .read()
                    .await
                    .get(effective_target)
                    .is_some_and(|member| member.report_back_to_session_id.is_some());
                if let Some(target_session_id) = target_session_id {
                    let target_agent = { self.env.sessions.get(&target_session_id).await };
                    if let Some(target_agent) = target_agent {
                        handle_set_reasoning_effort(
                            id,
                            effort,
                            is_swarm_worker,
                            &target_agent,
                            &target_session_id,
                            SessionControlHandle::provider_for_session(&target_session_id),
                            &self.client_event_tx,
                        )
                        .await;
                    } else {
                        send_client_event_best_effort(
                            &self.client_event_tx,
                            ServerEvent::ReasoningEffortChanged {
                                id,
                                effort: None,
                                model: None,
                                error: Some(format!(
                                    "target session not found: {target_session_id}"
                                )),
                            },
                            "client_lifecycle: ReasoningEffortChanged",
                        );
                    }
                } else {
                    handle_set_reasoning_effort(
                        id,
                        effort,
                        is_swarm_worker,
                        &self.agent,
                        &self.client_session_id,
                        self.session_control.provider_handle(),
                        &self.client_event_tx,
                    )
                    .await;
                }
            }
            Request::SetServiceTier { id, service_tier } => {
                handle_set_service_tier(
                    id,
                    service_tier,
                    &self.agent,
                    self.session_control.provider_handle(),
                    &self.client_event_tx,
                )
                .await;
            }
            Request::SetSpeedMode { id, speed_mode } => {
                let result = match self.agent.try_lock() {
                    Ok(mut agent) => agent.set_speed_mode(speed_mode).map(|mode| {
                        let provider = agent.provider_handle();
                        (mode, provider.speed_options(&provider.model()))
                    }),
                    Err(_) => Err(anyhow::anyhow!(
                        "Cannot change speed during an active turn; try again when the session is idle"
                    )),
                };
                let (speed_mode, speed_options, error) = match result {
                    Ok((mode, options)) => (mode, options, None),
                    Err(error) => (Default::default(), Vec::new(), Some(error.to_string())),
                };
                if error.is_none() {
                    super::super::state::fanout_peer_client_event(
                        &self.env.swarm_members,
                        &self.client_session_id,
                        &self.client_connection_id,
                        ServerEvent::SpeedModeChanged {
                            id: 0,
                            speed_mode,
                            speed_options: speed_options.clone(),
                            error: None,
                        },
                    )
                    .await;
                }
                send_client_event_best_effort(
                    &self.client_event_tx,
                    ServerEvent::SpeedModeChanged {
                        id,
                        speed_mode,
                        speed_options,
                        error,
                    },
                    "client_lifecycle: SpeedModeChanged",
                );
            }
            Request::SetTransport { id, transport } => {
                handle_set_transport(id, transport, &self.agent, &self.client_event_tx).await;
            }
            Request::SetCompactionMode { id, mode } => {
                handle_set_compaction_mode(id, mode, &self.agent, &self.client_event_tx).await;
            }
            Request::SetSpawnGrant {
                id,
                target_session_id,
                grant,
            } => {
                let result = crate::server::comm_session::owner_grant::set(
                    &self.client_session_id,
                    &target_session_id,
                    grant,
                    &self.env.swarm_members,
                    &self.env.swarms_by_id,
                )
                .await;
                send_client_event_best_effort(
                    &self.client_event_tx,
                    match result {
                        Ok(resolved) => {
                            if let Some(request) = resolved {
                                let wake = crate::server::live_turn::LiveTurnSwarmContext::new(
                                    &self.env.swarm_members,
                                    &self.env.swarms_by_id,
                                    &self.env.event_history,
                                    &self.env.event_counter,
                                    &self.env.swarm_event_tx,
                                );
                                crate::server::comm_session::worker_budget_control::Delivery::new(
                                    &self.env.sessions,
                                    wake,
                                    &self.env.soft_interrupt_queues,
                                    &self.env.swarm_coordinators,
                                )
                                .owner_grant_settled(&request)
                                .await;
                            }
                            ServerEvent::Done { id }
                        }
                        Err(error) => ServerEvent::Error {
                            id,
                            message: error.to_string(),
                            retry_after_secs: None,
                        },
                    },
                    "client_lifecycle: spawn grant result",
                );
            }
            Request::SetSessionEnv { id, env } => {
                let result = super::super::set_live_session_env(
                    &self.env.sessions,
                    &self.client_session_id,
                    env,
                )
                .await;
                send_client_event_best_effort(
                    &self.client_event_tx,
                    match result {
                        Ok(()) => ServerEvent::Done { id },
                        Err(_) => ServerEvent::Error {
                            id,
                            message: "Invalid session environment".to_string(),
                            retry_after_secs: None,
                        },
                    },
                    "client_lifecycle: reply result",
                );
            }
            Request::SetSessionName { id, name } => self.set_session_name(id, name).await,
            Request::SetSessionMcp { id, servers } => {
                let result = self.set_session_mcp(servers).await;
                send_client_event_best_effort(
                    &self.client_event_tx,
                    match result {
                        Ok(()) => ServerEvent::Done { id },
                        Err(error) => ServerEvent::Error {
                            id,
                            message: error.to_string(),
                            retry_after_secs: None,
                        },
                    },
                    "client_lifecycle: session MCP result",
                );
            }
            Request::PersistSession { id } => {
                let result = self.agent.lock().await.persist_session_now();
                send_client_event_best_effort(
                    &self.client_event_tx,
                    match result {
                        Ok(()) => ServerEvent::Done { id },
                        Err(error) => ServerEvent::Error {
                            id,
                            message: crate::util::format_error_chain(&error),
                            retry_after_secs: None,
                        },
                    },
                    "client_lifecycle: reply result",
                );
            }
            Request::NotifyAuthChanged {
                id,
                provider: provider_hint,
                auth,
                prefer_strongest,
            } => {
                handle_notify_auth_changed(
                    id,
                    provider_hint,
                    auth,
                    prefer_strongest,
                    &self.provider,
                    &self.env.provider_template,
                    &self.env.sessions,
                    &self.client_session_id,
                    &self.agent,
                    &self.client_event_tx,
                )
                .await;
            }
            Request::SwitchAnthropicAccount { id, label } => {
                handle_switch_anthropic_account(id, label, &self.agent, &self.client_event_tx)
                    .await;
            }
            Request::SwitchOpenAiAccount { id, label } => {
                handle_switch_openai_account(id, label, &self.agent, &self.client_event_tx).await;
            }
            Request::AccountUsage { id } => {
                super::super::account_usage::request(id, self.client_event_tx.clone());
            }
            Request::GetUsageStats { id, query } => {
                let tx = self.client_event_tx.clone();
                tokio::spawn(async move {
                    if tx
                        .send(crate::server::usage_stats::reply(id, query).await)
                        .is_err()
                    {
                        crate::logging::debug("Usage stats client disconnected before reply");
                    }
                });
            }
            Request::ProviderUsage { id } => {
                super::super::account_usage::request_providers(id, self.client_event_tx.clone());
            }
            Request::InvalidateOpenAiUsage { id, account_label } => {
                handle_invalidate_openai_usage(id, account_label, &self.client_event_tx).await;
            }
            Request::InvalidateAnthropicUsage { id, account_label } => {
                handle_invalidate_anthropic_usage(id, account_label, &self.client_event_tx).await;
            }
            Request::RefreshAuth {
                id,
                provider,
                account_label,
            } => {
                handle_refresh_auth(id, provider, account_label, &self.client_event_tx).await;
            }
            other => unreachable!("request {other:?} is not a settings request"),
        }
        Ok(Outcome::Next)
    }

    async fn set_session_mcp(
        &mut self,
        servers: Vec<crate::protocol::SessionMcpServer>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.peer.is_jcode_build(),
            "Session MCP requires a local Jcode client"
        );
        if servers.is_empty() {
            self.release_session_mcp().await;
            return Ok(());
        }
        anyhow::ensure!(
            self.client_subscribed && self.session_mcp.is_none(),
            "Session MCP requires a subscribed attachment without existing client servers"
        );
        anyhow::ensure!(!self.turn_running(), "Session is busy");
        let (registry, cwd) = {
            let agent = tokio::time::timeout(std::time::Duration::from_secs(3), self.agent.lock())
                .await
                .context("Session is busy")?;
            let cwd = agent
                .working_dir()
                .map(PathBuf::from)
                .context("Session working directory missing")?;
            (agent.registry(), cwd)
        };
        self.session_mcp = Some(registry.attach_session_mcp(servers, &cwd).await?);
        if let Ok(mut agent) = self.agent.try_lock() {
            agent.invalidate_session_tools();
        }
        Ok(())
    }
}
