//! Remote execution seam: run workspace tools in a separate execution
//! environment while the agent runtime (model loop, session state, hooks,
//! telemetry, context guard) stays where it is.
//!
//! The runtime sets `JCODE_EXEC_WORKER` to a shell command whose stdin/stdout
//! speak the newline-delimited JSON protocol below. The command is the whole
//! transport contract, so the same runtime can target a local process
//! (`jcode server exec-worker`), a container (`docker exec -i box jcode server
//! exec-worker`), an SSH host, or a serverless sandbox behind a relay.
//!
//! Only tools that touch the workspace are routed. Everything else (todo,
//! swarm, memory, web search, MCP, batch fanout) keeps running in the runtime,
//! and `batch` subcalls are routed individually because they dispatch through
//! the registry.
//!
//! Prototype limits, see `docs/SERVERLESS.md`: no interactive stdin
//! forwarding, and a command that runs past ten minutes is promoted inside
//! the worker. Sessions can register a dedicated worker; otherwise they share
//! the process-wide worker.
use super::{Registry, Tool, ToolContext, ToolExecutionMode, ToolImage, ToolOutput};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

static ENV_CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

#[path = "remote_exec/hostname.rs"]
mod hostname;
#[path = "remote_exec/receipt_images.rs"]
mod receipt_images;
pub(crate) use receipt_images::ReceiptImages;

/// Shell command that starts the execution worker.
pub const WORKER_ENV: &str = "JCODE_EXEC_WORKER";
/// Working directory inside the execution environment. Replaces the runtime's
/// own working directory, which usually does not exist there.
pub const WORKDIR_ENV: &str = "JCODE_EXEC_WORKDIR";
/// Name a reverse-connected worker announces for its execution environment.
/// Defaults to the machine hostname.
pub const ENV_NAME_ENV: &str = "JCODE_EXEC_ENV_NAME";

/// Per-session worker binding (used by multi-session / multi-tenant runtimes
/// to attach each session to its own sandbox without relying on process-wide env).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionWorkerConfig {
    pub command: String,
    pub working_dir: Option<PathBuf>,
}

/// Environment snapshot reported by an execution worker via `ProbeEnv`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerEnvInfo {
    pub os: String,
    pub arch: String,
    pub hostname: Option<String>,
    pub working_dir: Option<PathBuf>,
    pub git_branch: Option<String>,
}

/// Outcome of a shell hook executed inside the remote execution environment.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteHookOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

/// Tools whose effects belong to the workspace.
///
/// `bg` is deliberately absent. Background tasks are owned by the runtime:
/// a slow remote call is an ordinary future there, so the runtime's manager
/// adopts it, and `bg` must look in that manager, not in the worker's.
const ROUTED: &[&str] = &["bash", "read", "write", "edit", "apply_patch", "agentgrep"];

/// Longest foreground command the worker runs before `bash` promotes it into
/// the worker's own background manager, where the runtime cannot follow.
const BACKGROUND_COMMAND_TIMEOUT_MS: u64 = 600_000;
/// Include delivery time in both the caller's deadline and the reverse worker's
/// grace period for returning already accepted calls on a retiring connection.
const TOOL_REPLY_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(BACKGROUND_COMMAND_TIMEOUT_MS + 30_000);

/// Set in the worker process so it executes locally instead of re-routing.
static WORKER_MODE: AtomicBool = AtomicBool::new(false);

/// Sessions whose workspace lives on a client device. Their routed tools must
/// never fall back to running on the runtime host, even while the device's
/// worker is disconnected (for example right after a runtime restart, when the
/// in-memory worker registry is empty).
static REQUIRED_WORKERS: std::sync::LazyLock<StdMutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| StdMutex::new(std::collections::HashSet::new()));

/// How long a routed call waits for a required worker to reconnect before
/// failing with guidance instead of running on the wrong machine.
const REQUIRED_WORKER_RECONNECT_WAIT: std::time::Duration = std::time::Duration::from_secs(90);

/// Mark `session_id` as backed by a client-side execution worker.
pub fn require_session_worker(session_id: impl Into<String>) {
    REQUIRED_WORKERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session_id.into());
}

fn worker_required(session_id: &str) -> bool {
    REQUIRED_WORKERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(session_id)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Frame {
    Call {
        id: u64,
        name: String,
        input: Value,
        session_id: String,
        message_id: String,
        tool_call_id: String,
        working_dir: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        read_only_checkout: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supervised_bash: bool,
    },
    Infer {
        id: u64,
        binding: String,
        messages: Vec<crate::message::Message>,
        tools: Vec<crate::message::ToolDefinition>,
        system: String,
        /// The worker acknowledges support by using InferCallback, never a
        /// generic event that a legacy runtime might execute without a reply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        callback_v1: Option<inference::Mode>,
    },
    InferCallback {
        id: u64,
        request_id: String,
        tool_name: String,
        input: Value,
    },
    InferReceipt {
        id: u64,
        request_id: String,
        content: String,
        is_error: bool,
    },
    InferEvent {
        id: u64,
        event: Box<crate::message::StreamEvent>,
        /// Token counter layout only, never an account, provider or price.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_includes_cache: Option<bool>,
    },
    InferEnd {
        id: u64,
        error: Option<String>,
    },
    Cancel {
        id: u64,
    },
    ProbeEnv {
        id: u64,
        working_dir: Option<PathBuf>,
        // Older probe-capable peers ignore this field and send normal EnvInfo.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        health_only: bool,
    },
    EnvInfo {
        id: u64,
        info: WorkerEnvInfo,
    },
    RunHook {
        id: u64,
        command: String,
        stdin_json: String,
        working_dir: Option<PathBuf>,
        timeout_ms: u64,
    },
    HookResult {
        id: u64,
        outcome: RemoteHookOutcome,
    },
    OutputChunk {
        id: u64,
        stream: String,
        data: String,
    },
    Result {
        id: u64,
        output: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        metadata: Option<Value>,
        #[serde(default)]
        images: Vec<WireImage>,
        #[serde(default)]
        error: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
struct WireImage {
    media_type: String,
    data: String,
    #[serde(default)]
    label: Option<String>,
}

/// The configured worker command, unless this process is itself a worker.
fn worker_command() -> Result<Option<String>> {
    if WORKER_MODE.load(Ordering::Relaxed) {
        return Ok(None);
    }
    match jcode_env::var(WORKER_ENV) {
        Ok(command) => Ok((!command.trim().is_empty()).then_some(command)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error).context("execution worker command is not valid UTF-8"),
    }
}

/// Per-session worker registry. Sessions with an explicit registration get
/// their own isolated worker process and working directory; all others fall
/// back to `JCODE_EXEC_WORKER` (or run locally in-process when unset).
static SESSION_WORKERS: std::sync::LazyLock<StdMutex<HashMap<String, SessionWorkerConfig>>> =
    std::sync::LazyLock::new(|| StdMutex::new(HashMap::new()));

/// Bind `session_id` to a dedicated execution worker command and optional working dir.
pub fn register_session_worker(
    session_id: impl Into<String>,
    command: impl Into<String>,
    working_dir: Option<PathBuf>,
) {
    let mut map = SESSION_WORKERS.lock().unwrap_or_else(|e| e.into_inner());
    map.insert(
        session_id.into(),
        SessionWorkerConfig {
            command: command.into(),
            working_dir,
        },
    );
}

struct EnvSlot {
    config: SessionWorkerConfig,
    client: Option<Arc<Client>>,
    connected_at: Option<std::time::SystemTime>,
}

impl EnvSlot {
    fn online(&self) -> bool {
        self.client.as_ref().is_some_and(|c| c.online())
    }
}

#[derive(Default)]
struct SessionEnvs {
    envs: std::collections::BTreeMap<String, EnvSlot>,
    active: Option<String>,
    sandbox_turn: std::sync::Weak<sandbox::Permit>,
}

/// Named execution environments per session.
static SESSION_ENVS: std::sync::LazyLock<StdMutex<HashMap<String, SessionEnvs>>> =
    std::sync::LazyLock::new(|| StdMutex::new(HashMap::new()));

/// Update display-only transport liveness without selecting or visiting a slot.
pub(crate) fn refresh_activity(session: &str) {
    use jcode_serverless::gateway::EnvironmentActivity;
    if sandbox::managed(session) {
        // Direct chats have account- and chat-scoped presence, not native slots.
        return EnvironmentActivity::refresh(session);
    }
    let live = {
        let envs = SESSION_ENVS.lock().unwrap_or_else(|e| e.into_inner());
        envs.get(session)
            .into_iter()
            .flat_map(|entry| entry.envs.values())
            .filter(|slot| slot.online())
            .filter_map(|slot| {
                let client = slot.client.as_ref()?;
                Some((client.activity_target()?, Arc::downgrade(&client.alive)))
            })
            .collect()
    };
    EnvironmentActivity::refresh_native(session, &live);
}

#[path = "remote_exec/environments.rs"]
mod environments;
use environments::env_hint;
pub use environments::{
    DEFAULT_ENV_NAME, EnvStatus, EnvWaitOutcome, LOCAL_ENV_NAME,
    attach_named_session_worker_stream, attach_session_worker_stream, list_envs, switch_env,
    unregister_session_worker, wait_for_env,
};

#[path = "remote_exec/policy.rs"]
mod policy;
#[path = "remote_exec/sandbox.rs"]
pub(crate) mod sandbox;
pub(crate) use environments::attach_gateway_worker_stream;
pub(crate) use policy::scoped as reserved_worker_scope;

#[path = "remote_exec/dispatch.rs"]
mod dispatch;
use dispatch::{Target, session_worker_config};
pub(crate) use environments::bind_swarm_child;
use environments::{SWARM_CHILD_PREFIX, swarm_client, swarm_target, swarm_worker};

/// Whether this tool call should leave the runtime for `session_id`.
pub(crate) fn routes(tool: &str, session_id: &str) -> bool {
    ROUTED.contains(&tool) && has_remote_worker(session_id)
}

/// Whether `session_id` is backed by a remote execution worker (used to route
/// shell hooks and probe the remote environment).
pub fn has_remote_worker(session_id: &str) -> bool {
    session_id.starts_with(SWARM_CHILD_PREFIX)
        || !matches!(session_worker_config(session_id), Target::Local)
}

#[path = "remote_exec/transport.rs"]
mod transport;
use transport::{Client, spawn_client_io};
#[path = "remote_exec/inference.rs"]
mod inference;
pub(crate) use inference::{Callbacks, infer};
#[path = "remote_exec/video.rs"]
mod video;
pub(crate) use video::RemoteVideoReader;
#[path = "remote_exec/speech.rs"]
mod speech;
pub(crate) use speech::register_speech;

/// Model context and attachments belong to the submitting reverse worker.
fn submitting_worker(session_id: &str, client_env: &str) -> Result<Option<Arc<Client>>> {
    environments::inference_client(session_id, client_env)
}

type ClientPool = tokio::sync::Mutex<HashMap<Option<String>, Arc<Client>>>;
static CLIENTS: std::sync::LazyLock<ClientPool> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(HashMap::new()));
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Observe the live dedicated client in the dispatch pool, without starting a
/// worker or turning an anonymous slot's display label into a machine name.
pub(crate) async fn selected_worker_usage(
    session_id: &str,
    submitting_env: Option<&str>,
) -> (Option<String>, Option<bool>) {
    let client = if sandbox::managed(session_id) {
        sandbox::current(session_id).ok().map(|(client, _)| client)
    } else if dispatch::native(session_id) {
        dispatch::native_client(session_id)
            .ok()
            .map(|(client, _)| client)
    } else if session_id.starts_with(SWARM_CHILD_PREFIX) {
        match swarm_target(session_id) {
            Ok(target) => swarm_worker(&target),
            Err(error) => {
                crate::logging::debug(&format!("Swarm usage unavailable: {error}"));
                None
            }
        }
        .map(|(client, _)| client)
    } else {
        CLIENTS
            .lock()
            .await
            .get(&Some(session_id.to_owned()))
            .filter(|c| c.alive.load(Ordering::Acquire) && !c.frames.is_closed())
            .cloned()
    };
    let Some(client) = client else {
        return (None, None);
    };
    let local = submitting_env
        .filter(|id| !id.is_empty())
        .zip(client.client_env.as_deref().filter(|id| !id.is_empty()))
        .map(|(origin, selected)| origin == selected);
    (client.announced_name.clone(), local)
}

/// Prefer the environment selected when the turn finished, but fall back to
/// the one selected at turn start if the device detached mid-turn. Locality is
/// only borrowed from the start snapshot when it names the same environment.
pub(crate) fn merge_worker_usage(
    started: (Option<String>, Option<bool>),
    finished: (Option<String>, Option<bool>),
) -> (Option<String>, Option<bool>) {
    match finished {
        (None, _) => started,
        (Some(name), None) if started.0.as_deref() == Some(name.as_str()) => {
            (Some(name), started.1)
        }
        other => other,
    }
}

async fn client_for(session_id: &str) -> Result<(Arc<Client>, Option<PathBuf>)> {
    if dispatch::native(session_id) {
        // A known offline slot should return a definite not-run result now.
        // Waiting or switching is a separate, explicit decision by the agent.
        return dispatch::native_client(session_id);
    }
    if sandbox::selected(session_id) {
        return sandbox::current(session_id);
    }
    if session_id.starts_with(SWARM_CHILD_PREFIX) {
        return swarm_client(session_id).await;
    }
    match client_for_once(session_id).await {
        Err(error) if worker_required(session_id) => {
            match wait_for_env(session_id, None, REQUIRED_WORKER_RECONNECT_WAIT).await {
                EnvWaitOutcome::Online(_) => client_for_once(session_id).await,
                EnvWaitOutcome::TimedOut => Err(error.context(
                    "the execution environment for this session is offline, so the call was not run. \
                     Use the `env` tool with action=wait to block until it reconnects.",
                )),
            }
        }
        other => other,
    }
}

async fn client_for_once(session_id: &str) -> Result<(Arc<Client>, Option<PathBuf>)> {
    if dispatch::native(session_id) {
        return dispatch::native_client(session_id);
    }
    if session_id.starts_with(SWARM_CHILD_PREFIX) {
        let target = swarm_target(session_id)?;
        return swarm_worker(&target).context("swarm worker is offline");
    }
    let mut pool = CLIENTS.lock().await;
    let (pool_key, config) = match session_worker_config(session_id) {
        Target::Local => anyhow::bail!("no execution worker is configured for session"),
        Target::Offline => anyhow::bail!(
            "attached execution worker for session `{session_id}` disconnected.{}",
            env_hint(session_id)
        ),
        Target::Pool(key, config) => (Some(key.to_owned()), config),
        Target::Default(config) => (None, config),
        Target::Invalid(error) => return Err(error),
    };
    if let Some(client) = pool.get(&pool_key)
        && client.alive.load(Ordering::Acquire)
        && client.command == config.command
        && !client.frames.is_closed()
    {
        return Ok((Arc::clone(client), config.working_dir));
    }
    let command = config.command;
    if command.trim().is_empty() {
        anyhow::bail!(
            "attached execution worker for session `{session_id}` disconnected.{}",
            env_hint(session_id)
        );
    }
    let mut child = jcode_env::tokio_command("sh")
        .arg("-c")
        .arg(&command)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("could not start execution worker `{command}`"))?;
    let stdin = child.stdin.take().context("worker has no stdin")?;
    let stdout = child.stdout.take().context("worker has no stdout")?;
    let (client, _) = spawn_client_io(stdout, stdin, Some(child), command, None, None);
    pool.insert(pool_key, Arc::clone(&client));
    Ok((client, config.working_dir))
}

/// Run one routed tool call in the execution environment.
pub(crate) async fn execute(name: &str, input: Value, ctx: &ToolContext) -> Result<ToolOutput> {
    if name == "bash" && input.get("run_in_background").and_then(Value::as_bool) == Some(true) {
        return execute_background(input, ctx).await;
    }
    call(name, input, ctx).await
}

/// `bash` with `run_in_background`: the command runs in the foreground of the
/// worker while the runtime's background manager owns the pending call, so
/// `bg`, completion notices and wakeups all work without leaving the runtime.
async fn execute_background(mut input: Value, ctx: &ToolContext) -> Result<ToolOutput> {
    let flag =
        |key: &str, default: bool| input.get(key).and_then(Value::as_bool).unwrap_or(default);
    let wake = flag("wake", false);
    let notify = flag("notify", true) || wake;
    let text = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let display_name =
        crate::util::truncate_str(text("intent").or(text("command")).unwrap_or("bash"), 28)
            .to_string();
    #[cfg(unix)]
    // Dedicated routes are in-memory. Keep those calls in this runtime
    // rather than persisting a worker command or letting a detached job
    // fall back to the shared global worker.
    if super::background_worker::available()
        && matches!(session_worker_config(&ctx.session_id), Target::Default(_))
    {
        if let Some(fields) = input.as_object_mut() {
            fields.insert("run_in_background".into(), Value::Bool(false));
        }
        let info = crate::background::global().reserve_task_info();
        super::background_worker::start(
            &info,
            "bash",
            display_name.clone(),
            &ctx.session_id,
            notify,
            wake,
            &RemoteBashJob::new(input, ctx.into()),
        )
        .await?;
        return Ok(background_output(&info, &display_name, notify, wake));
    }
    if let Some(fields) = input.as_object_mut() {
        fields.insert("run_in_background".into(), Value::Bool(false));
        fields.insert("timeout".into(), BACKGROUND_COMMAND_TIMEOUT_MS.into());
    }
    let handle = if reserved_worker_scope(&ctx.session_id) {
        // Never report a background task, or let it follow a later binding,
        // if there was no worker when the model actually requested Bash.
        let request = submit_call("bash", input, ctx, false).await?;
        let session = ctx.session_id.clone();
        tokio::spawn(async move { receive_call(request, &session).await })
    } else {
        let task_ctx = ctx.clone();
        tokio::spawn(async move { call("bash", input, &task_ctx).await })
    };
    let info = crate::background::global()
        .adopt_with_options(
            "bash",
            Some(display_name.clone()),
            &ctx.session_id,
            notify,
            wake,
            handle,
        )
        .await;
    Ok(background_output(&info, &display_name, notify, wake))
}

fn background_output(
    info: &crate::background::BackgroundTaskInfo,
    display_name: &str,
    notify: bool,
    wake: bool,
) -> ToolOutput {
    let delivery = if wake {
        "The agent will be woken when the task completes."
    } else if notify {
        "You will be notified when the task completes."
    } else {
        "Notifications disabled."
    };
    ToolOutput::new(format!(
        "Command started in background as requested.\n\nTask ID: {}\nName: {}\n\n{}\n\n{}",
        info.task_id,
        display_name,
        delivery,
        super::BACKGROUND_WAIT_GUIDANCE
    ))
    .with_metadata(serde_json::json!({"background": true, "task_id": info.task_id}))
}

async fn call(name: &str, input: Value, ctx: &ToolContext) -> Result<ToolOutput> {
    call_transport(name, input, ctx, false).await
}

#[cfg(unix)]
#[derive(Serialize, Deserialize)]
pub(crate) struct RemoteBashJob {
    params: Value,
    context: super::background_worker::CallContext,
}

#[cfg(unix)]
impl RemoteBashJob {
    pub(crate) fn new(params: Value, context: super::background_worker::CallContext) -> Self {
        Self { params, context }
    }
}

#[cfg(unix)]
impl super::background_worker::DetachedJob for RemoteBashJob {
    const KIND: &'static str = "RemoteBash";

    async fn run(self, output: PathBuf) -> Result<crate::background::TaskResult> {
        use crate::background::TaskResult;
        let result = call_transport("bash", self.params, &self.context.into(), true).await?;
        let code = result
            .metadata
            .as_ref()
            .and_then(|m| m.get("exit_code"))
            .and_then(Value::as_i64)
            .and_then(|value| i32::try_from(value).ok());
        tokio::fs::write(output, result.output).await?;
        Ok(match code {
            Some(code) if code != 0 => {
                TaskResult::failed(Some(code), format!("Command exited with code {code}"))
            }
            _ => TaskResult::completed(code),
        })
    }
}

async fn call_transport(
    name: &str,
    input: Value,
    ctx: &ToolContext,
    supervised_bash: bool,
) -> Result<ToolOutput> {
    let request = submit_call(name, input, ctx, supervised_bash).await?;
    receive_call(request, &ctx.session_id).await
}

async fn submit_call(
    name: &str,
    input: Value,
    ctx: &ToolContext,
    supervised_bash: bool,
) -> Result<transport::Request> {
    let call = |configured_dir: Option<PathBuf>| Frame::Call {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        name: name.into(),
        input,
        session_id: ctx.session_id.clone(),
        message_id: ctx.message_id.clone(),
        tool_call_id: ctx.tool_call_id.clone(),
        working_dir: configured_dir.or_else(|| ctx.working_dir.clone()),
        read_only_checkout: super::session_policy::read_only_checkout(&ctx.session_id),
        supervised_bash,
    };
    let (client, mut request) = if dispatch::native(&ctx.session_id) {
        dispatch::submit_native(&ctx.session_id, call).await?
    } else {
        if sandbox::managed(&ctx.session_id) {
            anyhow::ensure!(ROUTED.contains(&name), "unsupported Cloud workspace tool");
        }
        let (client, configured_dir) = client_for(&ctx.session_id).await?;
        let request = client.submit(call(configured_dir))?;
        (client, request)
    };
    request.activity = client.observe(&ctx.session_id, true);
    Ok(request)
}

async fn receive_call(mut request: transport::Request, session_id: &str) -> Result<ToolOutput> {
    // A submitted call may already have changed the workspace. Neither a
    // disconnect nor a late reply authorizes the next inference to repeat it.
    let frame = request.recv(TOOL_REPLY_TIMEOUT).await.map_err(|err| {
        let hint = if policy::scoped(session_id) {
            " A dispatched tool may have run. Do not replay it.".to_owned()
        } else {
            env_hint(session_id)
        };
        anyhow::Error::new(UnknownToolOutcome::new(format!("{err}.{hint}")))
    })?;
    let Frame::Result {
        output,
        title,
        metadata,
        images,
        error,
        ..
    } = frame
    else {
        return Err(UnknownToolOutcome::new("wrong tool result kind").into());
    };
    if let Some(error) = error {
        return Err(anyhow::Error::msg(error));
    }
    Ok(ToolOutput {
        output,
        title,
        metadata,
        images: images
            .into_iter()
            .map(|image| ToolImage {
                media_type: image.media_type,
                data: image.data,
                label: image.label,
            })
            .collect(),
        structured: None,
    })
}

pub use jcode_tool_types::UnknownToolOutcome;

/// Probe the remote execution environment's OS, arch, hostname, cwd, and git branch.
pub async fn probe_env(session_id: &str, working_dir: Option<PathBuf>) -> Result<WorkerEnvInfo> {
    let (client, configured_dir) = client_for(session_id).await?;
    let mut request = client.submit(Frame::ProbeEnv {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        working_dir: configured_dir.or(working_dir),
        health_only: false,
    })?;
    let Frame::EnvInfo { info, .. } = request.recv(std::time::Duration::from_secs(15)).await?
    else {
        anyhow::bail!("wrong worker environment response");
    };
    Ok(info)
}

/// Keep hooks in the execution environment. Bound both process execution and
/// delivery so an older worker that silently ignores the request cannot hang.
pub async fn run_hook(
    session_id: &str,
    command: &str,
    stdin_json: &str,
    working_dir: Option<PathBuf>,
    timeout_ms: u64,
) -> Result<RemoteHookOutcome> {
    let (client, configured_dir) = client_for(session_id).await?;
    let timeout_ms = timeout_ms.clamp(100, BACKGROUND_COMMAND_TIMEOUT_MS);
    let mut request = client.submit(Frame::RunHook {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        command: command.into(),
        stdin_json: stdin_json.into(),
        working_dir: configured_dir.or(working_dir),
        timeout_ms,
    })?;
    let limit = std::time::Duration::from_millis(timeout_ms + 5_000);
    let Frame::HookResult { outcome, .. } = request
        .recv(limit)
        .await
        .context("remote hook outcome unknown")?
    else {
        anyhow::bail!("wrong worker hook response");
    };
    Ok(outcome)
}

#[path = "remote_exec/worker.rs"]
mod worker;
#[path = "remote_exec/worker_callbacks.rs"]
mod worker_callbacks;
#[cfg(test)]
use worker::*;
pub(crate) use worker::{WorkerLifecycle, connect_worker_to_gateway_controlled};
pub use worker::{
    connect_worker_to_gateway, connect_worker_to_gateway_ready, run_worker, run_worker_stdio,
};

#[cfg(test)]
#[path = "remote_exec/delivery_tests.rs"]
mod delivery_tests;
#[cfg(test)]
#[path = "remote_exec/tests.rs"]
mod tests;

#[cfg(test)]
mod swarm_binding_tests {
    use super::*;

    fn child_id() -> String {
        format!("gateway-swarm:::{}", uuid::Uuid::new_v4())
    }

    async fn attach(
        parent: &str,
        name: &str,
        dir: &str,
    ) -> (tokio::io::DuplexStream, oneshot::Receiver<()>) {
        let (stream, peer) = tokio::io::duplex(256);
        let (reader, writer) = tokio::io::split(stream);
        let disconnected = attach_named_session_worker_stream(
            parent,
            Some(name.into()),
            None,
            reader,
            writer,
            Some(dir.into()),
        )
        .await;
        (peer, disconnected)
    }

    #[tokio::test]
    async fn reserved_children_require_a_live_attached_parent() {
        let parent = "tenant-sw-test::command";
        let child = child_id();
        assert!(routes("bash", &child));
        assert!(has_remote_worker(&child));
        assert!(client_for(&child).await.is_err());
        assert!(bind_swarm_child(parent, &child).is_err());
        register_session_worker(parent, "false", None);
        assert!(bind_swarm_child(parent, &child).is_err());
        let _peer = attach(parent, "device", "/workspace").await;
        for invalid in [parent, "gateway-swarm:::bad", "tenant::gateway-swarm:::bad"] {
            assert!(bind_swarm_child(parent, invalid).is_err());
        }
        let guard = bind_swarm_child(parent, &child).unwrap();
        assert!(bind_swarm_child(parent, &child).is_err());
        assert!(bind_swarm_child(&child, &child_id()).is_err());
        drop(guard);
        assert!(routes("read", &child));
        assert!(client_for(&child).await.is_err());
        assert!(client_for(parent).await.is_ok());
        unregister_session_worker(parent).await;
    }

    #[tokio::test]
    async fn child_follows_only_the_bound_slot_across_reconnect() {
        let parent = "tenant-sw-a::shared";
        let other = "tenant-sw-b::shared";
        let child = child_id();
        let (peer, disconnected) = attach(parent, "device", "/first").await;
        let _other = attach(other, "device", "/other").await;
        let guard = bind_swarm_child(parent, &child).unwrap();
        let (original, _) = client_for(parent).await.unwrap();
        let _second = attach(parent, "second", "/second").await;
        switch_env(parent, "second").await.unwrap();
        let (selected, dir) = client_for(&child).await.unwrap();
        assert!(Arc::ptr_eq(&original, &selected));
        assert_eq!(dir, Some(PathBuf::from("/first")));
        drop(peer);
        let _ = disconnected.await;
        let waiting = client_for(&child);
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        let (replacement, disconnected) = attach(parent, "device", "/new").await;
        let (selected, dir) = tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(dir, Some(PathBuf::from("/new")));
        assert!(!Arc::ptr_eq(&original, &selected));
        assert_eq!(
            selected_worker_usage(&child, None).await.0.as_deref(),
            Some("device")
        );
        drop(replacement);
        let _ = disconnected.await;
        let waiting = client_for(&child);
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        drop(guard);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
                .await
                .unwrap()
                .is_err()
        );
        unregister_session_worker(parent).await;
        unregister_session_worker(other).await;
    }
}
