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

/// Attach an unnamed execution worker to a session.
pub async fn attach_session_worker_stream<R, W>(
    session_id: impl Into<String>,
    reader: R,
    writer: W,
    working_dir: Option<PathBuf>,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let _disconnected =
        attach_named_session_worker_stream(session_id, None, None, reader, writer, working_dir)
            .await;
}

/// Like [`attach_session_worker_stream`], but registers the stream as the
/// named execution environment `env_name` (for example the user's laptop
/// hostname or `jcode-cloud`). A session can hold several environments; the
/// active one receives routed tool calls and the `env` tool switches between
/// them or waits for one to come back online.
pub async fn attach_named_session_worker_stream<R, W>(
    session_id: impl Into<String>,
    env_name: Option<String>,
    client_env: Option<String>,
    reader: R,
    writer: W,
    working_dir: Option<PathBuf>,
) -> tokio::sync::oneshot::Receiver<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    attach_gateway_worker_stream(
        session_id,
        env_name,
        client_env,
        reader,
        writer,
        working_dir,
        Default::default(),
    )
    .await
}

/// Only a worker that explicitly negotiated `probe_env.v1` on this stream
/// can be sent a liveness probe. Legacy and anonymous peers opt out.
pub(crate) async fn attach_gateway_worker_stream<R, W>(
    session_id: impl Into<String>,
    env_name: Option<String>,
    client_env: Option<String>,
    reader: R,
    writer: W,
    working_dir: Option<PathBuf>,
    capabilities: jcode_serverless::gateway::WorkerCapabilities,
) -> tokio::sync::oneshot::Receiver<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let session_id = session_id.into();
    if sandbox::managed(&session_id) || session_id.starts_with(SWARM_CHILD_PREFIX) {
        // The Cloud scope accepts only verified broker connections.
        return oneshot::channel().1;
    }
    let announced = env_name
        .map(|n| sanitize_env_name(&n))
        .filter(|n| !n.is_empty())
        // Keep an actual machine named sandbox addressable without letting it
        // impersonate the broker's public or internal slot.
        .map(|n| {
            if n == sandbox::NAME {
                "device:sandbox".into()
            } else {
                n
            }
        });
    let name = announced
        .clone()
        .unwrap_or_else(|| DEFAULT_ENV_NAME.to_string());
    let mut pool = CLIENTS.lock().await;
    let (client, disconnected) =
        spawn_client_io(reader, writer, None, String::new(), announced, client_env);
    client.configure(capabilities);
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
        // A different machine coming online does not own a hosted turn's
        // checkout. Reconnect the same slot or wait for an explicit switch.
        let take = match entry.active.as_deref() {
            None => true,
            Some(sandbox::SLOT) => false,
            Some(active) if active == name => true,
            Some(_) if policy::scoped(&session_id) => false,
            Some(active) => !entry.envs.get(active).is_some_and(EnvSlot::online),
        };
        if take {
            entry.active = Some(name.clone());
            // Publish the selected slot and its registration atomically.
            SESSION_WORKERS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(session_id.clone(), config);
        }
        take
    };
    if make_active && !dispatch::native(&session_id) {
        pool.insert(Some(session_id), client);
    }
    ENV_CHANGED.notify_waiters();
    disconnected
}

/// Remove a session's worker registration and tear down its live worker if any.
pub async fn unregister_session_worker(session_id: &str) {
    let mut pool = CLIENTS.lock().await;
    {
        let mut envs = SESSION_ENVS.lock().unwrap_or_else(|e| e.into_inner());
        let mut map = SESSION_WORKERS.lock().unwrap_or_else(|e| e.into_inner());
        envs.remove(session_id);
        map.remove(session_id);
    }
    ENV_CHANGED.notify_waiters();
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
    if session_id.starts_with(SWARM_CHILD_PREFIX) {
        let Ok(target) = swarm_target(session_id) else {
            return Vec::new();
        };
        return list_envs(&target.parent)
            .into_iter()
            .filter(|env| env.name == sandbox::display_name(&target.name))
            .map(|env| EnvStatus {
                active: true,
                ..env
            })
            .collect();
    }
    let envs = SESSION_ENVS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = envs.get(session_id) else {
        return Vec::new();
    };
    let mut statuses = entry
        .envs
        .iter()
        .filter(|(name, _)| {
            name.as_str() != sandbox::SLOT
                || sandbox::managed(session_id)
                || entry.sandbox_turn.upgrade().is_some()
        })
        .map(|(name, slot)| EnvStatus {
            name: sandbox::display_name(name).to_owned(),
            online: slot.online(),
            active: entry.active.as_deref() == Some(name),
            working_dir: slot.config.working_dir.clone(),
            connected_secs_ago: slot
                .connected_at
                .map(|t| t.elapsed().map_or(0, |d| d.as_secs())),
        })
        .collect::<Vec<_>>();
    if entry.active.as_deref() == Some(sandbox::SLOT) && !statuses.iter().any(|slot| slot.active) {
        statuses.push(EnvStatus {
            name: sandbox::NAME.into(),
            online: false,
            active: true,
            working_dir: None,
            connected_secs_ago: None,
        });
    }
    statuses
}

/// Make `name` the active execution environment for `session_id`.
pub async fn switch_env(session_id: &str, name: &str) -> Result<EnvStatus> {
    anyhow::ensure!(
        !session_id.starts_with(SWARM_CHILD_PREFIX) && !sandbox::managed(session_id),
        "this session is pinned to its attached worker"
    );
    if matches!(name, sandbox::SLOT | sandbox::NAME) {
        anyhow::ensure!(
            sandbox::native_recovery(session_id),
            "Sandbox selection is unavailable on this turn."
        );
        anyhow::bail!("Use env action=sandbox to select a sandbox.");
    }
    let mut pool = CLIENTS.lock().await;
    let client = {
        let mut envs = SESSION_ENVS.lock().unwrap_or_else(|e| e.into_inner());
        let entry = envs.get_mut(session_id).with_context(|| {
            "no execution environments are registered for this session".to_string()
        })?;
        let slot = entry.envs.get(name).with_context(|| {
            format!(
                "unknown execution environment `{name}`. Known: {}",
                entry
                    .envs
                    .keys()
                    .filter(|key| key.as_str() != sandbox::SLOT)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
        if !slot.online() {
            anyhow::bail!(
                "execution environment `{name}` is offline. Use `env wait` with name=`{name}` to wait for it."
            );
        }
        SESSION_WORKERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_owned(), slot.config.clone());
        entry.active = Some(name.to_string());
        slot.client.clone()
    };
    if let Some(client) = client {
        if !dispatch::native(session_id) {
            pool.insert(Some(session_id.to_string()), client.clone());
        }
        client.observe(session_id, false);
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
    if sandbox::managed(session_id) {
        return " Verify the previous outcome before retrying. Use env action=list to check sandbox availability.".into();
    }
    if sandbox::selected(session_id) {
        return " Use the env tool with action=sandbox to reconnect. Verify the previous outcome before retrying.".into();
    }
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

pub(super) const SWARM_CHILD_PREFIX: &str = "gateway-swarm:::";

impl SessionEnvs {
    fn swarm_slot(&self, parent: &str, name: &str) -> Option<&EnvSlot> {
        if name == sandbox::SLOT && !sandbox::managed(parent) {
            self.sandbox_turn.upgrade()?;
        }
        self.envs
            .get(name)
            .filter(|slot| slot.config.command.is_empty() && slot.online())
    }
}

pub(super) struct SwarmTarget {
    pub(super) parent: String,
    name: String,
}

static SWARM_TARGETS: std::sync::LazyLock<StdMutex<HashMap<String, Arc<SwarmTarget>>>> =
    std::sync::LazyLock::new(|| StdMutex::new(HashMap::new()));

struct SwarmBinding(String);

impl Drop for SwarmBinding {
    fn drop(&mut self) {
        SWARM_TARGETS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
        ENV_CHANGED.notify_waiters();
    }
}

/// Keep this guard for the child's lifetime. Only a live device or authorized
/// sandbox can be inherited, never a command, another alias or the global pool.
pub(crate) fn bind_swarm_child(
    parent: &str,
    child: &str,
) -> anyhow::Result<impl Send + Sync + use<>> {
    anyhow::ensure!(
        child
            .strip_prefix(SWARM_CHILD_PREFIX)
            .is_some_and(|id| { id.len() == 36 && uuid::Uuid::parse_str(id).is_ok() }),
        "expected gateway-swarm:::<uuid> child id"
    );
    anyhow::ensure!(
        !parent.is_empty() && !parent.starts_with(SWARM_CHILD_PREFIX),
        "invalid swarm parent"
    );
    let envs = SESSION_ENVS.lock().unwrap_or_else(|e| e.into_inner());
    let name = envs
        .get(parent)
        .and_then(|entry| {
            let name = entry.active.as_ref()?;
            entry.swarm_slot(parent, name).map(|_| name)
        })
        .context(
            if sandbox::managed(parent)
                || envs
                    .get(parent)
                    .is_some_and(|entry| entry.active.as_deref() == Some(sandbox::SLOT))
            {
                sandbox::NO_ENV
            } else {
                "swarm parent has no live attached worker"
            },
        )?;
    let workers = SESSION_WORKERS.lock().unwrap_or_else(|e| e.into_inner());
    anyhow::ensure!(
        name == sandbox::SLOT
            || workers
                .get(parent)
                .is_some_and(|cfg| cfg.command.is_empty()),
        "swarm parent is not using an attached worker"
    );
    let mut targets = SWARM_TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    anyhow::ensure!(!targets.contains_key(child), "swarm child already bound");
    targets.insert(
        child.to_owned(),
        Arc::new(SwarmTarget {
            parent: parent.to_owned(),
            name: name.clone(),
        }),
    );
    let activity = jcode_serverless::gateway::EnvironmentActivity::worker_lifetime(parent);
    Ok((SwarmBinding(child.to_owned()), activity))
}

pub(super) fn swarm_target(child: &str) -> Result<Arc<SwarmTarget>> {
    bound_swarm_target(child).context("swarm child has no attached worker binding")
}

pub(super) fn bound_swarm_target(child: &str) -> Option<Arc<SwarmTarget>> {
    SWARM_TARGETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(child)
        .cloned()
}

pub(super) fn swarm_worker(target: &SwarmTarget) -> Option<(Arc<Client>, Option<PathBuf>)> {
    // A binding pins the slot, not permission to use a warm native channel
    // after its turn has ended or a client has lost authorization.
    let envs = SESSION_ENVS.lock().unwrap_or_else(|e| e.into_inner());
    let slot = envs
        .get(&target.parent)?
        .swarm_slot(&target.parent, &target.name)?;
    Some((slot.client.clone()?, slot.config.working_dir.clone()))
}

pub(super) async fn swarm_client(
    child: &str,
) -> Result<(Arc<SwarmTarget>, Arc<Client>, Option<PathBuf>)> {
    let target = swarm_target(child)?;
    let deadline = tokio::time::Instant::now() + REQUIRED_WORKER_RECONNECT_WAIT;
    loop {
        let notified = ENV_CHANGED.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let worker = swarm_worker(&target);
        // A waiting call must not follow a later binding of the same id.
        anyhow::ensure!(
            Arc::ptr_eq(&target, &swarm_target(child)?),
            "swarm child binding changed"
        );
        if let Some((client, cwd)) = worker {
            return Ok((target, client, cwd));
        }
        anyhow::ensure!(
            target.name != sandbox::SLOT,
            "Sandbox is offline. Ask the coordinator to use the env tool with action=sandbox."
        );
        tokio::time::timeout_at(deadline, notified)
            .await
            .context("swarm parent's attached worker is offline")?;
    }
}

pub(super) fn submitting_slot<'a>(
    entry: Option<&'a SessionEnvs>,
    client_env: &str,
) -> Result<Option<(&'a str, &'a Arc<Client>)>> {
    let Some(entry) = entry else { return Ok(None) };
    let mut matching = entry.envs.iter().filter_map(|(name, slot)| {
        let client = slot.client.as_ref()?;
        (slot.config.command.is_empty()
            && client.client_env.as_deref() == Some(client_env)
            && client.online())
        .then_some((name.as_str(), client))
    });
    let worker = matching.next();
    anyhow::ensure!(matching.next().is_none(), "ambiguous submitting worker");
    Ok(worker)
}

pub(super) async fn submit_swarm(
    child: &str,
    call: impl FnOnce(Option<PathBuf>) -> Frame,
) -> Result<(Arc<Client>, transport::Request)> {
    const NOT_RUN: &str =
        "The swarm child's attached worker is offline or changed. The tool was not run.";
    let (target, client, cwd) = swarm_client(child).await?;
    if target.name != sandbox::SLOT {
        anyhow::ensure!(client.reachable().await, NOT_RUN);
    }
    let envs = SESSION_ENVS.lock().unwrap_or_else(|e| e.into_inner());
    let targets = SWARM_TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    let slot = envs
        .get(&target.parent)
        .and_then(|entry| entry.swarm_slot(&target.parent, &target.name))
        .context(NOT_RUN)?;
    anyhow::ensure!(
        targets
            .get(child)
            .is_some_and(|current| Arc::ptr_eq(current, &target))
            && slot
                .client
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &client))
            && slot.config.working_dir == cwd,
        NOT_RUN
    );
    let request = client.submit(call(cwd)).context(NOT_RUN)?;
    Ok((client, request))
}
