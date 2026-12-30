pub(crate) const BACKGROUND_WAIT_GUIDANCE: &str = "While this task runs, try to make progress on other useful work that does not depend on its result.";

#[path = "devtools/advisor.rs"]
mod advisor;
#[path = "search/agentgrep.rs"]
mod agentgrep;
/// Ambient-session bookkeeping, kept under its historical path for clients.
pub mod ambient {
    pub use crate::ambient_session::{register_ambient_session, unregister_ambient_session};
}
#[path = "fs/apply_patch.rs"]
mod apply_patch;
#[path = "ui/ask.rs"]
mod ask;
#[path = "fs/worker_write_guard.rs"]
mod worker_write_guard;
pub(crate) use ask::compile_body as compile_ask_body;
pub(crate) use ask::output_record as ask_output_record;
pub(crate) use memory::output_display as memory_output_display;
#[path = "bash/bash.rs"]
pub(crate) mod bash;
#[path = "fs/line_anchor.rs"]
mod line_anchor;
pub(crate) use bash::{BASH_HANDOFF, BashHandoff};
#[cfg(unix)]
pub(crate) use bash::{BASH_SUPERVISED, follow_detached_task, restore_detached_task_monitoring};
// The bash tool is the only place a turn cancel has to kill a process group,
// so its behaviour is exercised from the agent-side cancel tests too.
#[cfg(test)]
pub(crate) use bash::BashTool as TestBashTool;
#[path = "compose/batch.rs"]
mod batch;
#[path = "jobs/bg.rs"]
mod bg;
#[path = "jobs/rollout_wait.rs"]
pub(crate) mod rollout_wait;
pub(crate) use bg::replay_wait_input as replay_bg_wait_input;
#[cfg(unix)]
#[path = "jobs/bridge_reload.rs"]
pub(crate) mod bridge_reload;
#[path = "browser/browser.rs"]
mod browser;
#[path = "web/calendar.rs"]
mod calendar;
#[path = "compose/codemode.rs"]
mod codemode;
#[path = "compose/codemode_ledger.rs"]
pub(crate) mod codemode_ledger;
#[path = "swarm/communicate.rs"]
mod communicate;
pub(crate) use communicate::{CommunicateTool, request_provider_budget, swarm_instruction_tokens};
#[cfg(target_os = "macos")]
#[path = "ui/computer/mod.rs"]
mod computer;
#[path = "devtools/config_edit_notice.rs"]
mod config_edit_notice;
#[path = "search/conversation_search.rs"]
mod conversation_search;
#[path = "devtools/debug_socket.rs"]
mod debug_socket;
#[path = "ui/desktop.rs"]
mod desktop;
#[path = "devtools/desktop_selfdev.rs"]
mod desktop_selfdev;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use desktop_selfdev::peer_process;
#[path = "fs/edit.rs"]
mod edit;
#[path = "fs/edit_stats.rs"]
mod edit_stats;
#[path = "devtools/feedback.rs"]
pub(crate) mod feedback;
#[path = "fs/file_commit.rs"]
mod file_commit;
#[path = "fs/file_diff.rs"]
mod file_diff;
#[path = "web/gmail.rs"]
mod gmail;

#[path = "ui/applet.rs"]
pub mod applet;
pub(crate) mod clock;
#[allow(dead_code)]
#[path = "todo/goal.rs"]
mod goal;
#[path = "jobs/inflight.rs"]
pub mod inflight;
#[path = "ui/interactive.rs"]
pub(crate) mod interactive;
#[path = "devtools/jcode_docs.rs"]
mod jcode_docs;
#[path = "registry/load_tools.rs"]
pub(crate) mod load_tools;
pub use jcode_docs::{BundledDocs, bundled_docs, register_bundled_docs};
#[cfg(unix)]
#[path = "jobs/background_worker.rs"]
pub mod background_worker;
#[cfg(unix)]
#[path = "jobs/detached_jobs.rs"]
pub mod detached_jobs;
pub mod env;
#[path = "jobs/git_push_hook.rs"]
pub mod git_push_hook;
#[path = "ui/hook_approval.rs"]
mod hook_approval;
pub(crate) mod inline_html;
#[path = "mcp/mcp.rs"]
pub mod mcp;
#[path = "ui/mcp_approval.rs"]
pub(crate) mod mcp_approval;
#[path = "assist/memory.rs"]
mod memory;
#[path = "assist/name_suggestions.rs"]
mod name_suggestions;
#[path = "ui/panel.rs"]
mod panel;
#[path = "fs/patch.rs"]
mod patch;
#[path = "fs/read.rs"]
mod read;
#[cfg(test)]
pub(crate) use read::set_test_read_gate;
#[path = "registry/native_context.rs"]
mod native_context;
#[path = "jobs/remote_exec.rs"]
pub mod remote_exec;
#[path = "registry/result_artifact.rs"]
pub(crate) mod result_artifact;
#[path = "mcp/sdk.rs"]
pub(crate) mod sdk;
#[path = "devtools/selfdev/mod.rs"]
pub mod selfdev;
#[path = "web/session_http.rs"]
mod session_http;
#[path = "search/session_search.rs"]
mod session_search;
#[path = "search/session_search_index.rs"]
pub(crate) mod session_search_index;
#[path = "ui/side_panel.rs"]
mod side_panel;
#[path = "assist/skill.rs"]
mod skill;
#[path = "todo/todo.rs"]
pub(crate) mod todo;
#[path = "ui/user_response.rs"]
pub(crate) mod user_response;
#[path = "web/webfetch.rs"]
pub(crate) mod webfetch;
#[path = "web/websearch.rs"]
mod websearch;
#[path = "fs/write.rs"]
mod write;

use crate::compaction::CompactionManager;
use crate::provider::Provider;
use crate::skill::SkillRegistry;
use anyhow::Result;
use jcode_message_types::ToolDefinition;
use jcode_serverless::gateway::ToolScope;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

mod foreground_receipts;
pub(crate) use foreground_receipts::{FOREGROUND_RECEIPTS, ReceiptReporter};

#[path = "registry/host.rs"]
mod host;
use host::{ToolHost, WeakHost};
#[path = "registry/name_policy.rs"]
mod name_policy;
#[path = "registry/spawn_tool_policy.rs"]
mod spawn_tool_policy;
use name_policy::is_fixed_mcp_tool;
pub(crate) use name_policy::{hosted_tool_scope, tool_name_is_allowed, tool_name_is_disabled};
pub(crate) use spawn_tool_policy::{
    can_delegate_tool, intersect_tool_allowlists, tool_selector_covers,
};

#[path = "registry/builtin.rs"]
mod builtin;
#[path = "bash/read_hint.rs"]
mod read_hint;
#[path = "registry/session_policy.rs"]
mod session_policy;
use session_policy::{budget_reporting_call, ensure_mcp_action_allowed, session_tool_policy};
#[cfg(test)]
pub(crate) use session_policy::{
    clear_session_tool_policy, session_mcp_dispatch_is_allowed,
    session_tool_policy_allows_tool_for_test, set_session_tool_policy,
};
pub(crate) use session_policy::{
    session_allows_tool, session_delegable_tool_selection, session_mcp_alias_is_allowed,
};

#[derive(Default)]
struct CreationToolPolicy {
    owner: u64,
    allowed: Option<HashSet<String>>,
}

static CREATION_TOOL_POLICIES: LazyLock<StdRwLock<HashMap<String, CreationToolPolicy>>> =
    LazyLock::new(|| StdRwLock::new(HashMap::new()));
static NEXT_CREATION_POLICY_OWNER: AtomicU64 = AtomicU64::new(1);

pub(crate) struct SessionToolPolicyRegistration {
    _registration: session_policy::SessionToolPolicyRegistration,
    session_id: String,
    owner: u64,
}

impl Drop for SessionToolPolicyRegistration {
    fn drop(&mut self) {
        let mut policies = CREATION_TOOL_POLICIES
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if policies
            .get(&self.session_id)
            .is_some_and(|p| p.owner == self.owner)
        {
            policies.remove(&self.session_id);
        }
    }
}

pub(crate) fn register_granted_tool_policy(
    session_id: &str,
    allowed_tools: Option<HashSet<String>>,
    disabled_tools: HashSet<String>,
    grant_locked: bool,
    isolation: jcode_session_types::WorkerIsolation,
) -> SessionToolPolicyRegistration {
    let mut policies = CREATION_TOOL_POLICIES
        .write()
        .unwrap_or_else(|e| e.into_inner());
    let registration = session_policy::register_granted_tool_policy(
        session_id,
        allowed_tools,
        disabled_tools,
        grant_locked,
        isolation,
    );
    let owner = NEXT_CREATION_POLICY_OWNER.fetch_add(1, Ordering::Relaxed);
    policies.entry(session_id.to_string()).or_default().owner = owner;
    SessionToolPolicyRegistration {
        _registration: registration,
        session_id: session_id.into(),
        owner,
    }
}

#[cfg(test)]
pub(crate) fn register_session_tool_policy(
    session_id: &str,
    allowed_tools: Option<HashSet<String>>,
    disabled_tools: HashSet<String>,
) -> SessionToolPolicyRegistration {
    register_granted_tool_policy(
        session_id,
        allowed_tools,
        disabled_tools,
        false,
        Default::default(),
    )
}

pub(crate) fn install_creation_ceiling(session_id: &str, names: Option<&[String]>) {
    if let Some(policy) = CREATION_TOOL_POLICIES
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(session_id)
    {
        policy.allowed = names.map(|names| names.iter().cloned().collect());
    }
}

pub(crate) fn creation_allows(session_id: &str, name: &str) -> bool {
    CREATION_TOOL_POLICIES
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(session_id)
        .and_then(|p| p.allowed.as_ref())
        .is_none_or(|names| names.contains(name) && !sdk::custom(session_id, name))
}

/// No tool call may hold a turn longer than this many seconds. Model-requested
/// waits are capped to it, and work still running at the ceiling moves to the
/// background so the turn continues. Only a human decision (`ask`) is exempt.
pub(crate) const MAX_BLOCKING_TOOL_WAIT_SECS: u64 = 15 * 60;

/// A hosted worker may narrow its parent's policy, never widen it.
pub(crate) fn restrict_swarm_child(parent: &str, child: &str) -> Result<()> {
    let source = session_tool_policy(parent);
    let mut ceilings = CREATION_TOOL_POLICIES
        .write()
        .unwrap_or_else(|e| e.into_inner());
    let parent_ceiling = ceilings
        .get(parent)
        .and_then(|policy| policy.allowed.as_ref());
    let mut policies = session_policy::SESSION_TOOL_POLICIES
        .write()
        .unwrap_or_else(|e| e.into_inner());
    let dest = policies
        .get_mut(child)
        .ok_or_else(|| anyhow::anyhow!("missing worker policy"))?;
    let parent_allowed = source
        .as_ref()
        .and_then(|policy| policy.allowed_tools.as_ref());
    let limit = intersect_tool_allowlists(parent_allowed, parent_ceiling);
    if let Some(source) = source {
        dest.disabled_tools.extend(source.disabled_tools);
    }
    dest.allowed_tools = intersect_tool_allowlists(dest.allowed_tools.as_ref(), limit.as_ref());
    dest.grant_locked = true;
    let ceiling = ceilings
        .get_mut(child)
        .ok_or_else(|| anyhow::anyhow!("missing worker creation policy"))?;
    ceiling.allowed =
        intersect_tool_allowlists(ceiling.allowed.as_ref(), dest.allowed_tools.as_ref());
    Ok(())
}

fn parse_tool_args<T: serde::de::DeserializeOwned>(input: Value, example: &str) -> Result<T> {
    serde_path_to_error::deserialize(input).map_err(|err| {
        if err.path().iter().next().is_some() {
            anyhow::anyhow!(
                "Invalid parameter `{}`. Example: {example}\n{}",
                err.path(),
                err.inner()
            )
        } else {
            anyhow::anyhow!("Invalid arguments: {}. Example: {example}", err.inner())
        }
    })
}

use std::sync::{LazyLock, RwLock as StdRwLock};
use tokio::sync::RwLock;

pub use communicate::working_members_spawned_by;
pub(crate) use jcode_tool_core::intent_schema_property;
pub use jcode_tool_core::{StdinInputRequest, Tool, ToolContext, ToolEffect, ToolExecutionMode};
pub use jcode_tool_types::{ToolImage, ToolOutput};
pub(crate) use session_search::spawn_recent_index_warmup;

mod large_output;
use large_output::accepts_large_output;

/// Aliases are surface-dependent, but policy follows original identities for
/// the lifetime of the registry, including aliases retired after a reconnect.
#[derive(Default)]
struct McpPolicyIndex {
    current: HashMap<String, (String, String)>,
    history: HashMap<(String, String), HashSet<String>>,
    /// Configured servers whose first connection has not finished. Scripts
    /// wait briefly for these when they have no tools yet (see
    /// [`Registry::wait_for_cold_mcp_servers`]).
    connecting: HashSet<String>,
    /// Woken whenever a server leaves `connecting`.
    settled: Arc<tokio::sync::Notify>,
}

impl McpPolicyIndex {
    /// A server finished its first connection attempt, whatever the outcome.
    fn settle(&mut self, server: &str) {
        self.connecting.remove(server);
        self.settled.notify_waiters();
    }

    /// A connecting server that has registered no tools yet.
    fn has_cold_server(&self) -> bool {
        self.connecting
            .iter()
            .any(|server| !self.current.values().any(|(owner, _)| owner == server))
    }
}

/// Settles one connecting MCP server when it drops.
struct SettledOnDrop {
    policy: Arc<StdRwLock<McpPolicyIndex>>,
    server: String,
}

impl Drop for SettledOnDrop {
    fn drop(&mut self) {
        self.policy
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .settle(&self.server);
    }
}

/// Registry of available tools (Arc-wrapped for sharing)
///
/// Clone creates a fresh CompactionManager so each subagent gets independent
/// message history tracking. Tools and skills are shared via Arc.
pub struct Registry {
    tools: Arc<RwLock<HashMap<String, Arc<dyn Tool>>>>,
    // Independent of session policy: detached calls can outlive their Agent.
    turn_scope: Option<Arc<ToolScope>>,
    mcp_policy: Arc<StdRwLock<McpPolicyIndex>>,
    mcp_manager: session_mcp::ManagerSlot,
    skills: Arc<RwLock<SkillRegistry>>,
    validators: Arc<validation::Validators>,
    compaction: Arc<RwLock<CompactionManager>>,
    native_context_reader: Option<crate::message::TokenFamily>,
    native_transcript: Option<std::sync::Weak<dyn Tool>>,
}

impl Clone for Registry {
    fn clone(&self) -> Self {
        Self {
            tools: self.tools.clone(),
            turn_scope: self.turn_scope.clone(),
            mcp_policy: Arc::clone(&self.mcp_policy),
            mcp_manager: self.mcp_manager.clone(),
            skills: self.skills.clone(),
            validators: self.validators.clone(),
            compaction: Arc::new(RwLock::new(CompactionManager::new())),
            native_context_reader: None,
            native_transcript: self.native_transcript.clone(),
        }
    }
}

#[path = "registry/registry_touched_paths.rs"]
mod registry_touched_paths;

#[path = "registry/registry_lifecycle.rs"]
mod registry_lifecycle;

#[path = "registry/session_mcp.rs"]
mod session_mcp;
pub(crate) use session_mcp::SessionMcpLease;
#[path = "registry/validation.rs"]
mod validation;

enum Dispatch<'a> {
    Direct,
    ParallelRead,
    Replay,
    Group(&'a RwLock<()>),
}

fn dispatched_effect(tool: &dyn Tool, name: &str, input: &Value, ctx: &ToolContext) -> ToolEffect {
    if remote_exec::routes(name, &ctx.session_id) {
        ToolEffect::Unknown
    } else {
        tool.effect(input, ctx)
    }
}

impl Registry {
    pub(crate) async fn effect(&self, name: &str, input: &Value, ctx: &ToolContext) -> ToolEffect {
        let resolved = Self::resolve_tool_name_for_session(&ctx.session_id, name);
        if sdk::custom(&ctx.session_id, resolved) {
            return ToolEffect::Unknown;
        }
        let tool = self.tools.read().await.get(resolved).cloned();
        tool.map_or(ToolEffect::Unknown, |tool| {
            if self
                .validators
                .check_builtin(tool.as_ref(), resolved, input)
                .is_err()
            {
                return ToolEffect::Unknown;
            }
            dispatched_effect(tool.as_ref(), resolved, input, ctx)
        })
    }

    /// A view for a *tool* sub-call (`batch`, `codemode`): same tool map, same
    /// session compaction state.
    ///
    /// [`Clone`] deliberately starts a fresh `CompactionManager`, because a
    /// parallel *agent* must not share a parent's message history. A tool
    /// sub-call is not an agent: it reports into the caller's transcript, so the
    /// context guard has to judge it against the caller's budget and usage.
    /// Cloning there made every sub-call see a default budget and a synthetic
    /// usage count, so a batch could refuse or admit outputs on numbers that had
    /// nothing to do with the session.
    pub(crate) fn for_tool_subcall(&self) -> Self {
        Self {
            tools: self.tools.clone(),
            turn_scope: self.turn_scope.clone(),
            mcp_policy: Arc::clone(&self.mcp_policy),
            mcp_manager: self.mcp_manager.clone(),
            skills: Arc::clone(&self.skills),
            validators: Arc::clone(&self.validators),
            compaction: Arc::clone(&self.compaction),
            native_context_reader: None,
            native_transcript: self.native_transcript.clone(),
        }
    }

    /// A non-owning handle for the tools stored inside this registry.
    pub fn downgrade(&self) -> WeakHost {
        let tools = Arc::downgrade(&self.tools);
        let turn_scope = self.turn_scope.clone();
        let mcp_policy = Arc::clone(&self.mcp_policy);
        let mcp_manager = self.mcp_manager.clone();
        let skills = Arc::clone(&self.skills);
        let validators = Arc::clone(&self.validators);
        let compaction = Arc::clone(&self.compaction);
        WeakHost::new(move || {
            let registry = Registry {
                tools: tools.upgrade()?,
                turn_scope: turn_scope.clone(),
                mcp_policy: Arc::clone(&mcp_policy),
                mcp_manager: mcp_manager.clone(),
                skills: Arc::clone(&skills),
                validators: Arc::clone(&validators),
                compaction: Arc::clone(&compaction),
                native_context_reader: None,
                native_transcript: None,
            };
            Some(Arc::new(registry) as Arc<dyn ToolHost>)
        })
    }

    /// Create a lightweight empty registry (no tools, no skill loading).
    /// Used by remote-mode clients that don't execute tools locally.
    pub fn empty() -> Self {
        Self {
            tools: Arc::new(RwLock::new(HashMap::new())),
            turn_scope: None,
            mcp_policy: Arc::default(),
            mcp_manager: Default::default(),
            skills: Arc::new(RwLock::new(SkillRegistry::default())),
            validators: Arc::default(),
            compaction: Arc::new(RwLock::new(CompactionManager::new())),
            native_context_reader: None,
            native_transcript: None,
        }
    }

    /// Get all tool definitions for the API
    pub async fn definitions(
        &self,
        allowed_tools: Option<&HashSet<String>>,
    ) -> Vec<ToolDefinition> {
        let tools = self.tools.read().await;
        let mut defs: Vec<ToolDefinition> = tools
            .iter()
            .filter(|(name, _)| self.turn_allows(name))
            .filter(|(_, tool)| tool.model_visible())
            .filter(|(name, _)| allowed_tools.is_none_or(|set| self.tool_is_allowed(set, name)))
            .map(|(name, tool)| {
                let mut def = tool.to_definition();
                // Use registry key as the tool name (important for MCP tools where
                // the registry key is "mcp__server__tool" but Tool::name() returns
                // just the raw tool name)
                if def.name != *name {
                    def.name = name.clone();
                }
                def
            })
            .collect();

        // Sort by name for deterministic ordering - critical for prompt cache hits
        defs.sort_by(|a, b| a.name.cmp(&b.name));
        defs
    }

    pub async fn tool_names(&self) -> Vec<String> {
        let tools = self.tools.read().await;
        tools
            .keys()
            .filter(|name| self.turn_allows(name))
            .cloned()
            .collect()
    }

    /// Whether `name` is registered, without waiting. `None` while the map is
    /// being written.
    pub(crate) fn try_has_tool(&self, name: &str) -> Option<bool> {
        self.tools
            .try_read()
            .ok()
            .map(|tools| tools.contains_key(Self::resolve_tool_name(name)))
    }

    /// Tool definitions a session may call, honoring its registered allow and
    /// deny policy. Per-server MCP tools are always listed individually and
    /// legacy `mcp_search`/`mcp_call` aliases stay hidden. Scripts may use
    /// unified `mcp` discovery/calls or address server tools directly.
    /// Used by `codemode`.
    pub(crate) async fn definitions_for_session(&self, session_id: &str) -> Vec<ToolDefinition> {
        let policy = session_tool_policy(session_id);
        let allowed = policy.as_ref().and_then(|p| p.allowed_tools.clone());
        let mut defs = self.definitions(allowed.as_ref()).await;
        if let Some(policy) = policy.as_ref() {
            defs.retain(|def| !self.tool_is_disabled(&policy.disabled_tools, &def.name));
        }
        defs.retain(|def| !is_fixed_mcp_tool(&def.name));
        // Same rule as a new session's provider tool surface: the setting and
        // an opted-in client, or an SDK definition. Read at call time, so this
        // catalog never touches the cached prefix.
        if !(crate::config::config().tools.user_response
            && interactive::has_user_response_client(session_id))
            && !sdk::custom(session_id, user_response::NAME)
        {
            defs.retain(|def| def.name != user_response::NAME);
        }
        defs.retain(|def| creation_allows(session_id, &def.name));
        defs
    }

    /// Servers still making their first connection, so a script that runs
    /// during startup can wait for tools it would otherwise not see.
    pub(crate) fn mark_mcp_connecting(&self, servers: impl IntoIterator<Item = String>) {
        self.mcp_policy
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .connecting
            .extend(servers);
    }

    #[cfg(test)]
    pub(crate) fn mark_mcp_settled(&self, server: &str) {
        self.mcp_policy
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .settle(server);
    }

    /// Leaves `connecting` on every path out of one connection's handling,
    /// including early `continue`s, when the returned guard drops.
    fn settle_on_drop(&self, server: String) -> SettledOnDrop {
        SettledOnDrop {
            policy: Arc::clone(&self.mcp_policy),
            server,
        }
    }

    /// Wait up to `max` for servers that are still connecting and have no
    /// tools registered yet (a server that was never listed has nothing cached
    /// to advertise). Returns at once when there is nothing to wait for, so a
    /// warm session pays nothing.
    pub(crate) async fn wait_for_cold_mcp_servers(&self, max: std::time::Duration) {
        let deadline = tokio::time::Instant::now() + max;
        loop {
            let (notify, cold) = {
                let index = self.mcp_policy.read().unwrap_or_else(|e| e.into_inner());
                (Arc::clone(&index.settled), index.has_cold_server())
            };
            if !cold {
                return;
            }
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            // A server may have settled between the check and `enable`.
            let still_cold = self
                .mcp_policy
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .has_cold_server();
            if !still_cold || tokio::time::timeout_at(deadline, notified).await.is_err() {
                return;
            }
        }
    }

    /// Whether this call will stop and ask the user. Such a call must stay in
    /// the foreground: a person's decision is not work to move to the
    /// background after a few seconds.
    pub(crate) async fn awaits_human(&self, name: &str, input: &Value, session_id: &str) -> bool {
        self.approval_request(name, input, session_id)
            .await
            .is_some()
    }

    async fn approval_request(
        &self,
        name: &str,
        input: &Value,
        session_id: &str,
    ) -> Option<jcode_tool_core::McpApprovalRequest> {
        let resolved = Self::resolve_tool_name_for_session(session_id, name);
        if sdk::custom(session_id, resolved) {
            return None;
        }
        let tool = self.tools.read().await.get(resolved).cloned();
        match tool {
            Some(tool)
                if self
                    .validators
                    .check_builtin(tool.as_ref(), resolved, input)
                    .is_ok() =>
            {
                tool.mcp_approval(input, jcode_tool_core::McpApprovalProbe::Current)
                    .await
            }
            _ => None,
        }
    }

    pub(crate) async fn prepare_mcp_approval(
        &self,
        name: &str,
        input: &Value,
        ctx: ToolContext,
    ) -> Option<mcp_approval::PreparedApproval> {
        let resolved = Self::resolve_tool_name_for_session(&ctx.session_id, name);
        // Hooks can depend on previous tools and rewrite the actual arguments.
        if crate::hooks::hook_configured("pre_tool", Some(resolved))
            || crate::hooks::hook_configured("pre_tool_transform", Some(resolved))
        {
            return None;
        }
        if let Some(policy) = session_tool_policy(&ctx.session_id)
            && (policy
                .allowed_tools
                .as_ref()
                .is_some_and(|tools| !self.tool_is_allowed(tools, resolved))
                || self.tool_is_disabled(&policy.disabled_tools, resolved))
        {
            return None;
        }
        if resolved == "mcp" && ensure_mcp_action_allowed(&ctx.session_id, "mcp_call").is_err() {
            return None;
        }
        let request = self.approval_request(name, input, &ctx.session_id).await?;
        let alias = self
            .mcp_alias(&request.server, &request.tool)
            .unwrap_or_else(|| resolved.to_owned());
        if !self.mcp_dispatch_is_allowed(
            &ctx.session_id,
            &request.server,
            &request.tool,
            &alias,
            "mcp_call",
        ) {
            return None;
        }
        Some(mcp_approval::PreparedApproval::new(ctx, input.clone(), request).await)
    }

    /// Whether a `codemode` or `batch` call may ask the user from inside,
    /// because some registered MCP tool is gated. Its approval prompt belongs
    /// to the live turn, which ends the moment the call is moved to the
    /// background, so the call keeps its foreground until the blocking ceiling.
    pub(crate) async fn may_await_human_inside(
        &self,
        name: &str,
        input: &Value,
        session_id: &str,
    ) -> bool {
        let resolved = Self::resolve_tool_name_for_session(session_id, name);
        if !matches!(resolved, "codemode" | "batch") {
            return false;
        }
        let tool = self.tools.read().await.get(resolved).cloned();
        if tool.is_some_and(|tool| {
            self.validators
                .check_builtin(tool.as_ref(), resolved, input)
                .is_err()
        }) {
            return false;
        }
        let gated: Vec<Arc<dyn Tool>> = self
            .tools
            .read()
            .await
            .values()
            .filter(|tool| tool.mcp_identity().is_some())
            .cloned()
            .collect();
        for tool in gated {
            if tool
                .mcp_approval(&Value::Null, jcode_tool_core::McpApprovalProbe::Current)
                .await
                .is_some()
            {
                return true;
            }
        }
        false
    }

    /// Declared result schemas of the registered tools that have one, by
    /// registry name. Used by `codemode` to type results.
    pub(crate) async fn output_schemas(&self) -> HashMap<String, Value> {
        self.tools
            .read()
            .await
            .iter()
            .filter_map(|(name, tool)| Some((name.clone(), tool.output_schema()?)))
            .collect()
    }

    /// The input schema of the registered tool `route`, if there is one.
    async fn parameters_schema(&self, route: &str) -> Option<Value> {
        self.tools
            .read()
            .await
            .get(route)
            .map(|tool| tool.parameters_schema())
    }

    /// Resolve tool name aliases.
    ///
    /// When using OAuth, the API presents tools with Claude Code names
    /// (e.g. `file_grep`, `shell_exec`). The model uses those names in
    /// sub-tool calls (e.g. inside `batch`), but our registry uses internal
    /// names (`grep`, `bash`). This mapping ensures both forms resolve
    /// correctly.
    ///
    /// The canonical mapping lives in `jcode-tool-types::resolve_tool_name` so
    /// lower-level crates (e.g. config) can normalize tool names without
    /// depending on the tool subsystem; this method delegates to it.
    pub(crate) fn resolve_tool_name(name: &str) -> &str {
        jcode_tool_types::resolve_tool_name(name)
    }

    /// Maximum fraction of context budget a single tool output may occupy.
    /// Even if we have room, a single output shouldn't dominate the context.
    const SINGLE_OUTPUT_MAX_FRACTION: f32 = 0.30;

    /// Resolve a model-supplied tool name for a session: strips a
    /// `functions.` namespace and maps aliases, but leaves SDK custom tool
    /// names untouched so they are never rewritten to a built-in.
    pub(crate) fn resolve_tool_name_for_session<'a>(session_id: &str, name: &'a str) -> &'a str {
        session_policy::resolve_tool_name_for_session(session_id, name)
    }

    /// Keep calls attached when their execution is owned by a remote or SDK
    /// dispatcher, including composite calls with a remote child.
    pub(crate) fn execution_requires_receipt(&self, session: &str, name: &str) -> bool {
        let name = Self::resolve_tool_name_for_session(session, name);
        name == "batch"
            || (name == "codemode" && remote_exec::reserved_worker_scope(session))
            || (name == "env" && remote_exec::reserved_worker_scope(session))
            || sdk::custom(session, name)
            || remote_exec::routes(name, session)
    }

    fn check_builtin_policy(&self, session: &str, name: &str) -> Result<()> {
        if let Some(policy) = session_tool_policy(session) {
            if let Some(allowed) = policy.allowed_tools.as_ref()
                && !self.tool_is_allowed(allowed, name)
            {
                anyhow::bail!("Tool '{}' is not allowed", name);
            }
            if self.tool_is_disabled(&policy.disabled_tools, name) {
                anyhow::bail!("Tool '{}' is disabled", name);
            }
        }
        Ok(())
    }

    /// Execute a tool by name
    pub async fn execute(&self, name: &str, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        self.execute_inner(name, input, ctx, Dispatch::Direct, None)
            .await
    }

    pub(crate) async fn execute_parallel_read(
        &self,
        name: &str,
        input: Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput> {
        self.execute_inner(name, input, ctx, Dispatch::ParallelRead, None)
            .await
    }

    pub(crate) async fn execute_replay(
        &self,
        name: &str,
        input: Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput> {
        self.execute_inner(name, input, ctx, Dispatch::Replay, None)
            .await
    }

    async fn execute_batch_subcall(
        &self,
        name: &str,
        input: Value,
        ctx: ToolContext,
        group: &RwLock<()>,
    ) -> Result<ToolOutput> {
        self.execute_inner(name, input, ctx, Dispatch::Group(group), None)
            .await
    }

    async fn execute_codemode_subcall(
        &self,
        name: &str,
        input: Value,
        ctx: ToolContext,
        ledger: &codemode_ledger::CallLedger,
        seq: usize,
        group: &RwLock<()>,
    ) -> Result<ToolOutput> {
        self.execute_inner(
            name,
            input,
            ctx,
            Dispatch::Group(group),
            Some((ledger, seq)),
        )
        .await
    }

    async fn execute_inner(
        &self,
        name: &str,
        input: Value,
        ctx: ToolContext,
        dispatch: Dispatch<'_>,
        codemode: Option<(&codemode_ledger::CallLedger, usize)>,
    ) -> Result<ToolOutput> {
        let session_id =
            (ctx.execution_mode == ToolExecutionMode::AgentTurn).then(|| ctx.session_id.clone());
        if let Some(session_id) = session_id.as_deref() {
            jcode_base::request_usage::record_tool_call(session_id);
        }
        let result = self
            .dispatch_tool(name, input, ctx, dispatch, codemode)
            .await;
        if result.is_err()
            && let Some(session_id) = session_id.as_deref()
        {
            jcode_base::request_usage::record_tool_error(session_id);
        }
        result
    }

    async fn dispatch_tool(
        &self,
        name: &str,
        input: Value,
        ctx: ToolContext,
        dispatch: Dispatch<'_>,
        codemode: Option<(&codemode_ledger::CallLedger, usize)>,
    ) -> Result<ToolOutput> {
        let _runtime_activity =
            crate::runtime_activity::global().try_enter_session(&ctx.session_id)?;
        // Mark this call in-flight for the whole execution so the missing
        // tool-output repair paths do not mistake a slow tool for an
        // interrupted one and inject a duplicate synthetic result. See
        // `tool::inflight`.
        let _in_flight = inflight::mark_tool_in_flight(&ctx.session_id, &ctx.tool_call_id);
        let tools = self.tools.read().await;
        let resolved_name = Self::resolve_tool_name_for_session(&ctx.session_id, name);
        self.check_turn_scope(resolved_name)?;
        remote_exec::sandbox::check(&ctx.session_id, resolved_name)?;
        let _turn_activity = crate::turn_activity::global().in_tool_call(
            &ctx.session_id,
            resolved_name,
            &ctx.tool_call_id,
        );
        let custom_definition = sdk::custom_definition(&ctx.session_id, resolved_name);
        let is_custom = custom_definition.is_some();
        anyhow::ensure!(
            creation_allows(&ctx.session_id, resolved_name),
            "Tool '{}' is not allowed by session creation policy",
            resolved_name
        );
        if is_custom && let Some(config) = sdk::config(&ctx.session_id) {
            let disabled = config.disabled.into_iter().collect();
            anyhow::ensure!(
                !self.tool_is_disabled(&disabled, resolved_name),
                "Tool '{}' is disabled",
                resolved_name
            );
        }
        // Enforce product separation here too: batch/subcalls dispatch through
        // the registry without going through Agent::validate_tool_allowed.
        if !is_custom
            && matches!(
                resolved_name,
                "selfdev" | "debug_socket" | "desktop_selfdev" | "jcode_docs"
            )
        {
            let desktop = ctx
                .working_dir
                .as_deref()
                .and_then(jcode_selfdev_types::desktop_repo_root)
                .is_some();
            if desktop && resolved_name == "jcode_docs" {
                anyhow::bail!(
                    "Tool 'jcode_docs' is disabled in Desktop self-development mode. Read the working tree documentation instead."
                );
            }
            if desktop && matches!(resolved_name, "selfdev" | "debug_socket") {
                anyhow::bail!(
                    "Tool '{}' targets Jcode CLI, not Desktop. Use 'desktop_selfdev'.",
                    resolved_name
                );
            }
            if !desktop && resolved_name == "desktop_selfdev" {
                anyhow::bail!("Tool 'desktop_selfdev' requires a Jcode Desktop source checkout.");
            }
        }
        let policy = session_tool_policy(&ctx.session_id);
        if let Some(policy) = policy.as_ref()
            && (!is_custom || policy.grant_locked)
        {
            if let Some(allowed) = policy.allowed_tools.as_ref()
                && !self.tool_is_allowed(allowed, resolved_name)
            {
                return Err(anyhow::anyhow!("Tool '{}' is not allowed", resolved_name));
            }
            if self.tool_is_disabled(&policy.disabled_tools, resolved_name) {
                return Err(anyhow::anyhow!("Tool '{}' is disabled", resolved_name));
            }
        }
        let tool: Arc<dyn Tool> = if is_custom {
            Arc::new(sdk::CallbackTool(resolved_name.into()))
        } else if resolved_name == inline_html::NAME && inline_html::enabled(&ctx.session_id) {
            Arc::new(inline_html::InlineHtml)
        } else {
            match tools.get(resolved_name) {
                Some(tool) => tool.clone(),
                None => {
                    // List available tools so the model can recover instead of
                    // spiraling through hallucinated names like "ToolSearch" (#104).
                    let mut available: Vec<&str> = tools
                        .keys()
                        .filter(|k| self.turn_allows(k))
                        .map(|k| k.as_str())
                        .collect();
                    available.sort_unstable();
                    let suggestions = Self::closest_tool_names(name, &available);
                    let mut msg = format!("Unknown tool: {name}.");
                    if !suggestions.is_empty() {
                        msg.push_str(&format!(" Did you mean: {}?", suggestions.join(", ")));
                    }
                    msg.push_str(&format!(" Available tools: {}.", available.join(", ")));
                    return Err(anyhow::anyhow!(msg));
                }
            }
        };

        drop(tools);

        let schema = Arc::new(custom_definition.map_or_else(
            || validation::builtin_definition(tool.as_ref(), resolved_name),
            |definition| definition.parameters,
        ));
        let contract = if is_custom {
            validation::Contract::Sdk
        } else {
            validation::Contract::Builtin
        };
        if let Err(error) =
            self.validators
                .check(resolved_name, Arc::clone(&schema), contract, &input)
        {
            let rejected = Err(error.into());
            if let Some((ledger, seq)) = codemode {
                ledger.dispatched(
                    seq,
                    resolved_name,
                    &input,
                    &ctx.session_id,
                    std::time::Instant::now(),
                    !is_custom,
                );
                ledger.finished(seq, 0, &input, &rejected);
            }
            return rejected;
        }

        let working_dir = ctx
            .working_dir
            .as_ref()
            .map(|dir| dir.display().to_string());
        let requested_approval = input
            .get("justification")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned);
        let mut input = crate::hooks::transform_tool_input(
            &ctx.session_id,
            working_dir.as_deref(),
            resolved_name,
            input,
        )
        .await;

        let reporting = !is_custom && budget_reporting_call(resolved_name, &input);
        let tool_budget = jcode_base::worker_budget::admit_tool(&ctx.session_id, reporting)?;
        let mut gate_context: Vec<String> = Vec::new();
        if let Some(outcome) =
            worker_write_guard::gate(resolved_name, &input, &ctx, tool_budget).await?
        {
            gate_context = outcome.additional_context;
            if let Some(updated) = outcome.updated_input {
                if reporting && !budget_reporting_call(resolved_name, &updated) {
                    jcode_base::worker_budget::admit_tool(&ctx.session_id, false)?;
                }
                input = updated;
            }
            if let crate::hooks::GateDecision::Block { mut reason } = outcome.decision {
                for context in &gate_context {
                    reason.push_str("\n\n[pre_tool context]\n");
                    reason.push_str(context);
                }
                let mut fields =
                    Self::tool_lifecycle_fields("blocked", name, resolved_name, &input, &ctx);
                fields.push(("block_reason".to_string(), reason.clone()));
                crate::logging::event_warn("TOOL_LIFECYCLE", fields);
                return Err(anyhow::anyhow!(
                    "Tool call blocked by pre_tool hook: {reason}"
                ));
            }
            if let crate::hooks::GateDecision::Ask { reason } = outcome.decision {
                if resolved_name != "bash" || is_custom {
                    anyhow::bail!(
                        "Tool call blocked by pre_tool hook: requires user approval: {reason}"
                    );
                }
                let Some(justification) = requested_approval.as_deref() else {
                    anyhow::bail!(
                        "Tool call blocked by pre_tool hook: {reason}. To request owner approval, re-issue the same bash command with a nonempty `justification` field naming the user request it serves."
                    );
                };
                let Some(command) = input.get("command").and_then(Value::as_str) else {
                    anyhow::bail!(
                        "Tool call blocked by pre_tool hook: missing bash command for approval"
                    );
                };
                hook_approval::require(&ctx, command, &reason, justification).await?;
            }
        }

        let mut read_guard = None;
        let mut write_guard = None;
        match dispatch {
            Dispatch::Direct => {}
            Dispatch::ParallelRead => anyhow::ensure!(
                dispatched_effect(tool.as_ref(), resolved_name, &input, &ctx).parallel_safe(),
                "Parallel read eligibility changed before execution"
            ),
            Dispatch::Replay => anyhow::ensure!(
                dispatched_effect(tool.as_ref(), resolved_name, &input, &ctx).replay_safe(),
                "Replay eligibility changed before execution"
            ),
            Dispatch::Group(group) => {
                if dispatched_effect(tool.as_ref(), resolved_name, &input, &ctx).group_exclusive() {
                    write_guard = Some(group.write().await);
                } else {
                    read_guard = Some(group.read().await);
                }
            }
        }
        let _dispatch_guards = (read_guard, write_guard);

        if !is_custom && tool.mcp_identity().is_none() {
            validation::normalize_optional_nulls(&mut input, &schema);
        }

        crate::local_usage::record(
            crate::local_usage::Kind::ToolCall,
            resolved_name,
            crate::local_usage::Surface::current(),
        );
        let tool_trace = crate::logging::LogLevel::Debug.is_enabled();
        if tool_trace {
            crate::logging::event_debug(
                "TOOL_LIFECYCLE",
                Self::tool_lifecycle_fields("start", name, resolved_name, &input, &ctx),
            );
        }

        let prepared = match mcp_approval::PREPARED.try_with(|slot| slot.borrow_mut().take()) {
            Ok(prepared) => prepared,
            Err(error) => {
                crate::logging::debug(&format!(
                    "No prepared approval scope for this tool call: {error}"
                ));
                None
            }
        };
        let approval =
            mcp_approval::authorize(&ctx, &input, tool.as_ref(), is_custom, prepared).await;
        let mut approval_note = match approval {
            Ok(note) => note,
            Err(error) => {
                let mut fields =
                    Self::tool_lifecycle_fields("blocked", name, resolved_name, &input, &ctx);
                fields.push(("block_reason".to_string(), format!("{error:#}")));
                crate::logging::event_warn("TOOL_LIFECYCLE", fields);
                if let Some((ledger, seq)) = codemode {
                    let refused: Result<ToolOutput> = Err(error);
                    let now = std::time::Instant::now();
                    ledger.dispatched(seq, resolved_name, &input, &ctx.session_id, now, !is_custom);
                    ledger.finished(seq, 0, &input, &refused);
                    return refused;
                }
                return Err(error);
            }
        };

        let routed = !is_custom && remote_exec::routes(resolved_name, &ctx.session_id);
        let reporting = !is_custom && budget_reporting_call(resolved_name, &input);
        let digest_eligible =
            matches!(dispatch, Dispatch::Direct | Dispatch::ParallelRead) && !is_custom && !routed;
        let dispatch = crate::server::harness_listener::federation::BudgetEffect::tool(
            &ctx.session_id,
            reporting,
            routed,
        )
        .await?;
        if let Some((ledger, seq)) = codemode {
            ledger.dispatched(
                seq,
                resolved_name,
                &input,
                &ctx.session_id,
                dispatch.started_at(),
                !is_custom,
            );
        }
        let result = if routed {
            remote_exec::execute_registered(self, resolved_name, input.clone(), &ctx).await
        } else if resolved_name == "macos_computer_use" && !is_custom {
            let (result, note) =
                interactive::capture_computer_reasoning(tool.execute(input.clone(), ctx.clone()))
                    .await;
            approval_note = note;
            result
        } else {
            tool.execute(input.clone(), ctx.clone()).await
        };
        if let Err(error) = &result
            && error.is::<remote_exec::UnknownToolOutcome>()
            && let Some(report) = foreground_receipts::current()
        {
            report(error);
        }
        let latency_ms = dispatch.finish();
        if let Some((ledger, seq)) = codemode {
            ledger.finished(seq, latency_ms, &input, &result);
        }

        crate::telemetry::record_tool_execution(resolved_name, &input, result.is_ok(), latency_ms);
        Self::fire_post_tool_hook(resolved_name, &input, &ctx, &result, latency_ms);

        let mut output = match result {
            Ok(output) => output,
            Err(error) => {
                let mut fields =
                    Self::tool_lifecycle_fields("error", name, resolved_name, &input, &ctx);
                fields.push(("elapsed_ms".to_string(), latency_ms.to_string()));
                fields.push(("error".to_string(), crate::util::format_error_chain(&error)));
                crate::logging::event_warn("TOOL_LIFECYCLE", fields);
                if (gate_context.is_empty() && approval_note.is_none())
                    || error.is::<remote_exec::UnknownToolOutcome>()
                {
                    return Err(error);
                }
                let mut message = format!("{error:#}");
                if !gate_context.is_empty() {
                    message.push_str("\n\n[pre_tool context]\n");
                    message.push_str(&gate_context.join("\n"));
                }
                interactive::append_approval_note(&mut message, approval_note.as_deref());
                return Err(anyhow::anyhow!(message));
            }
        };

        if !gate_context.is_empty() {
            codemode_ledger::clear_report_boundary(&mut output.metadata);
        }
        for context in &gate_context {
            if !output.output.is_empty() && !output.output.ends_with('\n') {
                output.output.push('\n');
            }
            output.output.push_str("\n[pre_tool context]\n");
            output.output.push_str(context);
        }
        Self::apply_post_tool_feedback(resolved_name, &input, &ctx, latency_ms, &mut output).await;

        if digest_eligible && gate_context.is_empty() && approval_note.is_none() {
            self.digest_native_context_result(resolved_name, &input, &ctx, &mut output)
                .await;
        }
        output = self
            .guard_context_overflow(&ctx.session_id, output, codemode.is_some())
            .await?;
        match approval_note.as_deref() {
            Some(note) if codemode.is_some() => {
                let metadata = output.metadata.get_or_insert_with(|| serde_json::json!({}));
                if let Some(metadata) = metadata.as_object_mut() {
                    metadata.insert(interactive::APPROVAL_NOTE_KEY.into(), note.into());
                }
            }
            note => interactive::append_approval_note(&mut output.output, note),
        }

        crate::logging::event_info(
            "TOOL_LIFECYCLE",
            [
                ("phase", "done".to_owned()),
                ("tool", resolved_name.to_owned()),
                ("session_id", ctx.session_id.clone()),
                ("elapsed_ms", latency_ms.to_string()),
                ("output_bytes", output.output.len().to_string()),
                ("image_count", output.images.len().to_string()),
            ],
        );
        if tool_trace {
            let mut fields =
                Self::tool_lifecycle_fields("done_detail", name, resolved_name, &input, &ctx);
            fields.push((
                "output_chars".to_string(),
                output.output.chars().count().to_string(),
            ));
            crate::logging::event_debug("TOOL_LIFECYCLE", fields);
        }

        Ok(output)
    }

    const CONTEXT_GUARD_THRESHOLD: f32 = 0.90;

    async fn max_tool_output_bytes(&self, nested: bool) -> usize {
        if nested {
            return result_artifact::INLINE_BYTES;
        }
        let compaction = self.compaction.read().await;
        let budget = compaction.token_budget();
        if budget == 0 {
            return result_artifact::INLINE_BYTES;
        }
        let remaining = ((budget as f32 * Self::CONTEXT_GUARD_THRESHOLD) as usize)
            .saturating_sub(compaction.effective_token_count());
        let max_tokens = remaining.min((budget as f32 * Self::SINGLE_OUTPUT_MAX_FRACTION) as usize);
        compaction
            .token_family()
            .bytes_for_tokens(max_tokens)
            .min(result_artifact::INLINE_BYTES)
    }

    async fn guard_context_overflow(
        &self,
        session: &str,
        mut output: ToolOutput,
        nested: bool,
    ) -> Result<ToolOutput> {
        let max_bytes = self.max_tool_output_bytes(nested).await;
        let structured = output.structured.as_ref().map(Value::to_string);
        if output.output.len() <= max_bytes
            && structured
                .as_ref()
                .is_none_or(|value| value.len() <= max_bytes)
        {
            return Ok(output);
        }
        let text = if output.output.len() > max_bytes
            && (!nested
                || structured
                    .as_ref()
                    .is_none_or(|value| value.len() <= max_bytes))
        {
            output.output.as_str()
        } else {
            structured.as_deref().unwrap_or(&output.output)
        };
        let parsed = match serde_json::from_str::<Value>(text) {
            Ok(parsed) => Some(parsed),
            Err(error) => {
                crate::logging::debug(&format!(
                    "Storing tool output as a plain-text artifact: {error}"
                ));
                None
            }
        };
        let descriptor = match result_artifact::save(session, text, parsed.as_ref()) {
            Ok(descriptor) => descriptor,
            Err(error) if nested => {
                crate::logging::warn(&format!("Cannot store nested tool result: {error:#}"));
                return Ok(output);
            }
            Err(error) => {
                return Err(error.context("tool ran; do not retry just to recover the result"));
            }
        };
        if nested {
            let metadata = output.metadata.get_or_insert_with(|| serde_json::json!({}));
            if let Some(fields) = metadata.as_object_mut() {
                fields.insert("result_artifact".into(), descriptor);
            }
        } else {
            output.output = result_artifact::render(&descriptor, max_bytes);
            output.structured = Some(descriptor);
            codemode_ledger::clear_report_boundary(&mut output.metadata);
        }
        Ok(output)
    }

    /// Register a tool dynamically (for MCP tools, etc.)
    pub async fn register(&self, name: String, tool: Arc<dyn Tool>) {
        let mut tools = self.tools.write().await;
        let is_mcp = tool.mcp_identity().is_some();
        tools.insert(name, tool);
        if is_mcp {
            self.record_mcp_surface(&tools);
        }
    }

    fn record_mcp_surface(&self, tools: &HashMap<String, Arc<dyn Tool>>) {
        let mut index = self.mcp_policy.write().unwrap_or_else(|e| e.into_inner());
        index.current.clear();
        for (alias, tool) in tools {
            if let Some((server, raw)) = tool.mcp_identity() {
                let identity = (server.to_string(), raw.to_string());
                index.current.insert(alias.clone(), identity.clone());
                let names = index.history.entry(identity).or_default();
                names.insert(alias.clone());
                names.insert(crate::mcp::dispatch_name(server, raw));
            }
        }
    }

    fn mcp_alias(&self, server: &str, raw: &str) -> Option<String> {
        self.mcp_policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .current
            .iter()
            .find(|(_, identity)| identity.0 == server && identity.1 == raw)
            .map(|(alias, _)| alias.clone())
    }

    fn mcp_policy_names(&self, server: &str, raw: &str) -> HashSet<String> {
        let index = self.mcp_policy.read().unwrap_or_else(|e| e.into_inner());
        let mut names = index
            .history
            .get(&(server.into(), raw.into()))
            .cloned()
            .unwrap_or_default();
        names.insert(crate::mcp::dispatch_name(server, raw));
        names
    }

    fn policy_names(&self, name: &str) -> HashSet<String> {
        let index = self.mcp_policy.read().unwrap_or_else(|e| e.into_inner());
        let mut names = index
            .current
            .get(name)
            .and_then(|identity| index.history.get(identity))
            .cloned()
            .unwrap_or_default();
        names.insert(name.to_string());
        names
    }

    pub(crate) fn tool_is_allowed(&self, allowed: &HashSet<String>, name: &str) -> bool {
        self.policy_names(name)
            .iter()
            .any(|name| tool_name_is_allowed(allowed, name))
    }

    pub(crate) fn tool_is_disabled(&self, disabled: &HashSet<String>, name: &str) -> bool {
        self.policy_names(name)
            .iter()
            .any(|name| tool_name_is_disabled(disabled, name))
    }

    /// Original `(server, tool)` for a registered MCP alias. Aliases are
    /// sanitized for providers, so they cannot be split back reliably.
    pub(crate) fn mcp_identity_for_alias(&self, alias: &str) -> Option<(String, String)> {
        self.mcp_policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .current
            .get(alias)
            .cloned()
    }

    /// Whether this exact configured server has registered tools. Dispatch
    /// aliases are normalized and may be collision-suffixed, so callers must
    /// not infer server membership by matching a name prefix.
    pub fn has_mcp_tools_for_server(&self, server: &str) -> bool {
        self.mcp_policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .current
            .values()
            .any(|(owner, _)| owner == server)
    }

    /// True when every fresh MCP tool already exists with an identical
    /// description and input schema, so replacing it would change nothing.
    fn mcp_tools_match(
        current: &HashMap<String, Arc<dyn Tool>>,
        fresh: &[(String, Arc<dyn Tool>)],
    ) -> bool {
        let by_identity: HashMap<(&str, &str), &Arc<dyn Tool>> = current
            .values()
            .filter_map(|tool| tool.mcp_identity().map(|id| (id, tool)))
            .collect();
        fresh.iter().all(|(_, tool)| {
            tool.mcp_identity()
                .and_then(|id| by_identity.get(&id))
                .is_some_and(|existing| {
                    existing.description() == tool.description()
                        && existing.parameters_schema() == tool.parameters_schema()
                        && existing.output_schema() == tool.output_schema()
                        && existing.mcp_annotations() == tool.mcp_annotations()
                })
        })
    }

    /// Refresh connected servers, retaining cached proxies for offline servers.
    /// Recompute aliases over the combined surface, not only the live subset.
    pub async fn refresh_mcp_tools(
        &self,
        fresh: Vec<(String, Arc<dyn Tool>)>,
        refreshed_servers: &[String],
    ) {
        self.refresh_mcp_tools_inner(fresh, refreshed_servers, false)
            .await;
    }

    /// Like [`Self::refresh_mcp_tools`], for a single newly connected server.
    /// The cached proxies advertised at spawn usually match the live catalog
    /// exactly, and rebuilding every alias across ~400 tools for each of ~13
    /// connections per session was most of a reload storm's CPU. When the
    /// server's tools are already registered with identical identities and
    /// definitions, nothing about the combined surface (and so no alias) can
    /// change, so skip the rebuild. Removals still go through the full path.
    pub async fn refresh_connected_mcp_server(
        &self,
        fresh: Vec<(String, Arc<dyn Tool>)>,
        server: &str,
    ) {
        self.refresh_mcp_tools_inner(fresh, std::slice::from_ref(&server.to_string()), true)
            .await;
    }

    async fn refresh_mcp_tools_inner(
        &self,
        fresh: Vec<(String, Arc<dyn Tool>)>,
        refreshed_servers: &[String],
        skip_if_unchanged: bool,
    ) {
        let mut tools = self.tools.write().await;
        if skip_if_unchanged {
            let mut existing: Vec<(&str, &str)> = tools
                .values()
                .filter_map(|tool| tool.mcp_identity())
                .filter(|(server, _)| refreshed_servers.iter().any(|s| s == server))
                .collect();
            let mut incoming: Vec<(&str, &str)> = fresh
                .iter()
                .filter_map(|(_, tool)| tool.mcp_identity())
                .collect();
            existing.sort_unstable();
            incoming.sort_unstable();
            if existing == incoming && Self::mcp_tools_match(&tools, &fresh) {
                return;
            }
        }
        let mut proxies: Vec<Arc<dyn Tool>> = tools
            .values()
            .filter(|tool| {
                tool.mcp_identity()
                    .is_some_and(|(server, _)| !refreshed_servers.iter().any(|s| s == server))
            })
            .cloned()
            .collect();
        proxies.extend(fresh.into_iter().map(|(_, tool)| tool));
        let defs: Vec<_> = proxies
            .iter()
            .map(|tool| {
                let (server, raw) = tool.mcp_identity().expect("MCP proxy");
                (
                    server.to_string(),
                    crate::mcp::McpToolDef {
                        name: raw.to_string(),
                        description: None,
                        input_schema: Value::Null,
                        ..Default::default()
                    },
                )
            })
            .collect();
        let names = crate::mcp::dispatch_names(&defs);
        tools.retain(|_, tool| tool.mcp_identity().is_none());
        tools.extend(names.into_iter().zip(proxies));
        self.record_mcp_surface(&tools);
    }

    /// Atomically replace the MCP surface. Aliases depend on the complete set,
    /// so inserting only new keys leaves obsolete cached aliases callable.
    pub async fn reconcile_mcp_tools(&self, fresh: Vec<(String, Arc<dyn Tool>)>) {
        let mut tools = self.tools.write().await;
        tools.retain(|_, tool| tool.mcp_identity().is_none());
        tools.extend(fresh);
        self.record_mcp_surface(&tools);
    }

    /// Remove exact server membership, never a lossy normalized prefix.
    pub async fn unregister_mcp_server(&self, server: &str) -> Vec<String> {
        let mut tools = self.tools.write().await;
        let mut removed = Vec::new();
        tools.retain(|name, tool| {
            let keep = tool.mcp_identity().is_none_or(|(owner, _)| owner != server);
            if !keep {
                removed.push(name.clone());
            }
            keep
        });
        self.record_mcp_surface(&tools);
        removed
    }

    /// Register MCP tools (MCP management and server tools)
    /// Connections happen in background to avoid blocking startup.
    /// If `event_tx` is provided, sends an McpStatus event when connections complete.
    /// If `shared_pool` is provided, shared servers reuse processes from the pool.
    pub async fn register_mcp_tools(
        &self,
        event_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::protocol::ServerEvent>>,
        shared_pool: Option<std::sync::Arc<crate::mcp::SharedMcpPool>>,
        session_id: Option<String>,
    ) {
        self.register_mcp_tools_for_dir(event_tx, shared_pool, session_id, None)
            .await
    }

    /// Unregister a tool
    pub async fn unregister(&self, name: &str) -> Option<Arc<dyn Tool>> {
        let mut tools = self.tools.write().await;
        let removed = tools.remove(name);
        self.record_mcp_surface(&tools);
        removed
    }

    /// Unregister all tools matching a prefix
    pub async fn unregister_prefix(&self, prefix: &str) -> Vec<String> {
        let mut tools = self.tools.write().await;
        let to_remove: Vec<String> = tools
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        for name in &to_remove {
            tools.remove(name);
        }
        self.record_mcp_surface(&tools);
        to_remove
    }

    /// Get shared access to the skill registry
    pub fn skills(&self) -> Arc<RwLock<SkillRegistry>> {
        self.skills.clone()
    }

    /// Get shared access to the compaction manager
    pub fn compaction(&self) -> Arc<RwLock<CompactionManager>> {
        self.compaction.clone()
    }
}

#[cfg(test)]
#[path = "registry/tests/mcp_allow_list.rs"]
mod mcp_allow_list_tests;

#[cfg(test)]
#[path = "registry/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "registry/tests/effect.rs"]
mod effect_tests;
