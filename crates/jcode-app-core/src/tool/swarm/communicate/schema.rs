use super::apply_swarm_model_policy;
use crate::protocol::MAX_COMM_SUMMARY_TOOL_CALLS;
use serde_json::{Value, json};

pub(super) const ADVERTISED_SWARM_ACTIONS: &[&str] = &[
    "spawn",
    "message",
    "status",
    "plan_status",
    "list",
    "summary",
    "await_members",
    "stop",
    "set_model",
    "request_budget",
    "grant_budget",
    "deny_budget",
    "compact",
    "resume",
    "retry",
    "list_models",
    "focus",
];

/// Map common action synonyms/typos to the canonical swarm action name. Models
/// frequently invent near-miss verbs (e.g. `inbox` for reading messages, `send`
/// for `message`), which previously produced an "Unknown action" error. Unknown
/// inputs are returned unchanged so the normal validation path still reports them.
pub(in crate::tool) fn canonical_swarm_action(action: &str) -> &str {
    match action.trim().to_ascii_lowercase().as_str() {
        "inbox" | "messages" | "check_messages" | "read_messages" | "read_inbox" => "read",
        "send" | "msg" | "send_message" => "message",
        // `dm` was its own action; `message` with `to_session` is identical,
        // so route it there (one way to talk to an agent).
        "dm" | "dm_session" | "direct_message" | "whisper" => "message",
        "broadcast_all" | "announce" => "broadcast",
        "agents" | "members" | "list_agents" | "list_members" | "roster" => "list",
        "swarms" | "list_swarm" | "swarm_list" => "list_swarms",
        "list_sessions" | "all_sessions" | "other_sessions" => "sessions",
        "raise" | "raise_session" | "focus_session" | "show_session" | "open_session" => "focus",
        "label_swarm" | "name_swarm" | "rename_swarm" | "set_label" => "set_swarm_label",
        "models" | "model_list" | "list_model" | "list_providers" | "list_routes" => "list_models",
        "plan" | "status_plan" => "plan_status",
        "assign" => "assign_task",
        "kill" | "terminate" => "stop",
        _ => action,
    }
}

pub(in crate::tool) const LEGACY_SWARM_ACTIONS: &[&str] = &[
    "share",
    "share_append",
    "read",
    "broadcast",
    "channel",
    "set_swarm_label",
    "list_channels",
    "channel_members",
    "propose_plan",
    "approve_plan",
    "reject_plan",
    "cleanup",
    "assign_role",
    "report",
    "read_context",
    "resync_plan",
    "assign_task",
    "assign_next",
    "start",
    "start_task",
    "wake",
    "reassign",
    "replace",
    "subscribe_channel",
    "unsubscribe_channel",
];

pub(super) fn parameters() -> Value {
    let mut schema = json!({
        "type": "object",
        "required": ["action"],
        "properties": {
            "intent": super::super::intent_schema_property(),
            "action": {
                "type": "string",
                "enum": ADVERTISED_SWARM_ACTIONS
            },
            "message": {
                "type": "string",
                "description": "DM coordinator by default. Images: [#img_…]."
            },
            "tldr": {
                "type": "string",
                "description": "Summary under ~120 chars; auto-derived if omitted."
            },
            "to_session": {
                "type": "string",
                "description": "ID or unique name. For summary, use the exact ID from list."
            },
            "effort": {
                "type": "string",
                "description": "Reasoning effort for set_model."
            },
            "to_swarm": {
                "type": "string",
                "description": "Swarm ID or label."
            },
            "channel": {
                "type": "string",
                "description": "Prefer DMs."
            },
            "label": {
                "type": "string",
                "minLength": 1,
                "description": "Required for spawn: todo lane (source of truth)."
            },
            "phase": {
                "type": "integer",
                "minimum": 1,
                "description": "Spawn lane phase (default active)."
            },
            "isolation": {
                "type": "string",
                "enum": ["shared", "worktree", "read-only"],
                "description": "Required for spawn. Share checkout, create a git worktree, or refuse writes."
            },
            "working_dir": {
                "type": "string",
                "description": "Spawn directory override. Omit to inherit the requesting session's directory."
            },
            "prompt": {
                "type": "string",
                "description": "Extra spawn context (images: [#img_…]), not lane tasks."
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_COMM_SUMMARY_TOOL_CALLS,
                "description": "Maximum summary calls (default 10)."
            },
            "task_id": {
                "type": "string",
                "description": "Plan task (default automatic)."
            },
            "spawn_mode": {
                "type": "string",
                "enum": ["visible", "headless", "inline", "auto"],
                "description": "Override the configured mode only on user request."
            },
            "speed": {
                "type": "string", "enum": ["standard", "fast", "ultrafast"],
                "description": "User-requested speed. Faster modes require approval."
            },
            "profile": {
                "type": "string",
                "description": "scout, task, sonic or reviewer."
            },
            "modes": {"type": "array", "items": {"type": "string"}, "description": "Skills to pin."},
            "tools": {"type": "array", "items": {"type": "string"}, "description": "Tool allowlist (names or mcp scopes)."},
            "spawn": {
                "type": "object", "description": "Omit for a leaf worker.",
                "required": ["depth", "max_agents"], "additionalProperties": false,
                "properties": {
                    "depth": {"type": "integer", "minimum": 1, "maximum": 2},
                    "max_agents": {"type": "integer", "minimum": 1, "maximum": 999},
                    "profiles": {"type": "array", "items": {"type": "string"}},
                    "models": {"type": "array", "items": {"type": "string"}}
                }
            },
            "requests": {"type": "integer", "minimum": 0, "description": "Extra provider requests."},
            "tool_calls": {"type": "integer", "minimum": 0, "description": "Extra tool calls."},
            "runtime_secs": {"type": "integer", "minimum": 0, "description": "Extra seconds."},
            "request_id": {"type": "string", "description": "Required for grant_budget and deny_budget."},
            "reason": {"type": "string", "description": "Required for request_budget and deny_budget."},
            "remaining_work": {"type": "string", "description": "Required work summary for request_budget."},
            "limits": {
                "type": "object", "description": "Resource caps.", "additionalProperties": false,
                "properties": {
                    "requests": {"type": "integer", "minimum": 0},
                    "runtime_secs": {"type": "integer", "minimum": 0},
                    "tool_calls": {"type": "integer", "minimum": 0},
                    "cost_usd_milli": {"type": "integer", "minimum": 0},
                    "context_tokens": {"type": "integer", "minimum": 0}
                }
            },
            "session_ids": {
                "type": "array",
                "items": {"type": "string"}
            },
            "mode": {
                "type": "string",
                "enum": ["all", "any"],
                "description": "Only for await_members. Not a summary scope."
            },
            "target_status": {
                "type": "array",
                "items": {"type": "string"},
                "description": "await_members; defaults to ready/completed/stopped/failed."
            },
            "timeout_minutes": {
                "type": "integer",
                "minimum": 1,
                "description": "await_members; returned ID can be used in todo.waiting_on."
            },
            "notify": {
                "type": "boolean",
                "description": "await_members: default true."
            },
            "force": {
                "type": "boolean",
                "description": "stop: allow stopping non-owned/user-created sessions; default false."
            },
            "wake": {
                "type": "boolean",
                "description": "Wake on message/await completion; default true."
            },
            "delivery": {
                "type": "string",
                "enum": ["notify", "interrupt", "wake"]
            },
        }
    });

    // Advertise one spelling per capability. target_session and
    // initial_message remain accepted by execute for older callers.
    // required_spawn_label checks spawn's conditional requirement locally,
    // before dispatch, without repeating the action enum in schema branches.

    apply_swarm_model_policy(&mut schema, &crate::config::config().agents);
    schema
}
