//! MCP Client - handles communication with a single MCP server

use super::protocol::*;
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{Mutex, mpsc, oneshot};

#[cfg(unix)]
mod shared_stdio;

/// Shared communication handle for an MCP server.
/// Multiple sessions can hold clones of this and send concurrent requests.
/// Request/response correlation by ID ensures no interference.
#[derive(Clone)]
pub struct McpHandle {
    pub(crate) name: String,
    request_id: Arc<AtomicU64>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<JsonRpcResponse>>>>,
    /// Set by the reader on stdout EOF: no reply can arrive, so requests fail fast.
    closed: Arc<AtomicBool>,
    writer_tx: mpsc::Sender<String>,
    server_info: Arc<std::sync::RwLock<Option<ServerInfo>>>,
    capabilities: Arc<std::sync::RwLock<ServerCapabilities>>,
    tools: Arc<std::sync::RwLock<Vec<McpToolDef>>>,
    /// Reply timeout applied to every request on this server.
    request_timeout: std::time::Duration,
}

/// Removes waiters on timeout, send failure and cancellation of the caller.
struct PendingRequest {
    id: u64,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<JsonRpcResponse>>>>,
}

impl Drop for PendingRequest {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.pending.try_lock() {
            pending.remove(&self.id);
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let pending = Arc::clone(&self.pending);
            let id = self.id;
            runtime.spawn(async move {
                pending.lock().await.remove(&id);
            });
        }
    }
}

/// Default reply timeout when a server config does not set `timeout_secs`.
pub const DEFAULT_MCP_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// A separate budget for the complete remote connection, including OAuth refresh.
const REMOTE_MCP_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Cap on the stateless-era probe so a silent legacy server leaves time for
/// the `initialize` fallback inside the handshake budget.
const DISCOVER_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Resolve the per-request reply timeout for a server config.
pub fn request_timeout_for(config: &McpServerConfig) -> std::time::Duration {
    config
        .timeout_secs
        .filter(|secs| *secs > 0)
        .map(std::time::Duration::from_secs)
        .unwrap_or(DEFAULT_MCP_REQUEST_TIMEOUT)
}

impl McpHandle {
    /// Send a request and wait for response
    pub async fn request(&self, method: &str, params: Option<Value>) -> Result<JsonRpcResponse> {
        let id = self.request_id.fetch_add(1, Ordering::SeqCst);
        let request = JsonRpcRequest::new(id, method, params);

        let msg = serde_json::to_string(&request)? + "\n";
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().await;
            if self.closed.load(Ordering::SeqCst) {
                anyhow::bail!("MCP server '{}' exited (connection closed)", self.name);
            }
            pending.insert(id, tx);
        }
        let _cleanup = PendingRequest {
            id,
            pending: Arc::clone(&self.pending),
        };
        // Include channel backpressure in the deadline, not just the reply.
        let response = tokio::time::timeout(self.request_timeout, async {
            self.writer_tx.send(msg).await.context("Failed to send request")?;
            rx.await.with_context(|| format!("MCP server '{}' exited (connection closed)", self.name))
        })
        .await
        .with_context(|| format!(
            "Request timeout after {}s (raise `timeout_secs` for MCP server '{}' if its tools legitimately run longer)",
            self.request_timeout.as_secs(), self.name
        ))??;

        if let Some(err) = &response.error {
            anyhow::bail!("MCP error {}: {}", err.code, err.message);
        }

        Ok(response)
    }

    /// Call a tool
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<ToolCallResult> {
        let mut arguments = if arguments.is_null() {
            Value::Object(serde_json::Map::new())
        } else {
            arguments
        };
        // `intent` is a jcode display note unless declared by the MCP tool.
        // Use the live schema, which is available even on connect-on-first-call.
        if let Some(object) = arguments.as_object_mut()
            && object.contains_key("intent")
        {
            let tools = self.tools.read().unwrap_or_else(|error| error.into_inner());
            let declares_intent = tools
                .iter()
                .find(|tool| tool.name == name)
                .and_then(|tool| tool.input_schema.get("properties"))
                .and_then(Value::as_object)
                .is_some_and(|properties| properties.contains_key("intent"));
            if !declares_intent {
                object.remove("intent");
            }
        }
        let params = ToolCallParams {
            name: name.to_string(),
            arguments,
        };

        let response = self
            .request("tools/call", Some(serde_json::to_value(params)?))
            .await?;

        let result = response.result.context("No result from tool call")?;
        let tool_result: ToolCallResult = serde_json::from_value(result)?;

        Ok(tool_result)
    }

    /// Whether the transport can no longer deliver replies. Closed handles
    /// must be replaced by a fresh connection, never used to replay a call.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.writer_tx.is_closed()
    }

    /// Get the server name
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Get server info
    pub fn server_info(&self) -> Option<ServerInfo> {
        self.server_info
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Get available tools
    pub fn tools(&self) -> Vec<McpToolDef> {
        self.tools
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Refresh the list of available tools
    pub async fn refresh_tools(&self) -> Result<()> {
        let response = self.request("tools/list", None).await?;

        if let Some(result) = response.result {
            let tools_result: ToolsListResult = serde_json::from_value(result)?;
            *self
                .tools
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = tools_result.tools;
        }

        Ok(())
    }
}

/// MCP Client - owns the child process and provides shared handles.
/// Only one McpClient exists per MCP server process, but many McpHandle
/// clones can be distributed to different sessions.
pub struct McpClient {
    handle: McpHandle,
    backend: Backend,
    #[cfg(unix)]
    relay: Option<shared_stdio::Relay>,
}

/// What actually carries the JSON-RPC messages for a client.
enum Backend {
    /// Local child process speaking newline-delimited JSON over stdio.
    Stdio(Child),
    /// Attached to an already initialized stdio child in a compatible daemon.
    #[cfg(unix)]
    Peer(tokio::task::AbortHandle),
    /// Remote server over Streamable HTTP or legacy SSE.
    Remote(super::remote::RemoteConnection),
}

struct EnvRedaction(Vec<String>);

impl EnvRedaction {
    fn new(values: impl Iterator<Item = String>) -> Self {
        let mut values: Vec<_> = values.filter(|value| !value.is_empty()).collect();
        values.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
        values.dedup();
        Self(values)
    }

    fn response(&self, response: &mut JsonRpcResponse) {
        if self.0.is_empty() {
            return;
        }
        if let Some(value) = &mut response.result {
            self.value(value);
        }
        if let Some(error) = &mut response.error {
            self.text(&mut error.message);
            if let Some(data) = &mut error.data {
                self.value(data);
            }
        }
    }

    fn value(&self, value: &mut Value) {
        match value {
            Value::String(value) => self.text(value),
            Value::Array(values) => values.iter_mut().for_each(|value| self.value(value)),
            Value::Object(fields) => {
                if fields
                    .keys()
                    .any(|key| self.0.iter().any(|secret| key.contains(secret)))
                {
                    *fields = std::mem::take(fields)
                        .into_iter()
                        .map(|(mut key, value)| {
                            self.text(&mut key);
                            (key, value)
                        })
                        .collect();
                }
                fields.values_mut().for_each(|value| self.value(value));
            }
            _ => {}
        }
    }

    fn text(&self, text: &mut String) {
        for secret in &self.0 {
            if text.contains(secret) {
                *text = text.replace(secret, "[redacted]");
            }
        }
    }
}

impl McpClient {
    /// Connect to an MCP server, inheriting the current process working directory
    pub async fn connect(name: String, config: &McpServerConfig) -> Result<Self> {
        Self::connect_in_dir(name, config, None).await
    }

    /// Connect to an MCP server, optionally running it in `working_dir`.
    ///
    /// The working directory is only applied when it exists; otherwise the
    /// subprocess falls back to inheriting the current process cwd (issue #557).
    pub async fn connect_in_dir(
        name: String,
        config: &McpServerConfig,
        working_dir: Option<&std::path::Path>,
    ) -> Result<Self> {
        Self::connect_inner(name, config, working_dir, false, false).await
    }

    pub(super) async fn connect_for_attachment(
        name: String,
        config: &McpServerConfig,
        working_dir: &std::path::Path,
    ) -> Result<Self> {
        Self::connect_inner(name, config, Some(working_dir), true, false).await
    }

    pub(super) async fn connect_pooled(name: String, config: &McpServerConfig) -> Result<Self> {
        Self::connect_inner(
            name,
            config,
            None,
            false,
            config.shared && config.is_stdio(),
        )
        .await
    }

    async fn connect_inner(
        name: String,
        config: &McpServerConfig,
        working_dir: Option<&std::path::Path>,
        attachment: bool,
        #[cfg_attr(not(unix), allow(unused_variables))] pooled: bool,
    ) -> Result<Self> {
        if let Some(transport) = config.remote_transport() {
            return Self::connect_remote(name, config, transport, !attachment).await;
        }
        let working_dir = working_dir.filter(|dir| dir.is_dir());
        if attachment {
            anyhow::ensure!(
                working_dir.is_some(),
                "Session MCP working directory does not exist"
            );
        } else {
            crate::logging::info(&format!(
                "MCP: Connecting to '{}' ({} {:?}) cwd={:?}",
                name, config.command, config.args, working_dir
            ));
        }

        // Credentials must be opted into an MCP server explicitly through its
        // config. The long-lived jcode daemon contains provider credentials in
        // its process environment, and blindly inheriting them exposes those
        // credentials to every configured MCP executable (issue #771).
        let inherited: HashMap<String, String> = jcode_env::vars().collect();
        let mut env = mcp_child_env(inherited, &config.env);
        let interactive = INTERACTIVE_CONNECT.try_with(|v| *v).unwrap_or(false);
        if !interactive {
            suppress_browser_launch(&mut env, &config.env);
        }

        // An MCP child shared between terminals must not inherit a particular
        // terminal's private routing. An explicitly configured value still wins.
        #[cfg(unix)]
        let listener = if pooled && !interactive {
            shared_stdio::remove_private_routing(&mut env, &config.env);
            match shared_stdio::elect(&name, config, &env).await {
                Ok(shared_stdio::Endpoint::Peer(stream)) => {
                    return Self::attach_peer(name, config, stream).await;
                }
                Ok(shared_stdio::Endpoint::Owner(listener)) => Some(listener),
                Err(error) => {
                    crate::logging::debug(&format!("MCP: using daemon-local stdio: {error}"));
                    None
                }
            }
        } else {
            None
        };

        let mut command = jcode_env::tokio_command(&config.command);
        command
            .args(&config.args)
            .env_clear()
            .envs(&env)
            .env(crate::inherited_children::MCP_CHILD_MARKER_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if attachment {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .kill_on_drop(true);
        // Own process group so shutdown also stops `npx` wrapper descendants
        // (node), which otherwise outlive the wrapper and keep running.
        #[cfg(unix)]
        command.process_group(0);
        if let Some(dir) = working_dir {
            command.current_dir(dir);
        }
        let mut child = command
            .spawn()
            .with_context(|| format!("Failed to spawn MCP server: {}", config.command))?;

        let stdin = child.stdin.take().context("No stdin")?;
        let stdout = child.stdout.take().context("No stdout")?;
        if let Some(stderr) = child.stderr.take() {
            let server_name = name.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) => break,
                        Ok(_) => {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() {
                                crate::logging::warn(&format!(
                                    "MCP [{}] stderr: {}",
                                    server_name, trimmed
                                ));
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
        }

        let (handle, reader, _) = Self::stream_handle(&name, config, stdin, stdout, attachment);
        let mut client = Self {
            handle,
            backend: Backend::Stdio(child),
            #[cfg(unix)]
            relay: None,
        };
        client
            .initialize()
            .await
            .with_context(|| format!("MCP server '{}' failed to initialize", name))?;
        client
            .handle
            .refresh_tools()
            .await
            .with_context(|| format!("MCP server '{}' failed to list tools", name))?;
        #[cfg(unix)]
        if let Some(listener) = listener {
            client.relay = Some(listener.serve(client.handle(), reader));
        }
        #[cfg(not(unix))]
        drop(reader);
        crate::logging::info(&format!(
            "MCP: Connected to '{}' with {} tools",
            name,
            client.handle.tools().len()
        ));
        Ok(client)
    }

    fn stream_handle(
        name: &str,
        config: &McpServerConfig,
        mut stdin: impl tokio::io::AsyncWrite + Unpin + Send + 'static,
        stdout: impl tokio::io::AsyncRead + Unpin + Send + 'static,
        attachment: bool,
    ) -> (
        McpHandle,
        tokio::task::JoinHandle<()>,
        tokio::task::AbortHandle,
    ) {
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<JsonRpcResponse>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (writer_tx, mut writer_rx) = mpsc::channel::<String>(32);

        // Spawn writer task
        let writer = tokio::spawn(async move {
            while let Some(msg) = writer_rx.recv().await {
                if stdin.write_all(msg.as_bytes()).await.is_err() {
                    break;
                }
                if stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        // Spawn reader task
        let pending_clone = Arc::clone(&pending);
        let closed = Arc::new(AtomicBool::new(false));
        let closed_clone = Arc::clone(&closed);
        let reader_name = name.to_owned();
        let redact = attachment.then(|| EnvRedaction::new(config.env.values().cloned()));
        let mut reader = BufReader::new(stdout);
        let reader = tokio::spawn(async move {
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) => {
                        crate::logging::debug(&format!("MCP [{}]: stdout EOF", reader_name));
                        break;
                    }
                    Ok(_) => {
                        if let Ok(mut response) = serde_json::from_str::<JsonRpcResponse>(&line) {
                            if let Some(redact) = &redact {
                                redact.response(&mut response);
                            }
                            if let Some(id) = response.id {
                                let mut pending = pending_clone.lock().await;
                                if let Some(tx) = pending.remove(&id) {
                                    let _ = tx.send(response);
                                }
                            }
                        } else if !attachment {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() {
                                crate::logging::debug(&format!(
                                    "MCP [{}] non-JSON output: {}",
                                    reader_name, trimmed
                                ));
                            }
                        }
                    }
                    Err(e) => {
                        crate::logging::warn(&format!("MCP [{}] read error: {}", reader_name, e));
                        break;
                    }
                }
            }
            // Server can never reply now: drop in-flight senders, fail later requests fast.
            let mut pending = pending_clone.lock().await;
            closed_clone.store(true, Ordering::SeqCst);
            pending.clear();
        });

        (
            Self::new_handle(name, config, pending, closed, writer_tx),
            reader,
            writer.abort_handle(),
        )
    }

    fn new_handle(
        name: &str,
        config: &McpServerConfig,
        pending: Arc<Mutex<HashMap<u64, oneshot::Sender<JsonRpcResponse>>>>,
        closed: Arc<AtomicBool>,
        writer_tx: mpsc::Sender<String>,
    ) -> McpHandle {
        McpHandle {
            name: name.to_string(),
            request_id: Arc::new(AtomicU64::new(1)),
            pending,
            closed,
            writer_tx,
            server_info: Arc::new(std::sync::RwLock::new(None)),
            capabilities: Arc::new(std::sync::RwLock::new(ServerCapabilities::default())),
            tools: Arc::new(std::sync::RwLock::new(Vec::new())),
            request_timeout: request_timeout_for(config),
        }
    }

    /// Bound discovery, authentication refresh, initialization, fallback and
    /// tool listing together. `timeout_secs` can extend legitimate tool calls,
    /// but must not turn connecting to a remote server into an indefinite wait.
    async fn connect_remote(
        name: String,
        config: &McpServerConfig,
        transport: RemoteTransport,
        use_saved_oauth: bool,
    ) -> Result<Self> {
        tokio::time::timeout(
            REMOTE_MCP_HANDSHAKE_TIMEOUT,
            Self::connect_remote_handshake(&name, config, transport, use_saved_oauth),
        )
        .await
        .with_context(|| format!("MCP server '{name}' connection timed out after 30s"))?
    }

    /// Connect to a remote (Streamable HTTP or legacy SSE) MCP server. A
    /// Streamable HTTP endpoint that rejects `initialize` with 400/404/405 is
    /// retried once as legacy SSE, mirroring the spec's backwards-compat rule.
    async fn connect_remote_handshake(
        name: &str,
        config: &McpServerConfig,
        transport: RemoteTransport,
        use_saved_oauth: bool,
    ) -> Result<Self> {
        crate::logging::info(&format!(
            "MCP: Connecting to '{}' ({})",
            name,
            config.display_target()
        ));
        match Self::connect_remote_once(name, config, transport, use_saved_oauth).await {
            Ok(client) => Ok(client),
            Err((err, wants_sse)) if wants_sse && transport == RemoteTransport::StreamableHttp => {
                crate::logging::info(&format!(
                    "MCP: '{}' rejected Streamable HTTP ({:#}); retrying as legacy SSE",
                    name, err
                ));
                Self::connect_remote_once(name, config, RemoteTransport::LegacySse, use_saved_oauth)
                    .await
                    .map_err(|(sse_err, _)| {
                        sse_err.context(format!(
                            "MCP server '{name}' failed over both Streamable HTTP ({err:#}) and SSE"
                        ))
                    })
            }
            Err((err, _)) => Err(err),
        }
    }

    async fn connect_remote_once(
        name: &str,
        config: &McpServerConfig,
        transport: RemoteTransport,
        use_saved_oauth: bool,
    ) -> std::result::Result<Self, (anyhow::Error, bool)> {
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<JsonRpcResponse>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let (writer_tx, writer_rx) = mpsc::channel::<String>(32);
        let connection = super::remote::start(
            name,
            config,
            transport,
            writer_rx,
            Arc::clone(&pending),
            Arc::clone(&closed),
            use_saved_oauth,
        )
        .await
        .map_err(|err| (err, false))?;

        let handle = Self::new_handle(name, config, pending, closed, writer_tx);
        let mut client = Self {
            handle,
            backend: Backend::Remote(connection),
            #[cfg(unix)]
            relay: None,
        };

        if let Err(err) = client.initialize().await {
            let wants_sse = matches!(&client.backend, Backend::Remote(c) if c.wants_sse_fallback());
            return Err((
                err.context(format!("MCP server '{name}' failed to initialize")),
                wants_sse,
            ));
        }
        client
            .handle
            .refresh_tools()
            .await
            .with_context(|| format!("MCP server '{name}' failed to list tools"))
            .map_err(|err| (err, false))?;

        crate::logging::info(&format!(
            "MCP: Connected to '{}' with {} tools",
            name,
            client.handle.tools().len()
        ));
        Ok(client)
    }

    /// Get a shareable handle to this client
    pub fn handle(&self) -> McpHandle {
        self.handle.clone()
    }

    /// Try the stateless 2026-07-28 era via `server/discover`. Returns true
    /// when the server speaks it; on any failure the connection is reset to
    /// the initialize-based era so the caller can fall back.
    async fn try_discover(&mut self) -> bool {
        let Backend::Remote(connection) = &self.backend else {
            return false;
        };
        connection.set_protocol_version(STATELESS_PROTOCOL_VERSION);
        connection.set_stateless(true);
        let discovered = async {
            let response = tokio::time::timeout(
                DISCOVER_PROBE_TIMEOUT,
                self.handle.request("server/discover", None),
            )
            .await
            .context("server/discover timed out")??;
            let result = response.result.context("server/discover has no result")?;
            let discover: DiscoverResult = serde_json::from_value(result)?;
            anyhow::ensure!(
                discover
                    .supported_versions
                    .iter()
                    .any(|v| v == STATELESS_PROTOCOL_VERSION),
                "server does not support {STATELESS_PROTOCOL_VERSION}"
            );
            Ok::<_, anyhow::Error>(discover)
        }
        .await;
        match discovered {
            Ok(discover) => {
                *self
                    .handle
                    .server_info
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = discover.server_info();
                *self
                    .handle
                    .capabilities
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = discover.capabilities;
                true
            }
            Err(err) => {
                crate::logging::debug(&format!(
                    "MCP [{}]: server/discover failed ({err:#}); using initialize",
                    self.handle.name
                ));
                if let Backend::Remote(connection) = &self.backend {
                    connection.set_stateless(false);
                }
                false
            }
        }
    }

    /// Initialize the MCP connection
    async fn initialize(&mut self) -> Result<()> {
        if matches!(&self.backend, Backend::Remote(c) if !c.is_legacy())
            && self.try_discover().await
        {
            return Ok(());
        }
        // Remote servers get the newest initialize-based revision we speak;
        // older servers answer with the version they support, which is fine
        // because jcode only uses methods common to every revision.
        let protocol_version = match &self.backend {
            Backend::Stdio(_) => "2024-11-05",
            #[cfg(unix)]
            Backend::Peer(_) => anyhow::bail!("Shared MCP transport is already initialized"),
            Backend::Remote(connection) if connection.is_legacy() => "2024-11-05",
            Backend::Remote(_) => "2025-06-18",
        };
        // Streamable HTTP (2025-06-18+) requires MCP-Protocol-Version on every
        // POST, including initialize; send the version we request.
        if let Backend::Remote(connection) = &self.backend
            && !connection.is_legacy()
        {
            connection.set_protocol_version(protocol_version);
        }
        let params = InitializeParams {
            protocol_version: protocol_version.to_string(),
            capabilities: ClientCapabilities::default(),
            client_info: ClientInfo {
                name: "jcode".to_string(),
                version: jcode_build_meta::pkg_version().to_string(),
            },
        };

        let response = self
            .handle
            .request("initialize", Some(serde_json::to_value(params)?))
            .await?;

        {
            let result = response
                .result
                .context("MCP initialize response has no result")?;
            let init_result: InitializeResult = serde_json::from_value(result)?;
            if let Backend::Remote(connection) = &self.backend {
                if !matches!(
                    init_result.protocol_version.as_str(),
                    "2024-11-05" | "2025-03-26" | "2025-06-18"
                ) {
                    anyhow::bail!(
                        "MCP server negotiated unsupported protocol version: {}",
                        init_result.protocol_version
                    );
                }
                connection.set_protocol_version(&init_result.protocol_version);
            }
            *self
                .handle
                .server_info
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = init_result.server_info;
            *self
                .handle
                .capabilities
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = init_result.capabilities;
        }

        // Send initialized notification
        let notif = JsonRpcNotification::new("notifications/initialized", None);
        let msg = serde_json::to_string(&notif)? + "\n";
        self.handle.writer_tx.send(msg).await?;

        Ok(())
    }

    /// Check if server is still running
    pub fn is_running(&mut self) -> bool {
        match &mut self.backend {
            Backend::Stdio(child) => matches!(child.try_wait(), Ok(None)),
            #[cfg(unix)]
            Backend::Peer(_) => !self.handle.is_closed(),
            Backend::Remote(connection) => connection.is_running(),
        }
    }

    /// Whether this client talks to a remote server.
    pub fn is_remote(&self) -> bool {
        matches!(self.backend, Backend::Remote(_))
    }

    /// Shutdown the server
    pub async fn shutdown(&mut self) {
        #[cfg(unix)]
        self.relay.take();
        match &mut self.backend {
            #[cfg(unix)]
            Backend::Peer(writer) => writer.abort(),
            Backend::Stdio(child) => {
                let _ = self
                    .handle
                    .writer_tx
                    .send("{\"jsonrpc\":\"2.0\",\"method\":\"shutdown\"}\n".to_string())
                    .await;

                tokio::time::sleep(std::time::Duration::from_millis(100)).await;

                kill_process_group(child);
                let _ = child.kill().await;
            }
            Backend::Remote(connection) => connection.shutdown().await,
        }
    }

    // === Legacy compatibility methods that delegate to handle ===

    pub fn name(&self) -> &str {
        &self.handle.name
    }

    pub fn server_info(&self) -> Option<ServerInfo> {
        self.handle.server_info()
    }

    pub fn tools(&self) -> Vec<McpToolDef> {
        self.handle.tools()
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<ToolCallResult> {
        self.handle.call_tool(name, arguments).await
    }

    pub async fn refresh_tools(&self) -> Result<()> {
        self.handle.refresh_tools().await
    }
}

tokio::task_local! {
    /// Set while a user explicitly asked to connect a server. Background
    /// auto-connects (daemon startup, session start) leave it unset.
    static INTERACTIVE_CONNECT: bool;
}

/// Run `fut` as a user-initiated connect, allowing MCP children (for example
/// `mcp-remote`) to open an OAuth browser window.
pub async fn interactive_connect<F: std::future::Future>(fut: F) -> F::Output {
    INTERACTIVE_CONNECT.scope(true, fut).await
}

/// Background auto-connects must never pop browser windows. `mcp-remote` and
/// similar wrappers open an OAuth page whenever tokens are missing, which made
/// every reboot spawn a pile of sign-in tabs. Hide the graphical session and
/// point `BROWSER` at a no-op so openers fail and the server reports an auth
/// error instead. Explicitly configured env values are respected.
fn suppress_browser_launch(env: &mut HashMap<String, String>, explicit: &HashMap<String, String>) {
    for key in ["DISPLAY", "WAYLAND_DISPLAY"] {
        if !explicit.contains_key(key) {
            env.remove(key);
        }
    }
    if !explicit.contains_key("BROWSER") {
        env.insert("BROWSER".to_string(), "true".to_string());
    }
}

/// Secrets that an MCP child must not receive merely because jcode has them.
///
/// This intentionally applies only to inherited values. A server can still be
/// given any of these names through `McpServerConfig::env`.
fn is_sensitive_inherited_env_key(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    key.ends_with("_API_KEY")
        || key.ends_with("_ACCESS_TOKEN")
        || key.ends_with("_AUTH_TOKEN")
        || matches!(
            key.as_str(),
            "AWS_ACCESS_KEY_ID"
                | "AWS_SECRET_ACCESS_KEY"
                | "AWS_SESSION_TOKEN"
                | "AZURE_CLIENT_SECRET"
                | "JCODE_SERVERLESS_GRANT"
                | "JCODE_SERVERLESS_VAULT_KEYS"
                | "GOOGLE_APPLICATION_CREDENTIALS"
        )
}

fn mcp_child_env(
    mut inherited: HashMap<String, String>,
    explicit: &HashMap<String, String>,
) -> HashMap<String, String> {
    inherited.retain(|key, _| !is_sensitive_inherited_env_key(key));
    inherited.extend(explicit.clone());
    inherited
}

impl Drop for McpClient {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Backend::Peer(writer) = &self.backend {
            writer.abort();
        }
        if let Backend::Stdio(child) = &mut self.backend {
            kill_process_group(child);
            if let Err(error) = child.start_kill() {
                crate::logging::info(&format!("MCP child cleanup failed: {error}"));
            }
        }
    }
}

fn kill_process_group(child: &Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: the child leads its own process group (process_group(0)).
        if let Err(error) = jcode_sys::kill(-(pid as i32), libc::SIGKILL)
            && error.raw_os_error() != Some(libc::ESRCH)
        {
            crate::logging::warn(&format!("Cannot terminate MCP process group: {error}"));
        }
    }
    #[cfg(not(unix))]
    let _ = child;
}

#[cfg(all(test, unix))]
mod tests {
    use super::{McpClient, is_sensitive_inherited_env_key, mcp_child_env};
    use crate::mcp::protocol::McpServerConfig;
    use std::collections::HashMap;

    #[test]
    fn background_connect_env_cannot_open_browser() {
        let mut env: HashMap<String, String> = [
            ("DISPLAY", ":0"),
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("PATH", "/usr/bin"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        super::suppress_browser_launch(&mut env, &HashMap::new());
        assert!(!env.contains_key("DISPLAY"));
        assert!(!env.contains_key("WAYLAND_DISPLAY"));
        assert_eq!(env.get("BROWSER").map(String::as_str), Some("true"));
        assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin"));

        let explicit: HashMap<String, String> = [("DISPLAY".to_string(), ":1".to_string())]
            .into_iter()
            .collect();
        let mut env = explicit.clone();
        super::suppress_browser_launch(&mut env, &explicit);
        assert_eq!(env.get("DISPLAY").map(String::as_str), Some(":1"));
    }

    #[test]
    fn inherited_mcp_env_scrubs_provider_credentials() {
        for key in [
            "ANTHROPIC_API_KEY",
            "openai_api_key",
            "CURSOR_ACCESS_TOKEN",
            "JCODE_SERVERLESS_GRANT",
            "JCODE_SERVERLESS_VAULT_KEYS",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "GOOGLE_APPLICATION_CREDENTIALS",
        ] {
            assert!(is_sensitive_inherited_env_key(key), "must scrub {key}");
        }
        for key in ["PATH", "HOME", "RUST_LOG", "JCODE_OPENROUTER_API_KEY_NAME"] {
            assert!(!is_sensitive_inherited_env_key(key), "must preserve {key}");
        }
    }

    #[test]
    fn explicit_mcp_env_can_opt_a_credential_back_in() {
        let inherited = HashMap::from([
            ("PATH".to_string(), "/bin".to_string()),
            ("ANTHROPIC_API_KEY".to_string(), "daemon-secret".to_string()),
        ]);
        let explicit = HashMap::from([(
            "ANTHROPIC_API_KEY".to_string(),
            "server-specific-secret".to_string(),
        )]);

        let env = mcp_child_env(inherited, &explicit);
        assert_eq!(env.get("PATH").map(String::as_str), Some("/bin"));
        assert_eq!(
            env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("server-specific-secret")
        );
    }

    #[tokio::test]
    async fn connect_applies_filtered_environment_to_child() {
        const PROBE: &str = "JCODE_TEST_MCP_CHILD_ENV_PROBE";
        if jcode_env::var_os(PROBE).is_none() {
            // Re-run this exact test in a process whose inherited environment
            // contains only synthetic values. Never mutate the test runner's env.
            let home = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    concat!(
                        module_path!(),
                        "::connect_applies_filtered_environment_to_child"
                    )
                    .split_once("::")
                    .unwrap()
                    .1,
                ])
                .env_clear()
                .env(PROBE, "1")
                .env("JCODE_HOME", home.path())
                .env("JCODE_TEST_SESSION", "1")
                .env("OPENAI_API_KEY", "unconfigured-fixture")
                .env("ANTHROPIC_API_KEY", "inherited-fixture")
                .env("MCP_TEST_PLAIN_VALUE", "preserved")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(stdout.contains("running 1 test"), "{stdout}");
            assert!(output.status.success(), "{stdout}");
            return;
        }

        let script = r#"
while IFS= read -r line; do
    case "$line" in
        *'"initialize"'*)
            state="${OPENAI_API_KEY+present}:${ANTHROPIC_API_KEY-absent}:${MCP_TEST_PLAIN_VALUE-absent}"
            printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"%s","version":"1"}}}\n' "$state"
            ;;
        *'"tools/list"'*) printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}\n';;
    esac
done
"#;
        let config = McpServerConfig {
            args: vec!["-c".into(), script.into()],
            env: HashMap::from([("ANTHROPIC_API_KEY".into(), "configured-fixture".into())]),
            timeout_secs: Some(3),
            ..fake_server_config()
        };
        let client = McpClient::connect("env-probe".to_string(), &config)
            .await
            .unwrap();
        assert_eq!(
            client.server_info().unwrap().name,
            ":configured-fixture:preserved"
        );
    }

    /// A minimal fake stdio MCP server (shell script) that reports its own
    /// process cwd as the serverInfo name.
    fn fake_server_config() -> McpServerConfig {
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"%s","version":"0"}}}\n' "$PWD"
      ;;
    *'"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}\n'
      ;;
  esac
done
"#;
        McpServerConfig {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), script.to_string()],
            env: Default::default(),
            shared: false,
            transport: None,
            url: None,
            headers: std::collections::HashMap::new(),
            enabled: None,
            disabled: None,
            timeout_secs: None,
            approval: Default::default(),
            approve_free: Vec::new(),
        }
    }

    #[tokio::test]
    async fn connect_fails_fast_when_server_exits_before_initialize() {
        // A server that prints to stderr and exits before answering
        // `initialize` must fail connect promptly, even with a huge
        // `timeout_secs` (previously the pending request waited it out).
        let config = McpServerConfig {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "echo boom >&2; exit 1".to_string()],
            timeout_secs: Some(86_400),
            ..fake_server_config()
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            McpClient::connect("dead".to_string(), &config),
        )
        .await
        .expect("connect must not hang on a server that exited");
        let err = format!("{:#}", result.err().expect("connect must fail"));
        assert!(err.contains("exited"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn connect_in_dir_sets_subprocess_cwd() {
        // Issue #557: owned MCP servers must run in the session project dir.
        let dir = tempfile::tempdir().expect("tempdir");
        let expected = dir.path().canonicalize().expect("canonicalize");

        let client = McpClient::connect_in_dir(
            "cwd-test".to_string(),
            &fake_server_config(),
            Some(dir.path()),
        )
        .await
        .expect("connect");

        let reported = client.server_info().expect("server info").name;
        assert_eq!(
            std::path::Path::new(&reported)
                .canonicalize()
                .expect("canonicalize reported"),
            expected
        );
    }

    #[tokio::test]
    async fn connect_in_dir_missing_dir_falls_back_to_inherited_cwd() {
        let client = McpClient::connect_in_dir(
            "cwd-fallback-test".to_string(),
            &fake_server_config(),
            Some(std::path::Path::new("/nonexistent/jcode-557")),
        )
        .await
        .expect("connect should fall back to inherited cwd");

        let reported = client.server_info().expect("server info").name;
        assert!(!reported.is_empty());
    }
}
