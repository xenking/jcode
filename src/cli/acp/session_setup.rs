use super::daemon_session::ReconnectSession;
use super::reconnect::DaemonSocket;
use super::*;

impl AcpRuntime {
    async fn restore_connection(
        &self,
        context: &ReconnectSession,
        reload_id: Option<&str>,
    ) -> Result<DaemonSocket> {
        if let Some(reload_id) = reload_id {
            let status = crate::server::await_reload_handoff_for(
                &self.socket_path,
                std::time::Duration::from_secs(30),
                reload_id,
                None,
            )
            .await;
            match status {
                crate::server::ReloadWaitStatus::Ready => {}
                crate::server::ReloadWaitStatus::Failed(_)
                | crate::server::ReloadWaitStatus::Idle => {
                    crate::server::replacement_spawn_permission(&self.socket_path, None)
                        .await
                        .map_err(anyhow::Error::msg)?;
                }
                other => anyhow::bail!("daemon reload handoff is not ready: {other:?}"),
            }
        }
        let (reader, writer) = self.connect_daemon().await?;
        let (id, cwd) = context.target();
        let mut attaching = self.clone();
        attaching.session_env = SessionEnvMode::None;
        let candidate = attaching
            .attach_existing_session_connected(
                id.to_owned(),
                cwd.to_path_buf(),
                false,
                reader,
                writer,
            )
            .await?;
        context.restore(candidate).await
    }

    fn maintain_connection(
        &self,
        session: DaemonSession,
        mcp_servers: Vec<SessionMcpServer>,
    ) -> Result<DaemonSession> {
        // The background connection must not own the map that owns it.
        let runtime = AcpRuntime {
            sessions: Default::default(),
            ..self.clone()
        };
        session.maintain(
            mcp_servers,
            self.reconnect_timeout,
            move |context, reload_id| {
                let runtime = runtime.clone();
                async move {
                    runtime
                        .restore_connection(&context, reload_id.as_deref())
                        .await
                }
            },
        )
    }

    pub(super) async fn create_new_session(
        &self,
        cwd: PathBuf,
        servers: Vec<SessionMcpServer>,
    ) -> Result<DaemonSession> {
        let (reader, writer) = self.connect_daemon().await?;
        let session = self
            .create_new_session_connected(cwd, reader, writer)
            .await?;
        if !servers.is_empty() {
            session.set_session_mcp(servers.clone()).await?;
        }
        self.maintain_connection(session, servers)
    }

    pub(super) async fn create_new_session_connected(
        &self,
        cwd: PathBuf,
        reader: ReadHalf,
        writer: WriteHalf,
    ) -> Result<DaemonSession> {
        let session = DaemonSession::new(String::new(), reader, writer, 2)
            .with_session_env(self.session_environment()?);
        let subscribe_id = 1;
        session
            .send(&Request::Subscribe {
                system_prompt: None,
                supports_pdf_panels: false,
                supports_user_response: false,
                supports_applets: None,
                supports_server_failover: true,
                supports_turn_identity: false,
                crash_on_disconnect: false,
                continue_on_disconnect: false,
                id: subscribe_id,
                working_dir: Some(cwd.display().to_string()),
                selfdev: None,
                target_session_id: None,
                client_instance_id: Some("acp".to_string()),
                client_has_local_history: false,
                history_base: None,
                allow_session_takeover: false,
                terminal_env: crate::terminal_launch::snapshot_client_terminal_env(),
                client_name: None,
            })
            .await?;
        session.wait_for_done(subscribe_id).await?;
        session.apply_session_env().await?;
        if let Some(model) = self.new_session_model() {
            async {
                let id = session.next_id();
                session
                    .send(&Request::SetModel {
                        id,
                        model: model.clone(),
                    })
                    .await?;
                session.wait_for_model_changed(id).await?;
                session.remember_model(model).await;
                Ok::<_, anyhow::Error>(())
            }
            .await
            .context("failed to select ACP session model (--model)")?;
        }
        let history = request_history(&session).await?;
        let (session_id, ui_state) = match history {
            ServerEvent::History {
                session_id,
                provider_name,
                provider_model,
                available_models,
                reasoning_effort,
                ..
            } => (
                session_id,
                SessionUiState::from_history_fields(
                    provider_name,
                    provider_model,
                    available_models,
                    reasoning_effort,
                ),
            ),
            other => anyhow::bail!("expected history after session creation, got {other:?}"),
        };
        Ok(session
            .with_id(session_id)
            .with_ui_state(ui_state)
            .with_working_dir(cwd))
    }

    pub(super) async fn attach_existing_session(
        &self,
        target_session_id: String,
        cwd: PathBuf,
        replay_history: bool,
        servers: Vec<SessionMcpServer>,
    ) -> Result<DaemonSession> {
        let (reader, writer) = self.connect_daemon().await?;
        let session = self
            .attach_existing_session_connected(
                target_session_id,
                cwd,
                replay_history,
                reader,
                writer,
            )
            .await?;
        if !servers.is_empty() {
            session.set_session_mcp(servers.clone()).await?;
        }
        self.maintain_connection(session, servers)
    }

    pub(super) async fn attach_existing_session_connected(
        &self,
        target_session_id: String,
        cwd: PathBuf,
        replay_history: bool,
        reader: ReadHalf,
        writer: WriteHalf,
    ) -> Result<DaemonSession> {
        let session = DaemonSession::new(String::new(), reader, writer, 2)
            .with_session_env(self.session_environment()?);
        let resume_id = 1;
        session
            .send(&Request::Subscribe {
                system_prompt: None,
                supports_pdf_panels: false,
                supports_user_response: false,
                supports_applets: None,
                supports_server_failover: true,
                supports_turn_identity: false,
                crash_on_disconnect: false,
                continue_on_disconnect: false,
                id: resume_id,
                working_dir: Some(cwd.display().to_string()),
                selfdev: None,
                target_session_id: Some(target_session_id.clone()),
                client_instance_id: Some("acp".to_string()),
                client_has_local_history: false,
                history_base: None,
                allow_session_takeover: false,
                terminal_env: crate::terminal_launch::snapshot_client_terminal_env(),
                client_name: None,
            })
            .await?;

        let mut attached_id = target_session_id;
        let mut ui_state = SessionUiState::default();
        loop {
            let event = session.read_event().await?;
            match event {
                ServerEvent::Ack { .. } => {}
                ServerEvent::History {
                    session_id,
                    messages,
                    provider_name,
                    provider_model,
                    available_models,
                    reasoning_effort,
                    ..
                } => {
                    attached_id = session_id.clone();
                    ui_state = SessionUiState::from_history_fields(
                        provider_name,
                        provider_model,
                        available_models,
                        reasoning_effort,
                    );
                    if replay_history {
                        self.replay_history(&session_id, messages).await?;
                    }
                }
                ServerEvent::Done { id } if id == resume_id => break,
                ServerEvent::Error { id, message, .. } if id == resume_id => {
                    anyhow::bail!(message);
                }
                other => {
                    if self.profile.is_extended() {
                        self.write_jcode_extension_event(&attached_id, &other)
                            .await?;
                    }
                }
            }
        }

        session.apply_session_env().await?;
        Ok(session
            .with_id(attached_id)
            .with_ui_state(ui_state)
            .with_working_dir(cwd))
    }

    async fn replay_history(
        &self,
        session_id: &str,
        messages: Vec<crate::protocol::HistoryMessage>,
    ) -> Result<()> {
        for message in messages {
            let update_name = match message.role.as_str() {
                "user" => "user_message_chunk",
                "assistant" => "agent_message_chunk",
                _ => "agent_message_chunk",
            };
            self.write_notification(
                "session/update",
                json!({
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": update_name,
                        "content": {
                            "type": "text",
                            "text": message.content,
                        }
                    }
                }),
            )
            .await?;
        }
        Ok(())
    }
}
