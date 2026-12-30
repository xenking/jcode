use super::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Scope {
    working_dir: Option<String>,
    mcp_mode: crate::config::McpToolsMode,
    native_deferred: bool,
    allowed: Option<BTreeSet<String>>,
    disabled: BTreeSet<String>,
    canary: bool,
    desktop_selfdev: bool,
    #[serde(default)]
    client_tool_surface_version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_context: Option<super::native_context::Surface>,
}

/// The provider-visible surface, not executable tool implementations. A saved
/// definition never gives a tool permission to execute or reconnects a server.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct ToolSurface {
    scope: Scope,
    tools: ToolSnapshot,
    mcp_late_register_resolved: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    rejected_mcp_tools: BTreeSet<String>,
}

impl Agent {
    fn tool_surface_scope(&self) -> Option<Scope> {
        // Hosted tools belong to the current gateway turn, and SDK tools to
        // their connection. Neither may replay a previous caller's definitions.
        if crate::tool::remote_exec::reserved_worker_scope(self.session_id())
            || crate::tool::sdk::config(self.session_id()).is_some()
        {
            return None;
        }
        Some(Scope {
            working_dir: self.session.working_dir().map(str::to_owned),
            mcp_mode: self.tool_lock.mcp_mode(),
            native_deferred: self.native_deferred_mcp(),
            allowed: self
                .allowed_tools
                .as_ref()
                .map(|names| names.iter().cloned().collect()),
            disabled: self.disabled_tools.iter().cloned().collect(),
            canary: self.session.is_canary(),
            desktop_selfdev: self.is_desktop_selfdev(),
            client_tool_surface_version: 1,
            native_context: self.context_surface(),
        })
    }

    pub(super) fn restore_cache_sidecars(&mut self) {
        self.kv_cache_monitor.restore_checkpoint(&self.session);
        let Some(saved) = tool_surface_path(self.session_id())
            .ok()
            .and_then(|path| crate::storage::read_json_sidecar::<ToolSurface>(&path).ok())
        else {
            return;
        };
        self.rejected_mcp_tools
            .clone_from(&saved.rejected_mcp_tools);
        let Some(scope) = self
            .tool_surface_scope()
            .filter(|scope| *scope == saved.scope)
        else {
            return;
        };
        self.restore_context_surface(scope.native_context);
        self.tool_lock.restore(
            &saved.tools,
            scope.native_deferred,
            saved.mcp_late_register_resolved,
        );
        self.sent_tool_surface = Some(saved);
    }

    pub(super) fn prepare_tools_for_request(
        &mut self,
        mut tools: ToolSnapshot,
        messages: &mut [Message],
    ) -> Result<ToolSnapshot> {
        self.remove_rejected_mcp_references(messages);
        let Some(scope) = self.tool_surface_scope() else {
            return Ok(self.without_rejected_mcp_tools(tools));
        };
        if let Some(saved) = self
            .sent_tool_surface
            .as_ref()
            .filter(|saved| saved.scope == scope)
            && scope.native_deferred
            && saved.tools != tools
        {
            retain_revealed_deferred(Arc::make_mut(&mut tools), &saved.tools, messages);
        }
        let tools = self.without_rejected_mcp_tools(tools);
        if self.sent_tool_surface.as_ref().is_some_and(|saved| {
            saved.scope == scope
                && saved.tools == tools
                && saved.mcp_late_register_resolved == self.tool_lock.late_register_resolved()
                && saved.rejected_mcp_tools == self.rejected_mcp_tools
        }) {
            return Ok(tools);
        }
        let surface = ToolSurface {
            scope,
            tools: tools.clone(),
            mcp_late_register_resolved: self.tool_lock.late_register_resolved(),
            rejected_mcp_tools: self.rejected_mcp_tools.clone(),
        };
        if !self.session.is_ephemeral() {
            let path = tool_surface_path(self.session_id())?;
            crate::storage::assert_not_real_home(&path);
            crate::storage::write_json_secret_sidecar(&path, &surface)?;
        }
        self.sent_tool_surface = Some(surface);
        Ok(tools)
    }

    pub(super) fn inspect_revealed_tools(
        &self,
        mut tools: Vec<ToolDefinition>,
        messages: &[Message],
    ) -> Vec<ToolDefinition> {
        if let Some(scope) = self.tool_surface_scope()
            && scope.native_deferred
            && let Some(saved) = self.sent_tool_surface.as_ref().filter(|s| s.scope == scope)
        {
            retain_revealed_deferred(&mut tools, &saved.tools, messages);
        }
        tools
    }
}

pub(super) fn saved_context_tools(session: &Session) -> Option<Vec<ToolDefinition>> {
    let path = tool_surface_path(session.id()).ok()?;
    let saved = crate::storage::read_json_sidecar::<ToolSurface>(&path).ok()?;
    (saved.scope.working_dir == session.working_dir().map(str::to_owned)
        && saved.scope.canary == session.is_canary())
    .then(|| Arc::unwrap_or_clone(saved.tools))
}

fn tool_surface_path(session_id: &str) -> Result<std::path::PathBuf> {
    anyhow::ensure!(
        !session_id.is_empty() && !session_id.contains(['/', '\\']) && !session_id.starts_with('.'),
        "invalid session ID for tool replay"
    );
    Ok(crate::session::session_path(session_id)?.with_extension("tool-surface"))
}

/// A reference already on the wire must still resolve even if its registry
/// entry is late/offline or has changed schema. Keep live, unrevealed tools
/// eligible for discovery rather than freezing the entire deferred registry.
fn retain_revealed_deferred(
    tools: &mut Vec<ToolDefinition>,
    previous: &[ToolDefinition],
    messages: &[Message],
) {
    let referenced: HashSet<&str> = messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| {
            if let ContentBlock::ToolReference { tool_name, .. } = block {
                Some(tool_name.as_str())
            } else {
                None
            }
        })
        .collect();
    if referenced.is_empty() {
        return;
    }
    let mut deferred: HashMap<String, ToolDefinition> = HashMap::new();
    let mut order = Vec::new();
    tools.retain(|def| {
        if !def.defer_loading {
            return true;
        }
        order.push(def.name.clone());
        deferred.insert(def.name.clone(), def.clone());
        false
    });
    for def in previous.iter().filter(|def| def.defer_loading) {
        if referenced.contains(def.name.as_str()) {
            deferred.remove(&def.name);
            tools.push(def.clone());
        } else if let Some(live) = deferred.remove(&def.name) {
            tools.push(live);
        }
    }
    tools.extend(order.iter().filter_map(|name| deferred.remove(name)));
}
