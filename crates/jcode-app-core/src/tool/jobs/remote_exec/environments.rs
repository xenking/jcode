use super::*;

/// Name used for a worker that did not announce one.
pub const DEFAULT_ENV_NAME: &str = "worker";
/// Name of the in-runtime environment for sessions with no remote worker.
pub const LOCAL_ENV_NAME: &str = "local";

pub(super) fn sanitize_env_name(name: &str) -> String {
    name.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(64)
        .collect()
}

struct EnvSlot {
    config: SessionWorkerConfig,
    client: Option<Arc<Client>>,
    connected_at: Option<std::time::SystemTime>,
}

impl EnvSlot {
    fn online(&self) -> bool {
        self.client
            .as_ref()
            .is_some_and(|c| !c.stopped.load(Ordering::Acquire) && !c.frames.is_closed())
    }
}

#[derive(Default)]
struct SessionEnvs {
    envs: std::collections::BTreeMap<String, EnvSlot>,
    active: Option<String>,
}

/// Named execution environments per session.
static SESSION_ENVS: std::sync::LazyLock<StdMutex<HashMap<String, SessionEnvs>>> =
    std::sync::LazyLock::new(|| StdMutex::new(HashMap::new()));

/// Fired whenever any execution environment connects, disconnects or the
/// active environment changes. `env wait` parks on this, so waiting for an
/// environment costs no model tokens.
static ENV_CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub(super) fn notify_changed() {
    ENV_CHANGED.notify_waiters();
}

/// Attach a reverse-connected stream (for example, an upgraded TCP/WebSocket
/// connection from a local machine behind NAT) as the execution worker for
/// `session_id`.
pub async fn attach_session_worker_stream<R, W>(
    session_id: impl Into<String>,
    reader: R,
    writer: W,
    working_dir: Option<PathBuf>,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    attach_named_session_worker_stream(session_id, None, reader, writer, working_dir).await;
}

/// Like [`attach_session_worker_stream`], but registers the stream as the
/// named execution environment `env_name` (for example the user's laptop
/// hostname or `jcode-cloud`). A session can hold several environments; the
/// active one receives routed tool calls and the `env` tool switches between
/// them or waits for one to come back online.
pub async fn attach_named_session_worker_stream<R, W>(
    session_id: impl Into<String>,
    env_name: Option<String>,
    reader: R,
    writer: W,
    working_dir: Option<PathBuf>,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let session_id = session_id.into();
    let name = env_name
        .map(|n| sanitize_env_name(&n))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| DEFAULT_ENV_NAME.to_string());
    let mut pool = CLIENTS.lock().await;
    let client = spawn_client_io(reader, writer, None, String::new());
    let config = SessionWorkerConfig {
        command: String::new(),
        working_dir,
    };
    let make_active = {
        let mut envs = SESSION_ENVS.lock().unwrap_or_else(|e| e.into_inner());
        let entry = envs.entry(session_id.clone()).or_default();
        entry.envs.insert(
            name.clone(),
            EnvSlot {
                config: config.clone(),
                client: Some(Arc::clone(&client)),
                connected_at: Some(std::time::SystemTime::now()),
            },
        );
        // Become active when nothing is active, when this is the active env
        // reconnecting, or when the active env is offline (failover only
        // happens to an environment that is actually reachable).
        let take = match entry.active.as_deref() {
            None => true,
            Some(active) if active == name => true,
            Some(active) => !entry.envs.get(active).is_some_and(EnvSlot::online),
        };
        if take {
            entry.active = Some(name.clone());
        }
        take
    };
    if make_active {
        {
            let mut map = SESSION_WORKERS.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(session_id.clone(), config);
        }
        pool.insert(Some(session_id), client);
    }
    ENV_CHANGED.notify_waiters();
}

/// Remove a session's worker registration and tear down its live worker if any.
pub async fn unregister_session_worker(session_id: &str) {
    let mut pool = CLIENTS.lock().await;
    SESSION_ENVS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(session_id);
    ENV_CHANGED.notify_waiters();
    {
        let mut map = SESSION_WORKERS.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(session_id);
    }
    pool.remove(&Some(session_id.to_owned()));
}

/// Public view of one execution environment.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EnvStatus {
    pub name: String,
    pub online: bool,
    pub active: bool,
    pub working_dir: Option<PathBuf>,
    pub connected_secs_ago: Option<u64>,
}

/// List the execution environments known for `session_id`.
pub fn list_envs(session_id: &str) -> Vec<EnvStatus> {
    let envs = SESSION_ENVS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = envs.get(session_id) else {
        return Vec::new();
    };
    entry
        .envs
        .iter()
        .map(|(name, slot)| EnvStatus {
            name: name.clone(),
            online: slot.online(),
            active: entry.active.as_deref() == Some(name),
            working_dir: slot.config.working_dir.clone(),
            connected_secs_ago: slot
                .connected_at
                .map(|t| t.elapsed().map_or(0, |d| d.as_secs())),
        })
        .collect()
}

/// Make `name` the active execution environment for `session_id`.
pub async fn switch_env(session_id: &str, name: &str) -> Result<EnvStatus> {
    let mut pool = CLIENTS.lock().await;
    let (config, client) = {
        let mut envs = SESSION_ENVS.lock().unwrap_or_else(|e| e.into_inner());
        let entry = envs.get_mut(session_id).with_context(|| {
            "no execution environments are registered for this session".to_string()
        })?;
        let slot = entry.envs.get(name).with_context(|| {
            format!(
                "unknown execution environment `{name}`. Known: {}",
                entry.envs.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        })?;
        if !slot.online() {
            anyhow::bail!(
                "execution environment `{name}` is offline. Use `env wait` with name=`{name}` to wait for it."
            );
        }
        let out = (slot.config.clone(), slot.client.clone());
        entry.active = Some(name.to_string());
        out
    };
    {
        let mut map = SESSION_WORKERS.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(session_id.to_string(), config);
    }
    if let Some(client) = client {
        pool.insert(Some(session_id.to_string()), client);
    }
    ENV_CHANGED.notify_waiters();
    list_envs(session_id)
        .into_iter()
        .find(|e| e.name == name)
        .context("environment vanished during switch")
}

/// Outcome of [`wait_for_env`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvWaitOutcome {
    Online(EnvStatus),
    TimedOut,
}

/// Wait without polling until `name` (or, with `None`, any environment) is
/// online. Returns immediately when it already is.
pub async fn wait_for_env(
    session_id: &str,
    name: Option<&str>,
    timeout: std::time::Duration,
) -> EnvWaitOutcome {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let notified = ENV_CHANGED.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Some(found) = list_envs(session_id)
            .into_iter()
            .find(|e| e.online && name.is_none_or(|n| e.name == n))
        {
            return EnvWaitOutcome::Online(found);
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            return EnvWaitOutcome::TimedOut;
        }
    }
}

/// Short guidance appended to disconnect errors so the agent can pick a
/// sensible next step instead of retrying blindly.
pub(super) fn env_hint(session_id: &str) -> String {
    let envs = list_envs(session_id);
    if envs.is_empty() {
        return String::new();
    }
    let others: Vec<String> = envs
        .iter()
        .filter(|e| !e.active)
        .map(|e| {
            format!(
                "{} ({})",
                e.name,
                if e.online { "online" } else { "offline" }
            )
        })
        .collect();
    let mut hint = String::from(
        " The execution environment is offline. Use the `env` tool: action=wait blocks (no tokens used) until it reconnects",
    );
    if others.is_empty() {
        hint.push('.');
    } else {
        hint.push_str(&format!(
            ", or action=switch to another environment: {}.",
            others.join(", ")
        ));
    }
    hint.push_str(" A command that was in flight may or may not have completed.");
    hint
}
