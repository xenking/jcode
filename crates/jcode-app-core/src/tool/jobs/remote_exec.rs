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

#[path = "remote_exec/hostname.rs"]
mod hostname;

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
    },
    InferEvent {
        id: u64,
        event: Box<crate::message::StreamEvent>,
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
    },
    EnvInfo {
        id: u64,
        info: WorkerEnvInfo,
    },
    RunHook {
        id: u64,
        command: String,
        #[serde(default)]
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
        #[serde(default)]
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

#[path = "remote_exec/environments.rs"]
mod environments;
pub use environments::{
    DEFAULT_ENV_NAME, EnvStatus, EnvWaitOutcome, LOCAL_ENV_NAME,
    attach_named_session_worker_stream, attach_session_worker_stream, list_envs, switch_env,
    unregister_session_worker, wait_for_env,
};
use environments::{env_hint, notify_changed};

#[path = "remote_exec/policy.rs"]
mod policy;
pub(super) use policy::scoped as reserved_worker_scope;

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
    // Reserve the namespace even before binding and after guard teardown.
    session_id.starts_with(SWARM_CHILD_PREFIX)
        || !matches!(session_worker_config(session_id), Target::Local)
}

type Pending = Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<ToolOutput>>>>>;
type PendingEnv = Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<WorkerEnvInfo>>>>>;
type PendingHook = Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<RemoteHookOutcome>>>>>;

#[path = "remote_exec/inference.rs"]
mod inference;
pub(crate) use inference::infer;

struct Client {
    inference: inference::PendingStreams,
    announced_name: Option<String>,
    client_env: Option<String>,
    frames: mpsc::UnboundedSender<Frame>,
    pending: Pending,
    stopped: Arc<AtomicBool>,
    pending_env: PendingEnv,
    pending_hook: PendingHook,
    command: String,
}

type ClientPool = tokio::sync::Mutex<HashMap<Option<String>, Arc<Client>>>;
static CLIENTS: std::sync::LazyLock<ClientPool> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(HashMap::new()));
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn fail_all(pending: &Pending, pending_env: &PendingEnv, pending_hook: &PendingHook, reason: &str) {
    let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
    for (_, tx) in pending.drain() {
        if tx.send(Err(anyhow::anyhow!("{reason}"))).is_err() {
            crate::logging::debug("Execution worker failure receiver already dropped");
        }
    }
    let mut pending_env = pending_env.lock().unwrap_or_else(|e| e.into_inner());
    for (_, tx) in pending_env.drain() {
        if tx.send(Err(anyhow::anyhow!("{reason}"))).is_err() {
            crate::logging::debug("Remote event receiver disconnected before delivery");
        }
    }
    let mut pending_hook = pending_hook.lock().unwrap_or_else(|e| e.into_inner());
    for (_, tx) in pending_hook.drain() {
        if tx.send(Err(anyhow::anyhow!("{reason}"))).is_err() {
            crate::logging::debug("Remote event receiver disconnected before delivery");
        }
    }
}

fn spawn_client_io<R, W>(
    reader: R,
    mut writer: W,
    child: Option<tokio::process::Child>,
    command: String,
    announced_name: Option<String>,
    client_env: Option<String>,
) -> (Arc<Client>, tokio::sync::oneshot::Receiver<()>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let inference = inference::PendingStreams::default();
    let pending: Pending = Arc::default();
    let pending_env: PendingEnv = Arc::default();
    let pending_hook: PendingHook = Arc::default();
    let (frames, mut outgoing) = mpsc::unbounded_channel::<Frame>();

    let stopped = Arc::new(AtomicBool::new(false));
    let writer_stopped = Arc::clone(&stopped);
    let writer_pending = Arc::clone(&pending);
    let writer_env = Arc::clone(&pending_env);
    let writer_hook = Arc::clone(&pending_hook);
    let (reader_done, mut reader_finished) = oneshot::channel::<()>();
    let writer_streams = inference.clone();
    let (writer_done, mut writer_finished) = oneshot::channel::<()>();
    // The writer owns the child. Either failed pipe shuts down both directions.
    tokio::spawn(async move {
        let _child = child;
        let outcome = async {
            while let Some(frame) = outgoing.recv().await {
                let mut line = serde_json::to_string(&frame)?;
                line.push('\n');
                writer.write_all(line.as_bytes()).await?;
                writer.flush().await?;
            }
            Ok(())
        };
        let outcome: Result<()> = tokio::select! {
            _ = &mut reader_finished => Ok(()),
            outcome = outcome => outcome,
        };
        if let Err(error) = outcome {
            crate::logging::warn(&format!("execution worker writer failed: {error:#}"));
        }
        outgoing.close();
        writer_stopped.store(true, Ordering::Release);
        writer_streams.disconnect();
        notify_changed();
        fail_all(
            &writer_pending,
            &writer_env,
            &writer_hook,
            "execution worker writer stopped",
        );
        drop(writer_done);
    });

    let reader_pending = Arc::clone(&pending);
    let reader_stopped = Arc::clone(&stopped);
    let reader_env = Arc::clone(&pending_env);
    let reader_hook = Arc::clone(&pending_hook);
    let (eof, disconnected) = oneshot::channel();
    let streams = inference.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        loop {
            let line = match tokio::select! {
                _ = &mut writer_finished => break,
                line = lines.next_line() => line,
            } {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(error) => {
                    crate::logging::warn(&format!("execution worker reader failed: {error}"));
                    break;
                }
            };
            match serde_json::from_str::<Frame>(&line) {
                Ok(Frame::InferEvent { id, event }) => streams.event(id, *event),
                Ok(Frame::InferEnd { id, error }) => streams.end(id, error),
                Ok(Frame::Result {
                    id,
                    output,
                    title,
                    metadata,
                    images,
                    error,
                }) => {
                    let tx = reader_pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    if let Some(tx) = tx
                        && tx
                            .send(match error {
                                Some(error) => Err(anyhow::anyhow!("{error}")),
                                None => Ok(ToolOutput {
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
                                }),
                            })
                            .is_err()
                    {
                        crate::logging::debug(&format!(
                            "Execution result receiver dropped for call {id}"
                        ));
                    }
                }
                Ok(Frame::EnvInfo { id, info }) => {
                    if let Some(tx) = reader_env
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id)
                        && tx.send(Ok(info)).is_err()
                    {
                        crate::logging::debug("Remote event receiver disconnected before delivery");
                    }
                }
                Ok(Frame::HookResult { id, outcome }) => {
                    if let Some(tx) = reader_hook
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id)
                        && tx.send(Ok(outcome)).is_err()
                    {
                        crate::logging::debug("Remote event receiver disconnected before delivery");
                    }
                }
                Ok(Frame::OutputChunk { id, stream, data }) => {
                    crate::logging::debug(&format!(
                        "Execution worker chunk call={id} stream={stream} bytes={}",
                        data.len()
                    ));
                }
                Ok(_) => {
                    crate::logging::warn("execution worker sent an unexpected frame");
                    break;
                }
                Err(error) => {
                    crate::logging::warn(&format!("execution worker sent invalid JSON: {error}"));
                    break;
                }
            }
        }
        reader_stopped.store(true, Ordering::Release);
        streams.disconnect();
        notify_changed();
        fail_all(
            &reader_pending,
            &reader_env,
            &reader_hook,
            "execution worker disconnected",
        );
        drop(reader_done);
        drop(eof);
    });

    (
        Arc::new(Client {
            inference,
            announced_name,
            client_env,
            frames,
            pending,
            stopped,
            command,
            pending_env,
            pending_hook,
        }),
        disconnected,
    )
}

/// Observe the live dedicated client in the dispatch pool, without starting a
/// worker or turning an anonymous slot's display label into a machine name.
pub(crate) async fn selected_worker_usage(
    session_id: &str,
    submitting_env: Option<&str>,
) -> (Option<String>, Option<bool>) {
    let client = if session_id.starts_with(SWARM_CHILD_PREFIX) {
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
            .filter(|c| !c.stopped.load(Ordering::Acquire) && !c.frames.is_closed())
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
    if session_id.starts_with(SWARM_CHILD_PREFIX) {
        return swarm_client(session_id).await;
    }
    match client_for_once(session_id).await {
        Err(error) if worker_required(session_id) => {
            // The device is offline. Wait (no tokens) for it to reattach,
            // then retry once; never run on the runtime host instead.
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
        && !client.stopped.load(Ordering::Acquire)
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

/// Tells the worker to stop a call whose runtime future was dropped, for
/// example when the user interrupts a turn.
struct CancelOnDrop {
    client: Arc<Client>,
    id: u64,
    armed: bool,
}
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.client
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.id);
            if self
                .client
                .frames
                .send(Frame::Cancel { id: self.id })
                .is_err()
            {
                crate::logging::debug(&format!(
                    "Execution worker disconnected before cancel {}",
                    self.id
                ));
            }
        }
    }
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
    let task_ctx = ctx.clone();
    let handle = tokio::spawn(async move { call("bash", input, &task_ctx).await });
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
    let (client, configured_dir) = client_for(&ctx.session_id).await?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    client
        .pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, tx);
    let mut guard = CancelOnDrop {
        client: Arc::clone(&client),
        id,
        armed: true,
    };
    let working_dir = configured_dir.or_else(|| ctx.working_dir.clone());
    client
        .frames
        .send(Frame::Call {
            id,
            name: name.into(),
            input,
            session_id: ctx.session_id.clone(),
            message_id: ctx.message_id.clone(),
            tool_call_id: ctx.tool_call_id.clone(),
            working_dir,
            read_only_checkout: super::session_policy::read_only_checkout(&ctx.session_id),
            supervised_bash,
        })
        .map_err(|_| {
            anyhow::anyhow!(
                "execution worker disconnected.{}",
                env_hint(&ctx.session_id)
            )
        })?;
    let result = rx.await.map_err(|_| {
        anyhow::anyhow!(
            "execution worker disconnected.{}",
            env_hint(&ctx.session_id)
        )
    })?;
    guard.armed = false;
    result.map_err(|e| {
        let text = e.to_string();
        if text.contains("execution worker disconnected") {
            anyhow::anyhow!("{text}.{}", env_hint(&ctx.session_id))
        } else {
            e
        }
    })
}

/// Probe the remote execution environment's OS, arch, hostname, cwd, and git branch.
pub async fn probe_env(session_id: &str, working_dir: Option<PathBuf>) -> Result<WorkerEnvInfo> {
    let (client, configured_dir) = client_for(session_id).await?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    client
        .pending_env
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, tx);
    client
        .frames
        .send(Frame::ProbeEnv {
            id,
            working_dir: configured_dir.or(working_dir),
        })
        .map_err(|_| anyhow::anyhow!("execution worker disconnected"))?;
    rx.await
        .map_err(|_| anyhow::anyhow!("execution worker disconnected"))?
}

/// Run a shell hook command inside the session's remote execution environment
/// so untrusted hook scripts never execute in a shared multi-tenant runtime.
pub async fn run_hook(
    session_id: &str,
    command: &str,
    stdin_json: &str,
    working_dir: Option<PathBuf>,
    timeout_ms: u64,
) -> Result<RemoteHookOutcome> {
    let (client, configured_dir) = client_for(session_id).await?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    client
        .pending_hook
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, tx);
    client
        .frames
        .send(Frame::RunHook {
            id,
            command: command.into(),
            stdin_json: stdin_json.into(),
            working_dir: configured_dir.or(working_dir),
            timeout_ms,
        })
        .map_err(|_| anyhow::anyhow!("execution worker disconnected"))?;
    rx.await
        .map_err(|_| anyhow::anyhow!("execution worker disconnected"))?
}

#[path = "remote_exec/worker.rs"]
mod worker;
pub use worker::{
    connect_worker_to_gateway, connect_worker_to_gateway_ready, run_worker, run_worker_stdio,
};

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
