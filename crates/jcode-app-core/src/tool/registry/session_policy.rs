//! Per-session tool allow and deny policy: what a session's config, SDK and agent
//! profile let it call, and the MCP surfaces that policy also governs.

use std::process::Stdio;
use std::sync::{LazyLock, RwLock as StdRwLock};
use std::time::Duration;

use jcode_command_risk::{ReadOnlyCommand, RiskContext};
use tokio::io::AsyncReadExt;

use super::*;

fn tool_hooks_configured() -> bool {
    crate::config::config()
        .hooks
        .pre_tool_transform
        .as_ref()
        .is_some_and(|v| v.iter().any(|s| !s.trim().is_empty()))
        || ["pre_tool", "post_tool", "post_tool_feedback"]
            .iter()
            .any(|event| crate::hooks::hook_configured(event))
}

pub(super) fn dispatched_effect(
    tool: &dyn Tool,
    name: &str,
    input: &Value,
    ctx: &ToolContext,
) -> ToolEffect {
    if remote_exec::routes(name, &ctx.session_id) || tool_hooks_configured() {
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
}

pub(super) fn budget_reporting_call(name: &str, input: &Value) -> bool {
    name == "todo"
        || (name == "swarm"
            && matches!(
                input.get("action").and_then(Value::as_str),
                Some(
                    "request_budget"
                        | "grant_budget"
                        | "deny_budget"
                        | "report"
                        | "status"
                        | "plan_status"
                        | "list"
                        | "message"
                        | "dm"
                )
            ))
}

/// The unified schema may be exposed for a restricted MCP allowlist. That
/// must not grant management privileges or bypass a disabled legacy surface.
pub(super) fn ensure_mcp_action_allowed(session_id: &str, surface: &str) -> Result<()> {
    if let Some(policy) = session_tool_policy(session_id) {
        let allowed = policy.allowed_tools.as_ref().is_none_or(|allowed| {
            if surface == "mcp" {
                allowed.contains("mcp")
            } else {
                tool_name_is_allowed(allowed, surface)
            }
        });
        anyhow::ensure!(allowed, "MCP action '{}' is not allowed", surface);
        anyhow::ensure!(
            !tool_name_is_disabled(&policy.disabled_tools, surface),
            "MCP action '{}' is disabled",
            surface
        );
    }
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub(super) struct SessionToolPolicy {
    pub(super) allowed_tools: Option<HashSet<String>>,
    pub(super) disabled_tools: HashSet<String>,
    pub(super) grant_locked: bool,
    isolation: jcode_session_types::WorkerIsolation,
    owner: Option<u64>,
}

impl SessionToolPolicy {
    pub(super) fn is_read_only(&self) -> bool {
        self.isolation == jcode_session_types::WorkerIsolation::ReadOnly
    }
}

pub(super) static SESSION_TOOL_POLICIES: LazyLock<StdRwLock<HashMap<String, SessionToolPolicy>>> =
    LazyLock::new(|| StdRwLock::new(HashMap::new()));
pub(super) static NEXT_SESSION_TOOL_POLICY_OWNER: AtomicU64 = AtomicU64::new(1);

/// Removes an Agent-owned policy when that Agent actually leaves memory.
///
/// The owner token prevents a stale Agent from removing the policy installed by
/// a successor connection for the same persisted session ID.
pub(crate) struct SessionToolPolicyRegistration {
    session_id: String,
    owner: u64,
}

impl Drop for SessionToolPolicyRegistration {
    fn drop(&mut self) {
        let mut policies = SESSION_TOOL_POLICIES
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if policies
            .get(&self.session_id)
            .is_some_and(|policy| policy.owner == Some(self.owner))
        {
            policies.remove(&self.session_id);
            read_hint::clear_session(&self.session_id);
            sdk::remove_session(&self.session_id);
        }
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

pub(crate) fn register_granted_tool_policy(
    session_id: &str,
    allowed_tools: Option<HashSet<String>>,
    disabled_tools: HashSet<String>,
    grant_locked: bool,
    isolation: jcode_session_types::WorkerIsolation,
) -> SessionToolPolicyRegistration {
    let owner = NEXT_SESSION_TOOL_POLICY_OWNER.fetch_add(1, Ordering::Relaxed);
    let mut policies = SESSION_TOOL_POLICIES
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    policies.insert(
        session_id.to_string(),
        SessionToolPolicy {
            allowed_tools,
            disabled_tools,
            grant_locked,
            isolation,
            owner: Some(owner),
        },
    );
    SessionToolPolicyRegistration {
        session_id: session_id.to_string(),
        owner,
    }
}

#[cfg(test)]
pub(crate) fn set_session_tool_policy(
    session_id: &str,
    allowed_tools: Option<HashSet<String>>,
    disabled_tools: HashSet<String>,
) {
    let mut policies = SESSION_TOOL_POLICIES
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    policies.insert(
        session_id.to_string(),
        SessionToolPolicy {
            allowed_tools,
            disabled_tools,
            grant_locked: false,
            isolation: Default::default(),
            owner: None,
        },
    );
}

#[cfg(test)]
pub(crate) fn clear_session_tool_policy(session_id: &str) {
    let mut policies = SESSION_TOOL_POLICIES
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    policies.remove(session_id);
}

/// Resolve a model-supplied tool name for a session: strips a `functions.`
/// namespace and maps aliases, but leaves SDK custom tool names untouched so
/// they are never rewritten to a built-in.
pub(crate) fn resolve_tool_name_for_session<'a>(session_id: &str, name: &'a str) -> &'a str {
    let unqualified_name = name.strip_prefix("functions.").unwrap_or(name);
    if sdk::custom(session_id, unqualified_name) {
        unqualified_name
    } else {
        jcode_tool_types::resolve_tool_name(unqualified_name)
    }
}

pub(super) fn session_tool_policy(session_id: &str) -> Option<SessionToolPolicy> {
    let mut policy = SESSION_TOOL_POLICIES
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(session_id)
        .cloned();
    if let Some(config) = sdk::config(session_id) {
        let policy = policy.get_or_insert_with(SessionToolPolicy::default);
        if let Some(enabled) = config.enabled {
            let sdk_allowed = enabled
                .into_iter()
                .chain(config.custom.iter().map(|tool| tool.name.clone()))
                .collect();
            if policy.grant_locked {
                policy.allowed_tools = super::intersect_tool_allowlists(
                    policy.allowed_tools.as_ref(),
                    Some(&sdk_allowed),
                );
            } else {
                policy.allowed_tools = Some(sdk_allowed);
                policy.disabled_tools.clear();
            }
        }
        policy.disabled_tools.extend(config.disabled);
        if !policy.grant_locked
            && let Some(allowed) = policy.allowed_tools.as_mut()
        {
            allowed.extend(config.custom.into_iter().map(|t| t.name));
        }
    }
    policy
}

pub(crate) fn session_delegable_tool_selection(
    session_id: &str,
) -> Option<crate::config::ToolSelection> {
    session_tool_policy(session_id).map(|policy| crate::config::ToolSelection {
        allowed_tools: policy.allowed_tools,
        disabled_tools: policy.disabled_tools,
    })
}

/// Whether the session policy (config, SDK and agent profile) lets this
/// session call `tool_name`. Sessions without a policy allow everything. The
/// static prompt uses this so its tool guidance matches the callable set.
pub(crate) fn session_allows_tool(session_id: &str, tool_name: &str) -> bool {
    session_tool_policy(session_id).is_none_or(|policy| {
        policy
            .allowed_tools
            .as_ref()
            .is_none_or(|allowed| tool_name_is_allowed(allowed, tool_name))
            && !tool_name_is_disabled(&policy.disabled_tools, tool_name)
    })
}

#[cfg(test)]
pub(crate) fn session_tool_policy_allows_tool_for_test(
    session_id: &str,
    tool_name: &str,
) -> Option<bool> {
    session_tool_policy(session_id).map(|policy| {
        policy
            .allowed_tools
            .as_ref()
            .is_none_or(|allowed| tool_name_is_allowed(allowed, tool_name))
            && !tool_name_is_disabled(&policy.disabled_tools, tool_name)
    })
}

/// Apply the current session policy to an MCP server tool invoked through a
/// fixed deferred surface. Explicitly enabling the fixed surface authorizes its
/// underlying MCP calls, while per-tool allow/deny entries remain effective.
#[cfg(test)]
pub(crate) fn session_mcp_dispatch_is_allowed(
    session_id: &str,
    dispatched_name: &str,
    fixed_surface: &str,
) -> bool {
    session_mcp_alias_is_allowed(session_id, dispatched_name, dispatched_name, fixed_surface)
}

/// Enforce both the actual alias and the legacy normalized identity. A deny on
/// either spelling wins, including when the caller uses the deferred surface.
pub(crate) fn session_mcp_alias_is_allowed(
    session_id: &str,
    alias: &str,
    legacy_name: &str,
    fixed_surface: &str,
) -> bool {
    let Some(policy) = session_tool_policy(session_id) else {
        return true;
    };
    let allowed = policy.allowed_tools.as_ref().is_none_or(|allowed| {
        tool_name_is_allowed(allowed, alias)
            || tool_name_is_allowed(allowed, legacy_name)
            || (!policy.grant_locked && allowed.contains(fixed_surface))
    });
    allowed
        && !tool_name_is_disabled(&policy.disabled_tools, alias)
        && !tool_name_is_disabled(&policy.disabled_tools, legacy_name)
}

#[derive(Clone, Copy)]
enum Policy {
    Allow,
    ByEffect,
    Shell,
    Deny(&'static str),
}

fn policy(name: &str) -> Option<Policy> {
    use Policy::*;
    Some(match name {
        "read"
        | "read_result"
        | "todo"
        | "swarm"
        | "bg"
        | "memory"
        | "skill_manage"
        | "webfetch"
        | "websearch"
        | "jcode_docs"
        | "session_search"
        | "conversation_search"
        | "rollout_wait"
        | "load_tools" => ByEffect,
        // Search may run ripgrep without its user config. It uses structured
        // search arguments and writes only daemon-owned search state.
        "agentgrep" => Allow,
        "bash" => Shell,
        "write" | "edit" | "apply_patch" => Deny("it writes to the workspace"),
        "mcp" | "mcp_search" | "mcp_call" | "batch" | "codemode" => {
            Deny("it can dispatch or manage other tools")
        }
        "side_panel"
        | "panel"
        | "applet"
        | "user_response"
        | "browser"
        | "macos_computer_use"
        | "maintainer_feedback"
        | "ask"
        | "gmail"
        | "calendar"
        | "schedule"
        | "desktop"
        | "selfdev"
        | "desktop_selfdev"
        | "advisor"
        | "debug_socket"
        | "end_ambient_cycle"
        | "schedule_ambient"
        | "request_permission"
        | "send_message" => Deny("it may start a process, change state or act externally"),
        _ => return None,
    })
}

pub(super) fn authorize_read_only(
    tool: &dyn Tool,
    input: &Value,
    ctx: &ToolContext,
) -> Result<Option<ReadOnlyCommand>> {
    let name = tool.name();
    let refusal = |reason: &str| {
        anyhow::anyhow!("Tool '{name}' refused: this is a read-only worker ({reason})")
    };
    if tool.mcp_identity().is_some() {
        return Err(refusal("MCP tool effects are not verified"));
    }
    if remote_exec::routes(name, &ctx.session_id) {
        return Err(refusal("remote tool effects are not verified"));
    }
    match policy(name) {
        Some(Policy::Allow) => Ok(None),
        Some(Policy::ByEffect) if tool.effect(input, ctx).allowed_for_read_only_worker() => {
            Ok(None)
        }
        Some(Policy::ByEffect) => Err(refusal(
            "this action is not read-only worker bookkeeping or a read",
        )),
        Some(Policy::Shell) => {
            if !cfg!(unix) {
                return Err(refusal(
                    "no read-only command proof is available for this platform",
                ));
            }
            if input["run_in_background"].as_bool() == Some(true) {
                return Err(refusal("read-only commands must run in the foreground"));
            }
            let command = input["command"]
                .as_str()
                .ok_or_else(|| refusal("missing command"))?;
            ReadOnlyCommand::prove(command, &RiskContext::from_env(ctx.working_dir.clone()))
                .map(Some)
                .map_err(|reason| refusal(&reason))
        }
        Some(Policy::Deny(reason)) => Err(refusal(reason)),
        None => Err(refusal("no declared read-only decision")),
    }
}

pub(super) async fn run_proven_command(
    command: ReadOnlyCommand,
    input: &Value,
    ctx: &ToolContext,
) -> Result<ToolOutput> {
    let (program, args) = command.argv();
    let mut process = tokio::process::Command::new(program);
    process
        .args(args)
        .env_clear()
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = &ctx.working_dir {
        process.current_dir(dir);
    }
    let timeout = Duration::from_millis(input["timeout"].as_u64().unwrap_or(120_000).min(120_000));
    tokio::time::timeout(timeout, capture(process.spawn()?)).await?
}

async fn capture(mut child: tokio::process::Child) -> Result<ToolOutput> {
    async fn drain(stream: impl tokio::io::AsyncRead + Unpin) -> std::io::Result<String> {
        const LIMIT: u64 = 128 * 1024;
        let mut bytes = Vec::new();
        stream.take(LIMIT + 1).read_to_end(&mut bytes).await?;
        let truncated = bytes.len() as u64 > LIMIT;
        bytes.truncate(LIMIT as usize);
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if truncated {
            text.push_str("\n[output truncated]");
        }
        Ok(text)
    }
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("stdout was not piped"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("stderr was not piped"))?;
    let (stdout, stderr) = tokio::try_join!(drain(stdout), drain(stderr))?;
    let status = child.wait().await?;
    if !status.success() {
        return Ok(ToolOutput::new(format!(
            "{stdout}{stderr}\n[exit status: {status}]"
        )));
    }
    Ok(ToolOutput::new(format!("{stdout}{stderr}")))
}

#[cfg(test)]
mod read_only_tests {
    use super::super::tests::{
        MockProvider, TestHomeGuard, mcp_test_context, register_empty_mcp_tools,
    };
    use super::*;

    #[tokio::test]
    async fn every_registered_builtin_has_an_explicit_read_only_decision() {
        let registry = Registry::new(Arc::new(MockProvider)).await;
        registry.register_selfdev_tools().await;
        registry.register_ambient_tools().await;
        let workspace = tempfile::tempdir().unwrap();
        register_empty_mcp_tools(&registry, workspace.path()).await;
        let host = registry.downgrade();
        let mut tools = registry.tools.write().await;
        builtin::register_optional_tools(&mut tools, Some(host), Some(Arc::new(MockProvider)));
        for name in [
            "codemode",
            "advisor",
            "mcp",
            "debug_socket",
            "end_ambient_cycle",
        ] {
            assert!(tools.contains_key(name), "test did not register {name}");
        }
        let missing: Vec<_> = tools.keys().filter(|name| policy(name).is_none()).collect();
        assert!(
            missing.is_empty(),
            "missing read-only decisions: {missing:?}"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn read_only_worker_can_page_a_saved_result() {
        let _env = crate::storage::lock_test_env();
        let home = tempfile::tempdir().unwrap();
        let _home = TestHomeGuard::new(home.path());
        let registry = Registry::new(Arc::new(MockProvider)).await;
        let mut ctx = mcp_test_context(home.path());
        ctx.session_id = "read-only-result-test".into();
        let _policy = register_granted_tool_policy(
            &ctx.session_id,
            None,
            HashSet::new(),
            true,
            jcode_session_types::WorkerIsolation::ReadOnly,
        );
        let artifact = result_artifact::save(&ctx.session_id, "test result\n", None).unwrap();
        let output = registry
            .execute(
                "read_result",
                serde_json::json!({"intent": "Page a stored result", "handle": artifact["handle"], "select": {"kind": "lines"}}),
                ctx,
            )
            .await
            .unwrap();
        assert!(output.output.contains("test result"));
    }
}
