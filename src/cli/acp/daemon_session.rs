use super::reconnect::{DaemonSocket, DaemonTransport, ManagedConnection};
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

    pub(super) async fn restore(&self, candidate: DaemonSession) -> Result<DaemonSocket> {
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
            let id = candidate.next_id();
            candidate.send(&Request::SetModel { id, model }).await?;
            candidate.wait_for_model_changed(id).await?;
        }
        let state = candidate.read_ui(Clone::clone).await;
        *self.ui_state.lock().await = state;
        candidate.into_socket()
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

    pub(super) async fn wait_for_model_changed(&self, request_id: u64) -> Result<()> {
        loop {
            match self.read_event().await? {
                ServerEvent::Ack { .. } => {}
                ServerEvent::ModelChanged {
                    id,
                    model,
                    provider_name,
                    error,
                    ..
                } if id == request_id => {
                    if let Some(error) = error {
                        anyhow::bail!(error);
                    }
                    let mut state = self.ui_state.lock().await;
                    state.model = Some(model);
                    if provider_name.is_some() {
                        state.provider_name = provider_name;
                    }
                    return Ok(());
                }
                ServerEvent::Error { id, message, .. } if id == request_id => {
                    anyhow::bail!(message)
                }
                _ => {}
            }
        }
    }

    pub(super) async fn wait_for_effort_changed(&self, request_id: u64) -> Result<()> {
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
                    state.reasoning_effort = effort;
                    if let Some(model) = model {
                        state.model = Some(model);
                    }
                    return Ok(());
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

    pub(super) fn with_id(self, session_id: String) -> Self {
        Self { session_id, ..self }
    }

    pub(super) fn with_session_env(self, session_env: Option<HashMap<String, String>>) -> Self {
        Self {
            session_env,
            ..self
        }
    }

    pub(super) async fn read_ui<T>(&self, read: impl FnOnce(&SessionUiState) -> T) -> T {
        let state = self.ui_state.lock().await;
        read(&state)
    }

    pub(super) async fn update_ui<T>(&self, update: impl FnOnce(&mut SessionUiState) -> T) -> T {
        let mut state = self.ui_state.lock().await;
        update(&mut state)
    }

    pub(super) async fn remember_model(&self, model: String) {
        *self.selected_model.lock().await = Some(model);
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

    pub(super) fn reset_cancel(&self) {
        self.cancel_requested.store(false, Ordering::SeqCst);
    }

    pub(super) fn finish_prompt(&self) {
        self.reset_cancel();
        self.prompt_running.store(false, Ordering::SeqCst);
    }

    pub(super) async fn set_active_skill(&self, name: String) {
        *self.active_skill.lock().await = Some(name);
    }

    pub(super) async fn active_skill(&self) -> Option<String> {
        self.active_skill.lock().await.clone()
    }

    pub(super) fn disconnect(&self) {
        if let DaemonTransport::Managed(connection) = &self.transport {
            connection.close();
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
        Fut: Future<Output = Result<DaemonSocket>> + Send + 'static,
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
        }
    }

    pub(super) fn with_working_dir(self, working_dir: PathBuf) -> Self {
        Self {
            working_dir: Some(working_dir),
            ..self
        }
    }

    /// Effective skills for this session: global skills plus the workspace's
    /// project-local overlay, loaded fresh so newly installed skills resolve.
    pub(super) fn skills(&self) -> crate::skill::SkillRegistry {
        crate::skill::SkillRegistry::load_for_working_dir(self.working_dir.as_deref())
            .unwrap_or_default()
    }

    pub(super) fn with_ui_state(self, state: SessionUiState) -> Self {
        Self {
            ui_state: Arc::new(Mutex::new(state)),
            ..self
        }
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
