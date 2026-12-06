use std::process::Stdio;
use std::time::Duration;

use jcode_command_risk::{ReadOnlyCommand, RiskContext};
use tokio::io::AsyncReadExt;

use super::*;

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

pub(super) fn require_builtin_decision(name: &str) {
    debug_assert!(
        policy(name).is_some(),
        "missing read-only decision for tool {name}"
    );
}

pub(super) fn authorize(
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

pub(super) async fn run(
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
mod tests {
    use super::super::tests::{
        MockProvider, TestHomeGuard, mcp_test_context, register_empty_mcp_tools,
    };
    use super::*;

    #[tokio::test]
    async fn every_registered_builtin_has_an_explicit_read_only_decision() {
        let registry = Registry::new_with_optional_tools(Arc::new(MockProvider), true, true).await;
        registry.register_selfdev_tools().await;
        registry.register_ambient_tools().await;
        let workspace = tempfile::tempdir().unwrap();
        register_empty_mcp_tools(&registry, workspace.path()).await;
        let tools = registry.tools.read().await;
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
