use super::{Tool, ToolContext, ToolEffect, remote_exec};
use serde_json::Value;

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
