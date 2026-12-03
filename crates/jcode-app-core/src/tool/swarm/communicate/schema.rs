use super::{ADVERTISED_SWARM_ACTIONS, apply_swarm_model_policy};
use crate::protocol::MAX_COMM_SUMMARY_TOOL_CALLS;
use serde_json::{Value, json};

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
                "description": "to_session, then channel. Else DM parent/coordinator or broadcast as coordinator."
            },
            "tldr": {
                "type": "string",
                "description": "Summary under ~120 chars; auto-derived if omitted."
            },
            "to_session": {
                "type": "string",
                "description": "ID/unique name. Optional for message. summary needs exact same-swarm ID from list."
            },
            "effort": {
                "type": "string",
                "description": "Reasoning effort for set_model, within configured caps."
            },
            "to_swarm": {
                "type": "string",
                "description": "Swarm ID/label; targets to_session or its coordinator."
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
                "description": "Spawn lane phase; defaults to active phase."
            },
            "working_dir": {
                "type": "string",
                "description": "Spawn working directory override. Omit to inherit the requesting session's working directory."
            },
            "prompt": {
                "type": "string",
                "description": "Extra spawn context, not lane tasks."
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_COMM_SUMMARY_TOOL_CALLS,
                "description": "Maximum summary calls (default 10)."
            },
            "task_id": {
                "type": "string",
                "description": "Plan task; auto-selected if omitted."
            },
            "spawn_mode": {
                "type": "string",
                "enum": ["visible", "headless", "inline", "auto"],
                "description": "Omit to use the user's configured mode. Set only when the user asks for one."
            },
            "speed": {
                "type": "string", "enum": ["standard", "fast", "ultrafast"],
                "description": "Worker speed. Set only on user request. Faster modes require owner approval."
            },
            "profile": {
                "type": "string",
                "description": "scout, task, sonic or reviewer."
            },
            "modes": {"type": "array", "items": {"type": "string"}, "description": "Pin skills before the worker's first turn."},
            "tools": {"type": "array", "items": {"type": "string"}, "description": "Worker allowlist: names, mcp, mcp__server, or mcp__server__tool."},
            "spawn": {
                "type": "object", "description": "Delegated spawning. Omit for a leaf worker.",
                "required": ["depth", "max_agents"], "additionalProperties": false,
                "properties": {
                    "depth": {"type": "integer", "minimum": 1, "maximum": 2},
                    "max_agents": {"type": "integer", "minimum": 1, "maximum": 999},
                    "profiles": {"type": "array", "items": {"type": "string"}},
                    "models": {"type": "array", "items": {"type": "string"}}
                }
            },
            "limits": {
                "type": "object", "description": "Narrow worker resource limits.", "additionalProperties": false,
                "properties": {
                    "requests": {"type": "integer", "minimum": 0},
                    "runtime_secs": {"type": "integer", "minimum": 0},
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
