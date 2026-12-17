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
                "description": if cfg!(feature = "federation-blobs") {
                    "Body; accepts [#img_…]. To explicitly share a file with a linked name@machine, add [#file:relative/path] from this session's working directory. With no target, workers DM their parent; coordinators broadcast."
                } else {
                    "Body; accepts [#img_…]. With no target, workers DM their parent; coordinators broadcast."
                }
            },
            "tldr": {
                "type": "string",
                "description": "~120 chars; auto if omitted."
            },
            "to_session": {
                "type": "string",
                "description": "Use ID or unique name from list, or name@machine for a linked remote session; summary needs one ID."
            },
            "effort": {
                "type": "string",
                "description": "set_model effort."
            },
            "to_swarm": {
                "type": "string",
                "description": "Cross-swarm ID/label from list_swarms."
            },
            "channel": {
                "type": "string"
            },
            "label": {
                "type": "string",
                "minLength": 1,
                "description": "Required todo lane for spawn."
            },
            "phase": {
                "type": "integer",
                "minimum": 1,
                "description": "spawn defaults to active."
            },
            "isolation": {
                "type": "string",
                "enum": ["shared", "worktree", "read-only"],
                "description": "spawn requires this."
            },
            "placement": {
                "type": "object",
                "description": "Run the worker on another daemon: {\"peer\":\"ai-core\",\"workspace\":\"/path/on/ai-core\"}. Requires limits for its budget; the other daemon must enroll this one.",
                "required": ["peer"],
                "additionalProperties": false,
                "properties": {
                    "peer": {"type": "string", "description": "64-hex daemon ID or a link label."},
                    "workspace": {"type": "string", "description": "Existing directory on that daemon; omitted creates a fresh one there."}
                }
            },
            "working_dir": {
                "type": "string",
                "description": "Spawn directory override; default is caller's directory."
            },
            "prompt": {
                "type": "string",
                "description": "Spawn brief; forward session images as [#img_…]."
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_COMM_SUMMARY_TOOL_CALLS,
                "description": "summary calls (default 10)."
            },
            "task_id": {
                "type": "string",
                "description": "Plan task; default auto."
            },
            "spawn_mode": {
                "type": "string",
                "enum": ["visible", "headless", "inline", "auto"],
                "description": "Override only on user request."
            },
            "speed": {
                "type": "string", "enum": ["standard", "fast", "ultrafast"],
                "description": "Faster speeds require approval."
            },
            "profile": {
                "type": "string",
                "description": "scout/map, task/implement, sonic/mechanical, reviewer/check."
            },
            "modes": {"type": "array", "items": {"type": "string"}, "description": "Skills to pin."},
            "tools": {"type": "array", "items": {"type": "string"}, "description": "Tool names or MCP scopes."},
            "tasks": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Spawn: ordered todos seeded into the worker's lane."
            },
            "spawn": {
                "type": "object", "description": "Omit for leaf workers.",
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
            "request_id": {"type": "string", "description": "grant_budget/deny_budget require this."},
            "reason": {"type": "string", "description": "request_budget/deny_budget require this."},
            "remaining_work": {"type": "string", "description": "request_budget requires this."},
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
                "description": "IDs for stop/status/await_members.",
                "type": "array",
                "items": {"type": "string"}
            },
            "mode": {
                "type": "string",
                "enum": ["all", "any"],
                "description": "await_members only."
            },
            "target_status": {
                "type": "array",
                "items": {"type": "string"},
                "description": "await_members defaults: ready/completed/stopped/failed."
            },
            "timeout_minutes": {
                "type": "integer",
                "minimum": 1,
                "description": "await_members returns ID for todo.waiting_on."
            },
            "notify": {
                "type": "boolean",
                "description": "await_members: default true."
            },
            "force": {
                "type": "boolean",
                "description": "Allow stopping non-owned/root sessions."
            },
            "wake": {
                "type": "boolean",
                "description": "Message/await wake; default true."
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
