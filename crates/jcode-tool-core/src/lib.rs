#![deny(unsafe_code)]
use anyhow::Result;
use async_trait::async_trait;
use jcode_agent_runtime::InterruptSignal;
use jcode_message_types::ToolDefinition;
use jcode_tool_types::ToolOutput;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Input key a caller sets to accept the token cost of an oversized result.
///
/// The context guard withholds any tool result too large for the remaining
/// context and states its token cost. Repeating the identical call, or setting
/// this key, spends that cost deliberately.
///
/// The key is deliberately absent from every tool schema: one more property on
/// every tool is paid on every request, while the refusal message that names
/// it is only shown when it is relevant.
pub const ACCEPT_LARGE_OUTPUT_KEY: &str = "accept_large_output";

/// Deliberately undescribed: the name says what it is, and a description here
/// would be repeated in every tool schema on every request.
pub fn intent_schema_property() -> Value {
    serde_json::json!({ "type": "string" })
}

/// Ensure a tool parameter schema declares the shared `intent` property and
/// marks it required. Applied centrally when converting tools to provider
/// definitions so every tool (including MCP proxies) asks the model for an
/// intent without each tool wiring it manually.
pub fn ensure_intent_in_schema(mut schema: Value) -> Value {
    let Some(object) = schema.as_object_mut() else {
        return schema;
    };
    // Only touch object-shaped parameter schemas.
    let is_object_schema = object
        .get("type")
        .and_then(|t| t.as_str())
        .map(|t| t == "object")
        .unwrap_or_else(|| object.contains_key("properties"));
    if !is_object_schema {
        return schema;
    }

    let properties = object
        .entry("properties")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if let Some(properties) = properties.as_object_mut() {
        properties
            .entry("intent")
            .or_insert_with(intent_schema_property);
    } else {
        return schema;
    }

    match object.get_mut("required") {
        Some(Value::Array(required)) => {
            if !required.iter().any(|v| v.as_str() == Some("intent")) {
                required.push(Value::String("intent".to_string()));
            }
        }
        _ => {
            object.insert(
                "required".to_string(),
                Value::Array(vec![Value::String("intent".to_string())]),
            );
        }
    }

    schema
}

/// A request for stdin input from a running command.
pub struct StdinInputRequest {
    pub request_id: String,
    pub prompt: String,
    pub is_password: bool,
    /// `ask` tool questions (JSON `Vec<AskQuestion>`). When set, the client
    /// gets an `ask_user_request` and the response is a JSON `AskResponse`.
    pub ask_questions: Option<Value>,
    pub ask_requester_label: Option<String>,
    pub response_tx: tokio::sync::oneshot::Sender<String>,
}

#[derive(Clone)]
pub struct ToolContext {
    pub session_id: String,
    pub message_id: String,
    pub tool_call_id: String,
    pub working_dir: Option<PathBuf>,
    pub stdin_request_tx: Option<tokio::sync::mpsc::UnboundedSender<StdinInputRequest>>,
    pub graceful_shutdown_signal: Option<InterruptSignal>,
    pub execution_mode: ToolExecutionMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolExecutionMode {
    AgentTurn,
    Direct,
}

impl ToolContext {
    pub fn for_subcall(&self, tool_call_id: String) -> Self {
        Self {
            session_id: self.session_id.clone(),
            message_id: self.message_id.clone(),
            // Child labels such as `batch-1-compile_remote` repeat across
            // batches. Preserve the parent invocation identity so idempotent
            // services distinguish new jobs while retries keep the same key.
            // Length-prefix the parent to make the composition unambiguous.
            tool_call_id: format!(
                "{}:{}:{}",
                self.tool_call_id.len(),
                self.tool_call_id,
                tool_call_id
            ),
            working_dir: self.working_dir.clone(),
            stdin_request_tx: self.stdin_request_tx.clone(),
            graceful_shutdown_signal: self.graceful_shutdown_signal.clone(),
            execution_mode: self.execution_mode,
        }
    }

    /// The top-level tool invocation this call belongs to.
    ///
    /// [`Self::for_subcall`] composes ids as `"{parent_len}:{parent}:{child}"`,
    /// so the outermost id is recoverable without a second field. A direct model
    /// call is its own root; every sub-call of one `batch` or `codemode`
    /// invocation resolves to the same root. Callers that need "did the model
    /// issue a new call, or is this a sibling inside the one it already made?"
    /// compare roots, not ids: sibling sub-calls of one invocation have
    /// different ids but one root.
    pub fn root_invocation_id(&self) -> &str {
        let mut root = self.tool_call_id.as_str();
        while let Some(parent) = parent_tool_call_id(root) {
            root = parent;
        }
        root
    }

    pub fn resolve_path(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else if let Some(ref base) = self.working_dir {
            base.join(path)
        } else {
            path.to_path_buf()
        }
    }
}

/// Decode `"{parent_len}:{parent}:{child}"` back to its parent, if the id has
/// the shape [`ToolContext::for_subcall`] produces.
fn parent_tool_call_id(tool_call_id: &str) -> Option<&str> {
    let (digits, rest) = tool_call_id.split_at(
        tool_call_id
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(tool_call_id.len()),
    );
    // Plain or malformed provider IDs are roots, not failed subcalls.
    let parent_len: usize = digits.parse().ok()?;
    let rest = rest.strip_prefix(':')?;
    let parent = rest.get(..parent_len)?;
    rest.get(parent_len..)?.strip_prefix(':')?;
    Some(parent)
}

/// The strongest effect a tool call can have, excluding registry bookkeeping.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ToolEffect {
    Pure,
    WorkspaceRead,
    HostRead,
    NetworkRead,
    /// Updates only daemon-owned worker progress and reports.
    WorkerBookkeeping,
    WorkspaceWrite,
    HostProcess,
    External,
    #[default]
    Unknown,
}

impl ToolEffect {
    pub const fn allowed_for_read_only_worker(self) -> bool {
        self.parallel_safe() || matches!(self, Self::WorkerBookkeeping)
    }

    /// Whether the call can overlap another read-only call in the same group.
    pub const fn parallel_safe(self) -> bool {
        matches!(
            self,
            Self::Pure | Self::WorkspaceRead | Self::HostRead | Self::NetworkRead
        )
    }

    /// Whether the call must run alone inside a `batch` or `codemode` group.
    /// Only workspace writes do: the model asked for the other calls together,
    /// and they overlapped before effects existed.
    pub const fn group_exclusive(self) -> bool {
        matches!(self, Self::WorkspaceWrite)
    }

    /// Whether an interrupted call can run again without repeating an external request or mutation.
    pub const fn replay_safe(self) -> bool {
        matches!(self, Self::Pure | Self::WorkspaceRead | Self::HostRead)
    }
}

/// An MCP call waiting on a human decision, see [`Tool::mcp_approval`].
#[derive(Debug, Clone, PartialEq)]
pub struct McpApprovalRequest {
    /// Configured server name.
    pub server: String,
    /// Raw MCP tool name, as the server lists it.
    pub tool: String,
    /// The call's arguments, shown to the user as they will be sent.
    pub arguments: Value,
    /// Directory the server's project-local config was resolved against; where
    /// an "always allow" answer finds the file to record itself in.
    pub project_dir: Option<std::path::PathBuf>,
    /// Fingerprint of the server transport and launch definition, not its grants.
    pub server_fingerprint: String,
    /// The server decided this call needs a yes (`approval = "server"`): ask
    /// on every call and offer no "always allow" answer.
    pub every_time: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum McpApprovalProbe {
    Current,
    SavedToolGrant,
    SavedServerGrant,
}

/// A tool that can be executed by the agent.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Tool name (must match what's sent to the API).
    fn name(&self) -> &str;

    /// Original MCP identity, independent of the provider-facing registry alias.
    fn mcp_identity(&self) -> Option<(&str, &str)> {
        None
    }

    /// Set when this call must not run without a human yes: the harness asks
    /// the user before dispatching it and refuses it when nobody can answer.
    /// Enforced in the registry, so every caller (direct, `batch`, `codemode`)
    /// goes through the same gate.
    async fn mcp_approval(
        &self,
        _input: &Value,
        _probe: McpApprovalProbe,
    ) -> Option<McpApprovalRequest> {
        None
    }

    /// Whether to advertise this tool to the model. Compatibility-only tools
    /// can remain executable without adding a redundant API definition.
    fn model_visible(&self) -> bool {
        true
    }

    /// Human-readable description.
    fn description(&self) -> &str;

    /// JSON Schema for the input parameters.
    fn parameters_schema(&self) -> Value;

    /// JSON Schema of the typed result this tool returns in
    /// [`ToolOutput::structured`], if it has one. Codemode declares such tools
    /// as `Promise<XOutput>`; every other tool stays `Promise<any>`.
    fn output_schema(&self) -> Option<Value> {
        None
    }

    /// Behaviour hints a server declared for this tool (MCP `annotations`), as
    /// JSON. Part of a proxy's identity: a refresh must replace a proxy whose
    /// hints changed, because approval decisions read them.
    fn mcp_annotations(&self) -> Option<Value> {
        None
    }

    /// Inspect a call without executing it. Use `Unknown` if its effect cannot be established.
    fn effect(&self, _input: &Value, _ctx: &ToolContext) -> ToolEffect {
        ToolEffect::Unknown
    }

    /// Execute the tool with the given input.
    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput>;

    /// Convert to API tool definition.
    fn to_definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name().to_string(),
            description: self.description().to_string(),
            input_schema: ensure_intent_in_schema(self.parameters_schema()),
            defer_loading: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_parent_lengths_never_panic() {
        for id in [
            format!("{}:a", usize::MAX),
            "1:é:child".into(),
            "3:é".into(),
        ] {
            assert!(super::parent_tool_call_id(&id).is_none());
        }
        assert_eq!(super::parent_tool_call_id("2:é:child"), Some("é"));
    }

    #[test]
    fn subcall_ids_are_parent_scoped_and_retry_stable() {
        let mut context = ToolContext {
            session_id: "same-session".into(),
            message_id: "same-message".into(),
            tool_call_id: "first-batch".into(),
            working_dir: None,
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: ToolExecutionMode::AgentTurn,
        };
        let label = "batch-1-compile_remote".to_string();
        let first = context.for_subcall(label.clone());
        assert_eq!(
            first.tool_call_id,
            context.for_subcall(label.clone()).tool_call_id
        );
        assert_ne!(
            first.tool_call_id,
            context
                .for_subcall("batch-2-compile_remote".into())
                .tool_call_id
        );
        context.tool_call_id = "second-batch".into();
        let second = context.for_subcall(label);
        assert_ne!(first.tool_call_id, second.tool_call_id);
        assert_eq!(first.session_id, second.session_id);
        assert_eq!(first.message_id, second.message_id);
    }

    #[test]
    fn root_invocation_id_collapses_subcall_chains() {
        let context = ToolContext {
            session_id: "same-session".into(),
            message_id: "same-message".into(),
            tool_call_id: "model-call".into(),
            working_dir: None,
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: ToolExecutionMode::AgentTurn,
        };
        // A direct call is its own root.
        assert_eq!(context.root_invocation_id(), "model-call");

        // Siblings of one invocation share a root even though their ids differ.
        let first = context.for_subcall("batch-1-tool".into());
        let second = context.for_subcall("batch-2-tool".into());
        assert_ne!(first.tool_call_id, second.tool_call_id);
        assert_eq!(first.root_invocation_id(), "model-call");
        assert_eq!(second.root_invocation_id(), "model-call");

        // Nested sub-calls still resolve to the model's call.
        let nested = first.for_subcall("codemode-1-tool".into());
        assert_eq!(nested.root_invocation_id(), "model-call");

        // An id that is not in the composed shape is left alone.
        let mut plain = context.clone();
        plain.tool_call_id = "call_1".into();
        assert_eq!(plain.root_invocation_id(), "call_1");
        plain.tool_call_id = "3:abc".into();
        assert_eq!(plain.root_invocation_id(), "3:abc");
    }

    #[test]
    fn ensure_intent_adds_property_and_required() {
        let schema = serde_json::json!({
            "type": "object",
            "required": ["command"],
            "properties": {
                "command": {"type": "string"}
            }
        });
        let out = ensure_intent_in_schema(schema);
        assert!(out["properties"]["intent"].is_object());
        let required: Vec<_> = out["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(required.contains(&"command"));
        assert!(required.contains(&"intent"));
    }

    #[test]
    fn ensure_intent_creates_required_array_when_missing() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {}
        });
        let out = ensure_intent_in_schema(schema);
        assert_eq!(out["required"], serde_json::json!(["intent"]));
    }

    #[test]
    fn ensure_intent_preserves_existing_intent_property() {
        let schema = serde_json::json!({
            "type": "object",
            "required": ["intent"],
            "properties": {
                "intent": {"type": "string", "description": "custom"}
            }
        });
        let out = ensure_intent_in_schema(schema);
        assert_eq!(out["properties"]["intent"]["description"], "custom");
        assert_eq!(
            out["required"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|v| v.as_str() == Some("intent"))
                .count(),
            1
        );
    }

    #[test]
    fn ensure_intent_skips_non_object_schemas() {
        let schema = serde_json::json!({"type": "string"});
        let out = ensure_intent_in_schema(schema.clone());
        assert_eq!(out, schema);
    }
}

#[cfg(test)]
mod escape_hatch_tests {
    use super::*;

    #[test]
    fn never_adds_the_escape_hatch_to_a_schema() {
        // The flag would ride on every tool on every request. The refusal
        // message names it instead, and repeating the call also accepts.
        let mcp_shaped = serde_json::json!({
            "type": "object",
            "required": ["path"],
            "properties": { "path": { "type": "string" } }
        });
        let out = ensure_intent_in_schema(mcp_shaped);
        assert!(out["properties"].get(ACCEPT_LARGE_OUTPUT_KEY).is_none());
        assert_eq!(
            out["properties"]["intent"],
            serde_json::json!({"type": "string"})
        );
        let required: Vec<&str> = out["required"]
            .as_array()
            .expect("required array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(required.contains(&"intent"));
        assert!(!required.contains(&ACCEPT_LARGE_OUTPUT_KEY));
    }

    #[test]
    fn never_overwrites_a_schema_that_declares_the_flag_itself() {
        let custom = serde_json::json!({
            "type": "object",
            "properties": {
                ACCEPT_LARGE_OUTPUT_KEY: { "type": "boolean", "description": "custom" }
            }
        });
        let out = ensure_intent_in_schema(custom);
        assert_eq!(
            out["properties"][ACCEPT_LARGE_OUTPUT_KEY]["description"], "custom",
            "a tool's own declaration must survive injection"
        );
    }

    #[test]
    fn the_schema_key_matches_what_the_guard_reads() {
        // The registry reads this exact constant off raw tool input. If the two
        // ever diverge, the flag would be advertised but never honored, which is
        // worse than not offering it at all.
        assert_eq!(ACCEPT_LARGE_OUTPUT_KEY, "accept_large_output");
    }
}
