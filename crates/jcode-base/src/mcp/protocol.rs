//! MCP Protocol types (JSON-RPC 2.0)

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Default reply timeout when a server config does not set `timeout_secs`.
pub const DEFAULT_MCP_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Resolve the per-request reply timeout for a server config.
pub fn request_timeout_for(config: &McpServerConfig) -> std::time::Duration {
    config
        .timeout_secs
        .filter(|secs| *secs > 0)
        .map(std::time::Duration::from_secs)
        .unwrap_or(DEFAULT_MCP_REQUEST_TIMEOUT)
}

/// JSON-RPC request
#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: &'static str,
    pub id: u64,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpcRequest {
    pub fn new(id: u64, method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC notification (a request without an `id`).
#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcNotification {
    pub jsonrpc: &'static str,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpcNotification {
    pub fn new(method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0",
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC response
#[derive(Debug, Clone, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Option<u64>,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<JsonRpcError>,
}

/// JSON-RPC error
#[derive(Debug, Clone, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default)]
    pub data: Option<Value>,
}

/// MCP Initialize params
#[derive(Debug, Clone, Serialize)]
pub struct InitializeParams {
    #[serde(rename = "protocolVersion")]
    pub protocol_version: String,
    pub capabilities: ClientCapabilities,
    #[serde(rename = "clientInfo")]
    pub client_info: ClientInfo,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ClientCapabilities {}

#[derive(Debug, Clone, Serialize)]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
}

/// MCP Initialize result
#[derive(Debug, Clone, Deserialize)]
pub struct InitializeResult {
    #[serde(rename = "protocolVersion")]
    pub protocol_version: String,
    pub capabilities: ServerCapabilities,
    #[serde(rename = "serverInfo")]
    pub server_info: Option<ServerInfo>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct ServerCapabilities {
    #[serde(default)]
    pub tools: Option<ToolsCapability>,
    #[serde(default)]
    pub resources: Option<ResourcesCapability>,
    #[serde(default)]
    pub prompts: Option<PromptsCapability>,
    #[serde(default)]
    extensions: Option<Value>,
}

impl ServerCapabilities {
    pub(crate) fn should_list_tools(&self) -> bool {
        // Legacy servers sometimes forget to declare their tools capability.
        self.tools.is_some() || !self.supports_skills()
    }

    pub(crate) fn supports_skills(&self) -> bool {
        self.resources.is_some()
            && self
                .extensions
                .as_ref()
                .and_then(|ext| ext.get("io.modelcontextprotocol/skills"))
                .is_some_and(Value::is_object)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct ToolsCapability {
    #[serde(rename = "listChanged", default)]
    pub list_changed: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct ResourcesCapability {
    #[serde(default)]
    pub subscribe: bool,
    #[serde(rename = "listChanged", default)]
    pub list_changed: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct PromptsCapability {
    #[serde(rename = "listChanged", default)]
    pub list_changed: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerInfo {
    pub name: String,
    #[serde(default)]
    pub version: Option<String>,
}

/// The stateless protocol revision (no initialize handshake; per-request `_meta`).
pub const STATELESS_PROTOCOL_VERSION: &str = "2026-07-28";

/// `server/discover` result (MCP 2026-07-28).
#[derive(Debug, Clone, Deserialize)]
pub struct DiscoverResult {
    #[serde(rename = "supportedVersions")]
    supported_versions: Vec<String>,
    #[serde(default)]
    pub capabilities: ServerCapabilities,
    #[serde(rename = "_meta", default)]
    pub meta: Option<Value>,
}

impl DiscoverResult {
    pub(crate) fn supports(&self, version: &str) -> bool {
        self.supported_versions.iter().any(|v| v == version)
    }

    pub fn server_info(&self) -> Option<ServerInfo> {
        // Optional display metadata is not a capability or protocol identity.
        // A malformed advisory name must not reject otherwise valid discovery.
        self.meta
            .as_ref()
            .and_then(|meta| meta.get("io.modelcontextprotocol/serverInfo"))
            .and_then(|info| serde_json::from_value(info.clone()).ok())
    }
}

/// MCP Tool definition from server
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpToolDef {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    /// JSON Schema of the tool's `structuredContent` result (spec 2025-06-18).
    #[serde(
        rename = "outputSchema",
        default,
        deserialize_with = "lenient_output_schema",
        skip_serializing_if = "Option::is_none"
    )]
    pub output_schema: Option<Value>,
    /// Behaviour hints the server declares for the tool.
    #[serde(
        default,
        deserialize_with = "lenient_annotations",
        skip_serializing_if = "Option::is_none"
    )]
    pub annotations: Option<McpToolAnnotations>,
}

/// A malformed `outputSchema` must not make the whole `tools/list` unreadable.
/// Only an object schema can describe a result object, so anything else is
/// dropped and the tool behaves as untyped.
fn lenient_output_schema<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Ok(Option::<Value>::deserialize(deserializer)?.filter(Value::is_object))
}

/// Malformed annotations are dropped, never trusted: the tool then counts as
/// unannotated, i.e. not read-only.
fn lenient_annotations<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<McpToolAnnotations>, D::Error> {
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw.and_then(|raw| {
        let object = raw.as_object()?;
        let flag = |key: &str| object.get(key).and_then(Value::as_bool);
        Some(McpToolAnnotations {
            title: object
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string),
            read_only_hint: flag("readOnlyHint"),
            destructive_hint: flag("destructiveHint"),
            idempotent_hint: flag("idempotentHint"),
            open_world_hint: flag("openWorldHint"),
        })
    }))
}

/// Tool `annotations` from `tools/list`. Every field is a hint and optional.
/// The spec treats them as untrusted unless the server is, so jcode only acts
/// on them for servers whose config opts in (`approval = "annotations"`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct McpToolAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(
        rename = "readOnlyHint",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub read_only_hint: Option<bool>,
    #[serde(
        rename = "destructiveHint",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub destructive_hint: Option<bool>,
    #[serde(
        rename = "idempotentHint",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub idempotent_hint: Option<bool>,
    #[serde(
        rename = "openWorldHint",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub open_world_hint: Option<bool>,
}

impl McpToolDef {
    /// Whether the server declares this tool read-only. An absent or `false`
    /// hint is "not read-only": the spec's default is a writing tool.
    pub fn is_read_only(&self) -> bool {
        self.annotations
            .as_ref()
            .and_then(|annotations| annotations.read_only_hint)
            == Some(true)
    }
}

/// tools/list result
#[derive(Debug, Clone, Deserialize)]
pub struct ToolsListResult {
    pub tools: Vec<McpToolDef>,
}

/// tools/call params
#[derive(Debug, Clone, Serialize)]
pub struct ToolCallParams {
    pub name: String,
    pub arguments: Value,
}

/// tools/call result
#[derive(Debug, Clone, Deserialize)]
pub struct ToolCallResult {
    /// Absent when a tool returns only `structuredContent`.
    #[serde(default)]
    pub content: Vec<ContentBlock>,
    #[serde(rename = "isError", default)]
    pub is_error: bool,
    /// Parsed result object when the tool declares an `outputSchema`.
    #[serde(rename = "structuredContent", default)]
    pub structured_content: Option<Value>,
}

/// Content block in tool result
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
pub enum ContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image")]
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    #[serde(rename = "resource")]
    Resource { resource: ResourceContent },
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResourceContent {
    pub uri: String,
    #[serde(rename = "mimeType")]
    pub mime_type: Option<String>,
    pub text: Option<String>,
    pub blob: Option<String>,
}

/// `approve_free` entry that exempts every tool of the server.
pub const ALL_TOOLS: &str = "*";

/// MCP server configuration
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct McpServerConfig {
    /// Command for stdio servers. Empty for remote (HTTP/SSE) servers, which
    /// are reached at `url` instead.
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    /// Whether this server can be shared across sessions (default: true).
    /// Stateless API wrappers (Todoist, Canvas) should be shared.
    /// Stateful servers (Playwright browser) should not be shared.
    #[serde(default = "default_shared")]
    pub shared: bool,
    /// Transport type, Claude Code compatible: "stdio" (default), "http" /
    /// "streamable-http" (MCP Streamable HTTP, falling back to legacy SSE),
    /// or "sse" (legacy HTTP+SSE). An entry with a `url` and no `command` is
    /// treated as "http" even without an explicit type.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    /// Endpoint URL for remote (HTTP/SSE) servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Extra HTTP headers sent with every request to a remote server (for
    /// example a static `Authorization: Bearer ...`). When no `Authorization`
    /// header is configured, jcode uses OAuth tokens from `jcode mcp login`.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub headers: std::collections::HashMap<String, String>,
    /// Whether this server is enabled (default: true). Disabled servers stay
    /// registered in config but are not spawned or connected at load time
    /// until re-enabled (issue #436). opencode-style `"enabled": false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Claude Code style alias: `"disabled": true`. Wins over `enabled` when
    /// both are present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    /// Per-request reply timeout in seconds for this server (tools/call,
    /// tools/list, initialize). Absent keeps the default of 30s. Servers whose
    /// tools legitimately run long (multi-engine web search, browser fetch, PDF
    /// extraction) can raise it here (issues #802, #1174).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Human approval policy for this server's tool calls. `off` (default)
    /// runs every tool as before. `annotations` lets only tools that declare
    /// `readOnlyHint = true` run freely; every other call needs a human yes.
    /// `server` asks the server's own [`APPROVAL_CHECK_TOOL`] before every
    /// call that is not read-only and asks the human whenever it says so, with
    /// no "always allow" and no `approve_free`.
    #[serde(default, skip_serializing_if = "McpApproval::is_off")]
    pub approval: McpApproval,
    /// Raw MCP tool names (as listed by the server) exempt from approval. The
    /// entry `"*"` exempts every tool of the server. Ignored by `server`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approve_free: Vec<String>,
}

/// The read-only tool an `approval = "server"` server exposes. It takes
/// `{"tool": <raw name>, "arguments": <the call's arguments>}` and answers
/// `{"ask": bool}` in `structuredContent`; anything else counts as `ask`.
pub const APPROVAL_CHECK_TOOL: &str = "approval_check";

/// What one call needs before it runs, see [`McpServerConfig::call_approval`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallApproval {
    /// Runs without asking.
    Free,
    /// Asks; the person may answer "always allow".
    Ask,
    /// The server decides per call: asks every time, no "always allow".
    AskEveryTime,
}

/// Per-server approval policy, see [`McpServerConfig::approval`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum McpApproval {
    #[default]
    Off,
    Annotations,
    Server,
}

impl McpApproval {
    pub fn is_off(&self) -> bool {
        *self == Self::Off
    }
}

/// Fails closed: a misspelled value must not silently disable a safety gate
/// (or, worse, make the whole config file unreadable), so anything other than
/// `off` is treated as `annotations`.
impl<'de> Deserialize<'de> for McpApproval {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Value::deserialize(deserializer)?;
        Ok(match raw.as_str().map(|s| s.trim().to_ascii_lowercase()) {
            Some(mode) if mode == "off" => Self::Off,
            Some(mode) if mode == "annotations" => Self::Annotations,
            Some(mode) if mode == "server" => Self::Server,
            _ => {
                crate::logging::warn(&format!(
                    "MCP: unknown approval value {raw}; using \"annotations\" (valid: \"off\", \"annotations\", \"server\")"
                ));
                Self::Annotations
            }
        })
    }
}

impl McpServerConfig {
    /// What a call to `tool` needs before the server is consulted. Under
    /// `server` every call that is not read-only asks every time until the
    /// server's [`APPROVAL_CHECK_TOOL`] frees it (see `McpManager::call_approval`).
    pub fn call_approval(&self, tool: &McpToolDef) -> CallApproval {
        match self.approval {
            McpApproval::Server if !tool.is_read_only() => CallApproval::AskEveryTime,
            McpApproval::Server => CallApproval::Free,
            _ if self.requires_approval(tool) => CallApproval::Ask,
            _ => CallApproval::Free,
        }
    }

    /// Whether a call to `tool` on this server needs a human yes: the server
    /// opted in, the tool is not declared read-only, and it is not exempt.
    pub fn requires_approval(&self, tool: &McpToolDef) -> bool {
        match self.approval {
            McpApproval::Off => false,
            McpApproval::Server => !tool.is_read_only(),
            McpApproval::Annotations => {
                !tool.is_read_only()
                    && !self
                        .approve_free
                        .iter()
                        .any(|name| name == &tool.name || name == ALL_TOOLS)
            }
        }
    }

    /// A config entry is stdio when it has a command and is not explicitly a
    /// remote (http/sse) transport.
    pub fn is_stdio(&self) -> bool {
        let transport = self.transport.as_deref().map(str::trim);
        transport.is_none_or(|kind| kind.is_empty() || kind.eq_ignore_ascii_case("stdio"))
            && !self.command.trim().is_empty()
    }

    fn explicit_remote_transport(&self) -> Option<RemoteTransport> {
        match self
            .transport
            .as_deref()?
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "http" | "streamable-http" | "streamable_http" | "streamablehttp" => {
                Some(RemoteTransport::StreamableHttp)
            }
            "sse" => Some(RemoteTransport::LegacySse),
            _ => None,
        }
    }

    /// The remote transport for this entry, or `None` for stdio servers.
    /// An entry with only a `url` (no command, no type) is Streamable HTTP.
    pub fn remote_transport(&self) -> Option<RemoteTransport> {
        if let Some(kind) = self.explicit_remote_transport() {
            return Some(kind);
        }
        // Only infer HTTP when the transport is omitted. Explicit stdio or an
        // unknown type must not silently turn into a remote connection.
        if self
            .transport
            .as_deref()
            .is_some_and(|kind| !kind.trim().is_empty())
        {
            return None;
        }
        let has_url = self.url.as_deref().is_some_and(|u| !u.trim().is_empty());
        (has_url && self.command.trim().is_empty()).then_some(RemoteTransport::StreamableHttp)
    }

    /// Whether this is a remote (HTTP/SSE) server.
    pub fn is_remote(&self) -> bool {
        self.remote_transport().is_some()
    }

    /// Whether jcode can connect to this entry: a stdio command, or a remote
    /// transport with a URL.
    pub fn is_runnable(&self) -> bool {
        if self.is_stdio() {
            return true;
        }
        self.is_remote() && self.url.as_deref().is_some_and(|u| !u.trim().is_empty())
    }

    /// Short human description of where this server runs, safe to log (URL
    /// query strings are dropped because they may carry credentials).
    pub fn display_target(&self) -> String {
        if let Some(kind) = self.remote_transport() {
            let target = self
                .url
                .as_deref()
                .and_then(|raw| match url::Url::parse(raw) {
                    Ok(url) => Some(url),
                    Err(_) => {
                        crate::logging::debug("Cannot display invalid MCP target URL");
                        None
                    }
                });
            let target = target.and_then(|mut url| {
                if url.set_username("").is_err() || url.set_password(None).is_err() {
                    // Never display userinfo from an opaque, unsanitizable URL.
                    return None;
                }
                url.set_query(None);
                url.set_fragment(None);
                Some(url.to_string())
            });
            format!(
                "{} {}",
                kind.label(),
                target.as_deref().unwrap_or("[invalid URL]")
            )
        } else {
            format!("{} {:?}", self.command, self.args)
        }
    }

    /// Whether this server should be spawned/connected automatically.
    /// Defaults to true. `"disabled": true` (Claude Code style) wins over
    /// `"enabled"` (opencode style) when both are present. Disabled servers
    /// stay in config and can still be connected on demand by name.
    pub fn is_enabled(&self) -> bool {
        if let Some(disabled) = self.disabled {
            return !disabled;
        }
        self.enabled.unwrap_or(true)
    }
}

/// Remote MCP transport flavors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteTransport {
    /// MCP Streamable HTTP (spec 2025-03-26 and later). Falls back to legacy
    /// SSE when the server rejects the initial POST.
    StreamableHttp,
    /// Legacy HTTP+SSE transport (spec 2024-11-05).
    LegacySse,
}

impl RemoteTransport {
    pub fn label(self) -> &'static str {
        match self {
            Self::StreamableHttp => "http",
            Self::LegacySse => "sse",
        }
    }
}

fn default_shared() -> bool {
    true
}

/// Full MCP configuration file
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct McpConfig {
    /// Server map. Accepts the canonical Claude Code key `mcpServers` as well as
    /// jcode's historical `servers` key.
    #[serde(default, alias = "mcpServers")]
    pub servers: std::collections::HashMap<String, McpServerConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct UnresolvedEnvironmentVariable {
    server: String,
    variable: String,
}

fn valid_environment_variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('_' | 'A'..='Z' | 'a'..='z'))
        && chars.all(|ch| matches!(ch, '_' | 'A'..='Z' | 'a'..='z' | '0'..='9'))
}

/// Expand Claude Code's documented `${VAR}` and `${VAR:-default}` syntax in a
/// single config string. Unsupported/malformed expressions are preserved.
fn expand_environment_string<F>(
    value: &str,
    lookup: &F,
    unresolved: &mut std::collections::BTreeSet<String>,
) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let mut output = String::with_capacity(value.len());
    let mut remainder = value;

    while let Some(start) = remainder.find("${") {
        output.push_str(&remainder[..start]);
        let expression_start = start + 2;
        let Some(relative_end) = remainder[expression_start..].find('}') else {
            output.push_str(&remainder[start..]);
            return output;
        };
        let end = expression_start + relative_end;
        let expression = &remainder[expression_start..end];
        let (variable, default) = match expression.split_once(":-") {
            Some((variable, default)) => (variable, Some(default)),
            None => (expression, None),
        };
        let literal = &remainder[start..=end];

        if !valid_environment_variable_name(variable) {
            output.push_str(literal);
        } else if let Some(expanded) = lookup(variable) {
            output.push_str(&expanded);
        } else if let Some(default) = default {
            output.push_str(default);
        } else {
            unresolved.insert(variable.to_string());
            output.push_str(literal);
        }

        remainder = &remainder[end + 1..];
    }

    output.push_str(remainder);
    output
}

impl McpConfig {
    /// Load config from file
    pub fn load_from_file(path: &std::path::Path) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)?;
        Ok(serde_json::from_str(&content)?)
    }

    /// Save config to a JSON file
    pub fn save_to_file(&self, path: &std::path::Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(path, json)?;
        Ok(())
    }

    /// Expand environment references only after all config sources have been
    /// merged. This avoids warning about shadowed definitions and ensures every
    /// downstream consumer, including the tool-schema cache, sees the exact
    /// values that will be passed to the MCP process.
    fn expand_environment_variables_with<F>(
        &mut self,
        lookup: F,
    ) -> Vec<UnresolvedEnvironmentVariable>
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut warnings = Vec::new();

        for (server_name, config) in &mut self.servers {
            let mut unresolved = std::collections::BTreeSet::new();
            config.command = expand_environment_string(&config.command, &lookup, &mut unresolved);
            for arg in &mut config.args {
                *arg = expand_environment_string(arg, &lookup, &mut unresolved);
            }
            for value in config.env.values_mut() {
                *value = expand_environment_string(value, &lookup, &mut unresolved);
            }
            if let Some(url) = &mut config.url {
                *url = expand_environment_string(url, &lookup, &mut unresolved);
            }
            for value in config.headers.values_mut() {
                *value = expand_environment_string(value, &lookup, &mut unresolved);
            }

            warnings.extend(
                unresolved
                    .into_iter()
                    .map(|variable| UnresolvedEnvironmentVariable {
                        server: server_name.clone(),
                        variable,
                    }),
            );
        }

        warnings.sort();
        warnings
    }

    fn expand_environment_variables(&mut self) {
        let warnings =
            self.expand_environment_variables_with(|variable| jcode_env::var(variable).ok());
        for warning in warnings {
            crate::logging::warn(&format!(
                "MCP: Server '{}' references unset environment variable '{}'; leaving '${{{}}}' unexpanded",
                warning.server, warning.variable, warning.variable
            ));
        }
    }

    /// Import MCP servers from Codex CLI on first run.
    ///
    /// Claude Code configuration is intentionally not imported here. It is a
    /// live source read by `load_for_dir`, so persisting it would make deleted
    /// servers survive in jcode's snapshot and would duplicate inline secrets.
    /// This only runs while ~/.jcode/mcp.json does not exist.
    fn import_from_codex_once() {
        let jcode_mcp = match crate::storage::jcode_dir() {
            Ok(dir) => dir.join("mcp.json"),
            Err(_) => return,
        };

        if jcode_mcp.exists() {
            return; // Not first run
        }

        let Ok(codex_config) = crate::storage::user_home_path(".codex/config.toml") else {
            return;
        };
        if !codex_config.exists() {
            return;
        }
        let Ok(imported) = Self::load_from_codex_toml(&codex_config) else {
            return;
        };
        if imported.servers.is_empty() {
            return;
        }

        let server_count = imported.servers.len();
        let environment_value_count = imported
            .servers
            .values()
            .map(|server| server.env.len())
            .sum();
        if let Err(e) = imported.save_to_file(&jcode_mcp) {
            crate::logging::error(&format!("Failed to save imported MCP config: {}", e));
            return;
        }
        crate::logging::info(&Self::codex_import_log_message(
            server_count,
            environment_value_count,
            &jcode_mcp,
        ));
    }

    fn codex_import_log_message(
        server_count: usize,
        environment_value_count: usize,
        destination: &std::path::Path,
    ) -> String {
        let environment_note = if environment_value_count == 0 {
            "no configured environment values were copied".to_string()
        } else {
            format!(
                "copied {} configured environment value(s), which may contain secrets",
                environment_value_count
            )
        };
        format!(
            "MCP: One-time imported {} server(s) from Codex CLI (~/.codex/config.toml) into {}; {}. Claude Code MCP configuration remains live and was not copied",
            server_count,
            destination.display(),
            environment_note,
        )
    }

    fn live_claude_log_message(server_count: usize, source: &str) -> String {
        format!(
            "MCP: Loaded {} server(s) live from Claude Code ({}); source values were not copied into jcode config",
            server_count, source
        )
    }

    /// Parse MCP servers from Codex CLI's config.toml ([mcp_servers.*] sections)
    fn load_from_codex_toml(path: &std::path::Path) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)?;
        let table: toml::Table = content.parse()?;

        let mut config = Self::default();
        if let Some(toml::Value::Table(mcp_servers)) = table.get("mcp_servers") {
            for (name, value) in mcp_servers {
                if let toml::Value::Table(server) = value {
                    let command = server
                        .get("command")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if command.is_empty() {
                        continue;
                    }
                    let args = server
                        .get("args")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();
                    let env = server
                        .get("env")
                        .and_then(|v| v.as_table())
                        .map(|t| {
                            t.iter()
                                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                                .collect()
                        })
                        .unwrap_or_default();
                    let shared = server
                        .get("shared")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    // Codex uses `enabled = false` to keep a server registered
                    // but not started; carrying it over keeps disabled servers
                    // disabled after the one-time import instead of silently
                    // activating them.
                    let enabled = server.get("enabled").and_then(|v| v.as_bool());
                    config.servers.insert(
                        name.clone(),
                        McpServerConfig {
                            command,
                            args,
                            env,
                            shared,
                            transport: None,
                            url: None,
                            headers: std::collections::HashMap::new(),
                            enabled,
                            disabled: None,
                            timeout_secs: None,
                            approval: Default::default(),
                            approve_free: Vec::new(),
                        },
                    );
                }
            }
        }
        Ok(config)
    }

    /// Parse MCP servers from Claude Code's `~/.claude.json`.
    ///
    /// Claude Code stores a global set under the top-level `mcpServers` key, and
    /// per-project sets under `projects.<abs_path>.mcpServers`. We merge the
    /// global set first, then overlay the entry for `cwd` (if any) so a
    /// project-specific server wins for the active directory.
    fn load_claude_json(path: &std::path::Path, cwd: Option<&std::path::Path>) -> Self {
        let mut config = Self::default();
        let Ok(content) = std::fs::read_to_string(path) else {
            return config;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) else {
            return config;
        };

        // Global servers under top-level `mcpServers`.
        if let Some(map) = value.get("mcpServers")
            && let Ok(servers) = serde_json::from_value::<
                std::collections::HashMap<String, McpServerConfig>,
            >(map.clone())
        {
            config.servers.extend(servers);
        }

        // Per-project servers under `projects.<abs_path>.mcpServers`.
        if let (Some(cwd), Some(projects)) =
            (cwd, value.get("projects").and_then(|p| p.as_object()))
        {
            let cwd_str = cwd.to_string_lossy();
            if let Some(project) = projects.get(cwd_str.as_ref())
                && let Some(map) = project.get("mcpServers")
                && let Ok(servers) = serde_json::from_value::<
                    std::collections::HashMap<String, McpServerConfig>,
                >(map.clone())
            {
                Self::merge_servers_preferring_runnable(&mut config.servers, servers);
            }
        }

        config
    }

    /// Load project-local MCP config files from `project_root`, in override
    /// order: `.jcode/mcp.json`, then `.mcp.json` (Claude Code project config),
    /// then `.claude/mcp.json` (legacy compatibility). Later files override
    /// same-named servers from earlier ones.
    fn load_project_locals(project_root: &std::path::Path) -> Self {
        let mut merged = Self::default();
        for relative in [".jcode/mcp.json", ".mcp.json", ".claude/mcp.json"] {
            let path = project_root.join(relative);
            if path.exists()
                && let Ok(config) = Self::load_from_file(&path)
            {
                Self::merge_servers_preferring_runnable(&mut merged.servers, config.servers);
            }
        }
        merged
    }

    /// Load from default locations (merges jcode global + local, local overrides),
    /// resolving project-local config against the process working directory.
    pub fn load() -> Self {
        let cwd = std::env::current_dir().ok();
        Self::load_for_dir(cwd.as_deref())
    }

    /// Load from default locations, resolving project-local config
    /// (`.jcode/mcp.json`, `.mcp.json`, `.claude/mcp.json`, and the per-project
    /// entries in `~/.claude.json`) against `project_dir` instead of the
    /// process working directory when provided.
    ///
    /// Remote/client sessions run inside a long-lived server whose cwd is
    /// unrelated to the session's project, so the session working directory
    /// must be threaded through explicitly (issue #420).
    pub fn load_for_dir(project_dir: Option<&std::path::Path>) -> Self {
        let mut merged = Self::load_declared_for_dir(project_dir);
        if let Ok(home) = crate::storage::jcode_dir() {
            merged.apply_server_choices(&home, project_dir);
        }
        merged
    }

    #[expect(
        clippy::collapsible_if,
        reason = "Import logic keeps source-specific MCP config merge order explicit"
    )]
    fn load_declared_for_dir(project_dir: Option<&std::path::Path>) -> Self {
        // Codex CLI is a one-time migration. Claude Code remains a live source.
        Self::import_from_codex_once();

        let mut merged = Self::default();
        let claude_mcp_enabled = jcode_env::var_os("JCODE_DISABLE_CLAUDE_MCP").is_none();

        // Load jcode's own global config (~/.jcode/mcp.json)
        if let Ok(jcode_dir) = crate::storage::jcode_dir() {
            let jcode_mcp = jcode_dir.join("mcp.json");
            if jcode_mcp.exists() {
                if let Ok(config) = Self::load_from_file(&jcode_mcp) {
                    merged.servers.extend(config.servers);
                }
            }
        }

        // Claude Code user/global config (~/.claude.json): top-level mcpServers
        // plus per-project entries for the project directory.
        if claude_mcp_enabled
            && let Ok(claude_json) = crate::storage::user_home_path(".claude.json")
        {
            if claude_json.exists() {
                let cwd = project_dir.map(std::path::Path::to_path_buf);
                let config = Self::load_claude_json(&claude_json, cwd.as_deref());
                if !config.servers.is_empty() {
                    crate::logging::info(&Self::live_claude_log_message(
                        config.servers.len(),
                        "~/.claude.json",
                    ));
                }
                Self::merge_servers_preferring_runnable(&mut merged.servers, config.servers);
            }
        }

        // Older Claude Code global config is also a live source. Reading it on
        // every load preserves compatibility without copying any inline env
        // values into ~/.jcode/mcp.json.
        if claude_mcp_enabled
            && let Ok(claude_mcp) = crate::storage::user_home_path(".claude/mcp.json")
        {
            if claude_mcp.exists()
                && let Ok(config) = Self::load_from_file(&claude_mcp)
            {
                if !config.servers.is_empty() {
                    crate::logging::info(&Self::live_claude_log_message(
                        config.servers.len(),
                        "~/.claude/mcp.json (legacy)",
                    ));
                }
                Self::merge_servers_preferring_runnable(&mut merged.servers, config.servers);
            }
        }

        // Project-local config files, resolved against the project directory.
        if let Some(project_root) = project_dir {
            Self::merge_servers_preferring_runnable(
                &mut merged.servers,
                Self::load_project_locals(project_root).servers,
            );
        }

        // Claude Code expands environment references after source precedence is
        // resolved, so remote servers receive already-expanded URLs and headers.
        merged.expand_environment_variables();

        // Drop entries jcode cannot run (unknown transport, or a remote entry
        // without a URL) so they don't fail to connect, but log them so the
        // omission is visible.
        merged.servers.retain(|name, cfg| {
            let keep = cfg.is_runnable();
            if !keep {
                crate::logging::info(&format!(
                    "MCP: Skipping server '{}' (type {:?}): needs a `command` or a remote `url`",
                    name, cfg.transport
                ));
            }
            keep
        });

        merged
    }

    /// Config files that declare server `name`, in the load order of
    /// [`Self::load_for_dir`]. Read raw so the answer names real files even
    /// when the entry is later dropped or overridden by the merge.
    pub fn declaring_files(
        name: &str,
        project_dir: Option<&std::path::Path>,
    ) -> Vec<std::path::PathBuf> {
        let declares = |value: &serde_json::Value| {
            ["servers", "mcpServers"]
                .iter()
                .any(|key| value.get(key).is_some_and(|map| map.get(name).is_some()))
        };
        let read = |path: &std::path::Path| {
            std::fs::read(path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        };
        let mut candidates = Vec::new();
        if let Ok(dir) = crate::storage::jcode_dir() {
            candidates.push(dir.join("mcp.json"));
        }
        for relative in [".claude.json", ".claude/mcp.json"] {
            if let Ok(path) = crate::storage::user_home_path(relative) {
                candidates.push(path);
            }
        }
        if let Some(root) = project_dir {
            candidates.extend(
                [".jcode/mcp.json", ".mcp.json", ".claude/mcp.json"].map(|file| root.join(file)),
            );
        }
        candidates
            .into_iter()
            .filter(|path| {
                read(path).is_some_and(|value| {
                    declares(&value)
                        || project_dir.is_some_and(|dir| {
                            value["projects"][dir.to_string_lossy().as_ref()]
                                .get("mcpServers")
                                .is_some_and(|map| map.get(name).is_some())
                        })
                })
            })
            .collect()
    }

    /// Merge `incoming` over `existing`, except that a remote (HTTP/SSE) entry
    /// never displaces a local stdio entry for the same name.
    ///
    /// Issue #653: a `type: http` entry in `~/.claude.json` used to overwrite a
    /// working stdio server from `~/.jcode/mcp.json`. Remote servers are now
    /// runnable, but a remote twin of a working local server typically needs a
    /// separate login, so the local server keeps winning to avoid surprising
    /// existing setups.
    fn merge_servers_preferring_runnable(
        existing: &mut std::collections::HashMap<String, McpServerConfig>,
        incoming: std::collections::HashMap<String, McpServerConfig>,
    ) {
        for (name, cfg) in incoming {
            if let Some(current) = existing.get(&name)
                && current.is_stdio()
                && !cfg.is_stdio()
            {
                crate::logging::info(&format!(
                    "MCP: Keeping existing stdio server '{}'; ignoring {} definition from a lower-precedence config",
                    name,
                    cfg.transport.as_deref().unwrap_or("http")
                ));
                continue;
            }
            existing.insert(name, cfg);
        }
    }
}

/// Stable fingerprint of a server's launch configuration. Two configs that
/// would spawn/connect the same server (and therefore expose the same tools)
/// produce the same fingerprint; any meaningful change invalidates the cache.
pub fn fingerprint_config(config: &McpServerConfig) -> String {
    use std::collections::BTreeMap as SortedMap;
    use std::hash::{Hash, Hasher};

    // Use a deterministic hash over normalized fields. env is sorted so map
    // ordering does not affect the fingerprint.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    config.command.hash(&mut hasher);
    for arg in &config.args {
        arg.hash(&mut hasher);
        // Separator so ["a","b"] and ["ab"] differ.
        0u8.hash(&mut hasher);
    }
    let sorted_env: SortedMap<&String, &String> = config.env.iter().collect();
    for (k, v) in sorted_env {
        k.hash(&mut hasher);
        v.hash(&mut hasher);
        0u8.hash(&mut hasher);
    }
    config.transport.hash(&mut hasher);
    config.url.hash(&mut hasher);
    let sorted_headers: SortedMap<&String, &String> = config.headers.iter().collect();
    for (k, v) in sorted_headers {
        k.hash(&mut hasher);
        v.hash(&mut hasher);
        0u8.hash(&mut hasher);
    }
    config.shared.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn choice_path(home: &Path, project: Option<&Path>, name: &str) -> PathBuf {
    let mut key = Sha256::new();
    if let Some(root) = project {
        key.update(root.as_os_str().as_encoded_bytes());
    }
    key.update([0]);
    key.update(name.as_bytes());
    home.join("mcp-startup")
        .join(format!("{:x}.json", key.finalize()))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StartupChoice {
    fingerprint: String,
    enabled: bool,
}

impl StartupChoice {
    fn apply(self, config: &mut McpServerConfig) {
        if self.fingerprint == fingerprint_config(config) {
            config.disabled = Some(!self.enabled);
            config.enabled = Some(self.enabled);
        }
    }
}

impl McpConfig {
    fn apply_server_choices(&mut self, home: &Path, project: Option<&Path>) {
        for (name, server) in &mut self.servers {
            let path = choice_path(home, project, name);
            if let Ok(json) = std::fs::read(path)
                && let Ok(choice) = serde_json::from_slice::<StartupChoice>(&json)
            {
                choice.apply(server);
            }
        }
    }

    /// Change automatic connection on the next config load, for this project
    /// and launch configuration only. Existing connections are unaffected.
    pub fn set_server_enabled(
        project: Option<&Path>,
        name: &str,
        fingerprint: &str,
        enabled: bool,
    ) -> Result<()> {
        let current = Self::load_declared_for_dir(project);
        let config = current
            .servers
            .get(name)
            .context("MCP server no longer configured")?;
        ensure!(
            fingerprint_config(config) == fingerprint,
            "MCP configuration changed"
        );
        let home = crate::storage::jcode_dir()?;
        let path = choice_path(&home, project, name);
        // Reverting to the declared setting must also restore the effect of
        // future edits in the source configuration.
        if config.is_enabled() == enabled {
            return match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err.into()),
            };
        }
        crate::storage::ensure_dir(&home.join("mcp-startup"))?;
        crate::storage::write_json_secret(
            &path,
            &StartupChoice {
                fingerprint: fingerprint.to_owned(),
                enabled,
            },
        )?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/protocol.rs"]
mod protocol_tests;
