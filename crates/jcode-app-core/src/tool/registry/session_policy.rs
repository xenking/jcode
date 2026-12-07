//! Per-session tool allow and deny policy: what a session's config, SDK and agent
//! profile let it call, and the MCP surfaces that policy also governs.

use std::sync::{LazyLock, RwLock as StdRwLock};

use super::*;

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

tokio::task_local! {
    pub(super) static REMOTE_READ_ONLY_CHECKOUT: bool;
}

pub(super) fn read_only_checkout(session_id: &str) -> bool {
    REMOTE_READ_ONLY_CHECKOUT
        .try_with(|read_only| *read_only)
        .unwrap_or(false)
        || session_tool_policy(session_id).is_some_and(|policy| policy.is_read_only())
}

pub(super) fn checkout_to_protect(ctx: &ToolContext) -> Option<std::path::PathBuf> {
    read_only_checkout(&ctx.session_id).then(|| ctx.resolve_path(std::path::Path::new(".")))
}

#[cfg(test)]
mod read_only_tests {
    use super::super::tests::{
        MockProvider, TestHomeGuard, mcp_test_context, register_empty_mcp_tools,
    };
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    enum Decision {
        Normal,
        CheckWritePath,
    }

    fn decision(name: &str) -> Option<Decision> {
        Some(match name {
            "edit" | "write" | "apply_patch" => Decision::CheckWritePath,
            "read"
            | "read_result"
            | "agentgrep"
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
            | "load_tools"
            | "bash"
            | "mcp"
            | "mcp_search"
            | "mcp_call"
            | "batch"
            | "codemode"
            | "side_panel"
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
            | "send_message" => Decision::Normal,
            _ => return None,
        })
    }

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
        let missing: Vec<_> = tools
            .keys()
            .filter(|name| decision(name).is_none())
            .collect();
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

    /// A configured `pre_tool` hook still gates every call, but it no longer
    /// hides what a call does: dispatch classifies the input the gate let
    /// through, so a read-only worker reads, plans and reads in parallel.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_configured_hook_keeps_tool_effects_and_read_only_workers_working() {
        use std::os::unix::fs::PermissionsExt;

        let _env = crate::storage::lock_test_env();
        let _hooks = jcode_base::hooks::TestHooksGuard::allow();
        let home = tempfile::tempdir().unwrap();
        let _home = TestHomeGuard::new(home.path());
        let hook = home.path().join("gate.sh");
        std::fs::write(
            &hook,
            "#!/bin/sh\ninput=$(cat)\nprintf '%s\\n' \"$JCODE_HOOK_TOOL_NAME\" >> \"${0%/*}/calls\"\ncase \"$input\" in *forbidden*) echo 'no forbidden reads' >&2; exit 2 ;; esac\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let previous = jcode_env::var_os("JCODE_HOOK_PRE_TOOL");
        crate::env::set_var("JCODE_HOOK_PRE_TOOL", &hook);
        crate::config::invalidate_config_cache();

        let registry = Registry::new(Arc::new(MockProvider)).await;
        let mut ctx = mcp_test_context(home.path());
        ctx.session_id = "read-only-hooked".into();
        let _policy = register_granted_tool_policy(
            &ctx.session_id,
            None,
            HashSet::new(),
            true,
            jcode_session_types::WorkerIsolation::ReadOnly,
        );
        std::fs::write(home.path().join("notes.txt"), "worker notes\n").unwrap();
        std::fs::write(home.path().join("forbidden.txt"), "secret\n").unwrap();
        let read = |name: &str| {
            serde_json::json!({
                "intent": "Read a file",
                "file_path": home.path().join(name).display().to_string(),
            })
        };

        let effect = registry.effect("read", &read("notes.txt"), &ctx).await;
        let direct = registry
            .execute("read", read("notes.txt"), ctx.clone())
            .await;
        let parallel = registry
            .execute_parallel_read("read", read("notes.txt"), ctx.clone())
            .await;
        let planned = registry
            .execute(
                "todo",
                serde_json::json!({"intent": "Show the plan"}),
                ctx.clone(),
            )
            .await;
        let gated = registry
            .execute_parallel_read("read", read("forbidden.txt"), ctx)
            .await;
        let calls = std::fs::read_to_string(home.path().join("calls")).unwrap_or_default();

        match previous {
            Some(value) => crate::env::set_var("JCODE_HOOK_PRE_TOOL", value),
            None => crate::env::remove_var("JCODE_HOOK_PRE_TOOL"),
        }
        crate::config::invalidate_config_cache();

        assert!(effect.parallel_safe(), "{effect:?}");
        assert!(direct.unwrap().output.contains("worker notes"));
        assert!(parallel.unwrap().output.contains("worker notes"));
        planned.unwrap();
        let error = gated.unwrap_err().to_string();
        assert!(error.contains("no forbidden reads"), "{error}");
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            ["read", "read", "todo", "read"]
        );
    }
}
