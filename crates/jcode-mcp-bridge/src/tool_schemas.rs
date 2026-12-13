use serde_json::{Value, json};

/// MCP tool catalog (6 tools).
pub fn tool_schemas() -> Value {
    json!([
        {
            "name": "jcode_list_sessions",
            "description": "List persisted/live Jcode sessions visible to the local runtime.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "description": "Maximum number of newest sessions to return." },
                    "include_archived": { "type": "boolean", "description": "Include archived sessions (default false)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "jcode_list_models",
            "description": "List available Jcode model routes (draft catalog if session_id is omitted, or session-scoped runtime info/models).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Optional existing Jcode session ID." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "jcode_submit_task",
            "description": "Idempotently submit a task to Jcode keyed by task_id (reconnecting without duplication on retry). NOTE: --allowed-root working_dir validation, read_only, and tool_allowlist are operational guardrails, NOT an OS security sandbox. Never auto-approves AskRequest or RoutingGate prompts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Caller-chosen idempotency key for this task." },
                    "prompt": { "type": "string", "description": "Prompt text to send to Jcode." },
                    "session_id": { "type": "string", "description": "Optional existing session ID to continue; creates a new session if omitted." },
                    "working_dir": { "type": "string", "description": "Working directory for a new session (must be inside --allowed-root)." },
                    "model": { "type": "string", "description": "Optional model route ID from jcode_list_models." },
                    "reasoning_effort": { "type": "string", "description": "Optional reasoning effort level (e.g. low, medium, high)." },
                    "read_only": { "type": "boolean", "description": "Restrict a new session to read-only inspection tools (guardrail only, not an OS sandbox)." },
                    "tool_allowlist": { "type": "array", "items": { "type": "string" }, "description": "Explicit tool names allowed for the session (guardrail only, not an OS sandbox)." },
                    "wait_seconds": { "type": "number", "minimum": 0, "maximum": 300, "description": "Optional seconds to wait for completion or user gate before returning (default 0)." }
                },
                "required": ["task_id", "prompt"],
                "additionalProperties": false
            }
        },
        {
            "name": "jcode_get_task",
            "description": "Inspect or wait on a Jcode task/session, surfacing completed results, waiting_user gates (AskRequest/RoutingGate), ambiguous_submit, or unknown_completion honestly.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Task ID previously submitted via jcode_submit_task." },
                    "session_id": { "type": "string", "description": "Direct Jcode session ID (used if task_id is omitted)." },
                    "wait_seconds": { "type": "number", "minimum": 0, "maximum": 300, "description": "Optional seconds to wait while active before returning (default 0)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "jcode_control_task",
            "description": "Control an active Jcode task: steer (soft_interrupt), queue (persistent queue), cancel, or force_stop.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Task ID to control." },
                    "action": { "type": "string", "enum": ["steer", "queue", "cancel", "force_stop"], "description": "Control action to execute." },
                    "message": { "type": "string", "description": "Message text (required for steer and queue)." },
                    "urgent": { "type": "boolean", "description": "For steer: inject urgently between tool calls." }
                },
                "required": ["task_id", "action"],
                "additionalProperties": false
            }
        },
        {
            "name": "jcode_respond",
            "description": "Submit an explicit human response to a pending AskRequest or RoutingGate surfaced with state='waiting_user'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Task ID waiting on user input." },
                    "kind": { "type": "string", "enum": ["ask", "routing_gate"], "description": "Type of pending user prompt." },
                    "request_id": { "type": "string", "description": "For kind='ask': the AskRequest request_id." },
                    "revision": { "type": "integer", "minimum": 0, "description": "For kind='ask': optional revision echoed from AskRequest." },
                    "answers": { "type": "array", "description": "For kind='ask': positional list of AskAnswer objects ({selected, other?, comments?}) or plain strings." },
                    "decline": { "type": "boolean", "description": "For kind='ask': decline/dismiss the ask prompt." },
                    "gate_id": { "type": "string", "description": "For kind='routing_gate': the RoutingGate gate_id." },
                    "choice": { "type": "object", "description": "For kind='routing_gate': RoutingGateChoice object (e.g. {kind:'switch', account:'...'}, {kind:'wait'}, {kind:'cancel'})." }
                },
                "required": ["task_id", "kind"],
                "additionalProperties": false
            }
        }
    ])
}
