use super::reconnect::{DaemonSocket, DaemonTransport, IdleEvent, ManagedConnection};
use super::*;
use std::future::Future;
use std::time::Duration;

pub(super) struct DaemonSession {
    session_id: String,
    transport: DaemonTransport,
    next_request_id: AtomicU64,
    prompt_running: AtomicBool,
    /// Set by `session/cancel` while a prompt is running; scoped to that prompt.
    cancel_requested: AtomicBool,
    ui_state: Arc<Mutex<SessionUiState>>,
    session_env: Option<HashMap<String, String>>,
    has_session_mcp: bool,
    selected_model: Arc<Mutex<Option<String>>>,
    /// Workspace root reported by the ACP client, used to compose the
    /// project-local skill overlay for slash-skill resolution.
    working_dir: Option<PathBuf>,
    /// Sticky skill selection, resent with every prompt. The daemon treats a
    /// missing `active_skill` as "clear the selection", mirroring the TUI.
    active_skill: Mutex<Option<String>>,
    activity: Arc<std::sync::Mutex<SessionActivity>>,
}

pub(super) struct ReconnectSession {
    session_id: String,
    working_dir: PathBuf,
    env: Option<HashMap<String, String>>,
    mcp_servers: Vec<SessionMcpServer>,
    model: Arc<Mutex<Option<String>>>,
    ui_state: Arc<Mutex<SessionUiState>>,
}

impl ReconnectSession {
    pub(super) fn target(&self) -> (&str, &std::path::Path) {
        (&self.session_id, &self.working_dir)
    }

    pub(super) async fn restore(
        &self,
        candidate: DaemonSession,
    ) -> Result<(DaemonSocket, Vec<Value>)> {
        anyhow::ensure!(
            candidate.id() == self.session_id,
            "daemon attached a different ACP session"
        );
        let candidate = candidate.with_session_env(self.env.clone());
        candidate.apply_session_env().await?;
        if !self.mcp_servers.is_empty() {
            candidate.set_session_mcp(self.mcp_servers.clone()).await?;
        }
        let model = self.model.lock().await.clone();
        if let Some(model) = model {
            candidate.select_model(model).await?;
        }
        let state = candidate.ui_state.lock().await.clone();
        let config_options = session_config_options(&state);
        *self.ui_state.lock().await = state;
        Ok((candidate.into_socket()?, config_options))
    }
}

impl DaemonSession {
    pub(super) async fn set_session_mcp(&self, servers: Vec<SessionMcpServer>) -> Result<()> {
        let id = self.next_id();
        self.send(&Request::SetSessionMcp { id, servers }).await?;
        tokio::time::timeout(std::time::Duration::from_secs(35), async {
            loop {
                match self.read_event().await? {
                    ServerEvent::Done { id: event_id } if event_id == id => return Ok(()),
                    ServerEvent::Error {
                        id: event_id,
                        message,
                        ..
                    } if event_id == id => anyhow::bail!(message),
                    ServerEvent::Error { id: 0, .. } => {
                        anyhow::bail!("Jcode daemon does not support session MCP")
                    }
                    _ => {}
                }
            }
        })
        .await
        .context("Jcode daemon did not acknowledge session MCP")?
    }

    pub(super) async fn release_session_mcp(&self) -> Result<()> {
        if self.has_session_mcp {
            tokio::time::timeout(
                std::time::Duration::from_secs(4),
                self.set_session_mcp(Vec::new()),
            )
            .await
            .context("timed out removing session MCP servers")??;
        }
        Ok(())
    }

    pub(super) async fn wait_for_done(&self, request_id: u64) -> Result<()> {
        loop {
            match self.read_event().await? {
                ServerEvent::Ack { .. } => {}
                ServerEvent::Done { id } if id == request_id => return Ok(()),
                ServerEvent::Error { id, message, .. } if id == request_id => {
                    anyhow::bail!(message)
                }
                _ => {}
            }
        }
    }

    pub(super) async fn select_model(&self, requested: String) -> Result<String> {
        let request_id = self.next_id();
        self.send(&Request::SetModel {
            id: request_id,
            model: requested.clone(),
        })
        .await?;
        loop {
            match self.read_event().await? {
                ServerEvent::Ack { .. } => {}
                ServerEvent::ModelChanged {
                    id,
                    model,
                    provider_name,
                    error,
                    reasoning_effort,
                    ..
                } if id == request_id => {
                    if let Some(error) = error {
                        anyhow::bail!(error);
                    }
                    self.ui_state.lock().await.apply_model_changed(
                        model.clone(),
                        provider_name,
                        reasoning_effort,
                    );
                    *self.selected_model.lock().await = Some(requested);
                    return Ok(model);
                }
                ServerEvent::Error { id, message, .. } if id == request_id => {
                    anyhow::bail!(message)
                }
                _ => {}
            }
        }
    }

    pub(super) async fn select_effort(&self, requested: String) -> Result<String> {
        let request_id = self.next_id();
        self.send(&Request::SetReasoningEffort {
            id: request_id,
            effort: requested.clone(),
            target_session_id: None,
        })
        .await?;
        loop {
            match self.read_event().await? {
                ServerEvent::Ack { .. } => {}
                ServerEvent::ReasoningEffortChanged {
                    id,
                    effort,
                    model,
                    error,
                } if id == request_id => {
                    if let Some(error) = error {
                        anyhow::bail!(error);
                    }
                    let mut state = self.ui_state.lock().await;
                    state.reasoning_effort.clone_from(&effort);
                    if let Some(model) = model {
                        state.model = Some(model);
                    }
                    return Ok(effort.unwrap_or(requested));
                }
                ServerEvent::Error { id, message, .. } if id == request_id => {
                    anyhow::bail!(message)
                }
                _ => {}
            }
        }
    }

    pub(super) fn id(&self) -> &str {
        &self.session_id
    }

    pub(super) fn with_session_env(self, session_env: Option<HashMap<String, String>>) -> Self {
        Self {
            session_env,
            ..self
        }
    }

    pub(super) async fn add_configuration(&self, result: &mut Value) {
        let state = self.ui_state.lock().await;
        insert_session_configuration(result, &state);
    }

    pub(super) async fn configuration_options(&self) -> Vec<Value> {
        let state = self.ui_state.lock().await;
        session_config_options(&state)
    }

    pub(super) async fn model_description(&self) -> String {
        match self.ui_state.lock().await.model.as_deref() {
            Some(model) => format!("Current model: `{model}`"),
            None => "The daemon did not report a current model.".to_string(),
        }
    }

    pub(super) async fn effort_description(&self) -> String {
        let state = self.ui_state.lock().await;
        let available = available_efforts(&state);
        let current = effective_effort(&state, &available)
            .or(state.reasoning_effort.as_deref())
            .unwrap_or("provider default");
        if available.is_empty() {
            format!("Current reasoning effort: `{current}`.")
        } else {
            format!(
                "Current reasoning effort: `{current}`. Available: {}.",
                available
                    .iter()
                    .map(|effort| format!("`{effort}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    }

    pub(super) async fn context_usage(
        &self,
        usage: &mut TurnUsage,
        event: &ServerEvent,
        effective_budget: Option<usize>,
    ) -> Option<(u64, u64)> {
        let state = self.ui_state.lock().await;
        let used =
            usage.observe_snapshot(event, state.provider_name.as_deref().unwrap_or_default())?;
        let limit = effective_budget
            .filter(|n| *n > 0)
            .map_or_else(|| state.context_limit(), |n| n as u64);
        Some((used, limit))
    }

    pub(super) async fn observe_model(
        &self,
        model: String,
        provider_name: Option<String>,
        reasoning_effort: Option<String>,
    ) -> Vec<Value> {
        let mut state = self.ui_state.lock().await;
        state.apply_model_changed(model, provider_name, reasoning_effort);
        session_config_options(&state)
    }

    pub(super) async fn refresh_model_catalog(&self) -> Result<String> {
        let id = self.next_id();
        self.send(&Request::GetModelCatalog {
            id,
            subscribe_usage_updates: false,
        })
        .await?;
        loop {
            match self.read_event().await? {
                ServerEvent::History {
                    id: event_id,
                    provider_name,
                    provider_model,
                    available_models,
                    ..
                } if event_id == id => {
                    let mut state = self.ui_state.lock().await;
                    if provider_name.is_some() {
                        state.provider_name = provider_name;
                    }
                    if provider_model.is_some() {
                        state.model = provider_model;
                    }
                    state.available_models = available_models;
                    return Ok(format_model_catalog(
                        state.model.as_deref(),
                        &state.available_models,
                    ));
                }
                ServerEvent::Error {
                    id: event_id,
                    message,
                    ..
                } if event_id == id => {
                    anyhow::bail!(message);
                }
                _ => {}
            }
        }
    }

    pub(super) fn begin_prompt(&self) -> bool {
        self.prompt_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub(super) fn prompt_running(&self) -> bool {
        self.prompt_running.load(Ordering::Acquire)
    }

    pub(super) fn request_cancel(&self) -> bool {
        if self.prompt_running() {
            self.cancel_requested.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    pub(super) fn is_cancel_requested(&self) -> bool {
        self.cancel_requested.load(Ordering::SeqCst)
    }

    fn reset_cancel(&self) {
        self.cancel_requested.store(false, Ordering::SeqCst);
    }

    pub(super) fn finish_prompt(&self) {
        self.reset_cancel();
        self.prompt_running.store(false, Ordering::SeqCst);
    }

    pub(super) async fn activate_skill(&self, skill: &crate::skill::Skill) -> String {
        *self.active_skill.lock().await = Some(skill.name.clone());
        format!("Activated skill: {} - {}", skill.name, skill.description)
    }

    pub(super) async fn send_prompt(
        &self,
        content: String,
        images: Vec<(String, String)>,
    ) -> Result<u64> {
        let active_skill = self.active_skill.lock().await.clone();
        let id = self.next_id();
        self.reset_cancel();
        self.send(&Request::Message {
            attachments: Vec::new(),
            id,
            jarvis_voice: false,
            resume_cache_pause: false,
            content,
            images,
            system_reminder: None,
            active_skill,
            no_reply: false,
            reconcile_turn: None,
        })
        .await?;
        Ok(id)
    }

    pub(super) fn disconnect(&self) {
        if let DaemonTransport::Managed(connection) = &self.transport {
            connection.close();
        }
    }

    pub(super) fn activity(&self) -> Arc<std::sync::Mutex<SessionActivity>> {
        Arc::clone(&self.activity)
    }

    pub(super) fn take_idle_events(&mut self) -> Option<tokio::sync::mpsc::Receiver<IdleEvent>> {
        match &mut self.transport {
            DaemonTransport::Managed(connection) => connection.take_idle_events(),
            DaemonTransport::Direct(_) => None,
        }
    }

    fn into_socket(self) -> Result<DaemonSocket> {
        match self.transport {
            DaemonTransport::Direct(socket) => Ok(socket),
            DaemonTransport::Managed(_) => anyhow::bail!("expected a direct daemon connection"),
        }
    }

    pub(super) fn maintain<F, Fut>(
        mut self,
        mcp_servers: Vec<SessionMcpServer>,
        timeout: Duration,
        restore: F,
    ) -> Result<Self>
    where
        F: Fn(Arc<ReconnectSession>, Option<String>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(DaemonSocket, Vec<Value>)>> + Send + 'static,
    {
        let DaemonTransport::Direct(socket) = self.transport else {
            anyhow::bail!("cannot manage an already managed daemon connection");
        };
        self.has_session_mcp = !mcp_servers.is_empty();
        let context = Arc::new(ReconnectSession {
            session_id: self.session_id.clone(),
            working_dir: self
                .working_dir
                .clone()
                .context("cannot reconnect without a workspace")?,
            env: self.session_env.clone(),
            mcp_servers,
            model: Arc::clone(&self.selected_model),
            ui_state: Arc::clone(&self.ui_state),
        });
        self.transport = DaemonTransport::Managed(ManagedConnection::new(
            socket,
            Arc::clone(&self.selected_model),
            timeout,
            move |reload_id| restore(Arc::clone(&context), reload_id),
        ));
        Ok(self)
    }

    pub(super) fn new(
        session_id: String,
        reader: ReadHalf,
        writer: WriteHalf,
        next_request_id: u64,
    ) -> Self {
        Self {
            session_id,
            transport: DaemonTransport::Direct(DaemonSocket::new(reader, writer)),
            next_request_id: AtomicU64::new(next_request_id),
            prompt_running: AtomicBool::new(false),
            cancel_requested: AtomicBool::new(false),
            ui_state: Arc::new(Mutex::new(SessionUiState::default())),
            session_env: None,
            has_session_mcp: false,
            selected_model: Arc::new(Mutex::new(None)),
            working_dir: None,
            active_skill: Mutex::new(None),
            activity: Arc::default(),
        }
    }

    pub(super) fn with_history(
        self,
        session_id: String,
        working_dir: PathBuf,
        ui_state: SessionUiState,
    ) -> Self {
        Self {
            session_id,
            working_dir: Some(working_dir),
            ui_state: Arc::new(Mutex::new(ui_state)),
            ..self
        }
    }

    /// Effective skills for this session: global skills plus the workspace's
    /// project-local overlay, loaded fresh so newly installed skills resolve.
    pub(super) fn skills(&self) -> crate::skill::SkillRegistry {
        crate::skill::SkillRegistry::load_for_working_dir(self.working_dir.as_deref())
            .unwrap_or_default()
    }

    pub(super) fn next_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) async fn send(&self, request: &Request) -> Result<()> {
        match &self.transport {
            DaemonTransport::Managed(connection) => connection.send(request).await,
            DaemonTransport::Direct(socket) => socket.send(request).await,
        }
    }

    pub(super) async fn read_event(&self) -> Result<ServerEvent> {
        match &self.transport {
            DaemonTransport::Managed(connection) => connection.read_event().await,
            DaemonTransport::Direct(socket) => socket.read_event().await,
        }
    }

    pub(super) async fn apply_session_env(&self) -> Result<()> {
        let Some(env) = &self.session_env else {
            return Ok(());
        };
        let id = self.next_id();
        self.send(&Request::SetSessionEnv {
            id,
            env: env.clone(),
        })
        .await?;
        self.wait_for_done(id)
            .await
            .context("failed to apply ACP session environment (--session-env inherit)")
    }
}
