# jcode-mcp-bridge

Minimal local stdio MCP (JSON-RPC 2.0) server that bridges MCP clients (such as Antigravity) to the local Jcode harness daemon via `jcode --no-update api-bridge --stdio` (or `JCODE_API_SOCKET` when explicitly set).

## Guardrail Disclaimer

`--allowed-root`, `read_only`, and `tool_allowlist` are **operational guardrails**, **NOT** an OS security sandbox. They prevent accidental workspace escape or unintended write tools, but they do not isolate the host OS, filesystem permissions, or subprocess execution.

## CLI Options

```
jcode-mcp-bridge \
  --allowed-root /path/to/repo-a \
  --allowed-root /path/to/repo-b \
  --jcode-bin /path/to/jcode \
  --state-file ~/.jcode/antigravity-mcp-tasks.json
```

- `--allowed-root <path>` (repeatable): Canonicalized root directories allowed for `working_dir` in `jcode_submit_task`.
- `--jcode-bin <path>` (optional): Path to the `jcode` binary (defaults to `$HOME/.local/bin/jcode` if present, otherwise `jcode` on `PATH`). Ignored when `JCODE_API_SOCKET` is set.
- `--state-file <path>` (optional): Path to the `0600` JSON task-identity index (defaults to `~/.jcode/antigravity-mcp-tasks.json`).

## Tools

1. `jcode_list_sessions(limit?, include_archived?)`
2. `jcode_list_models(session_id?)`
3. `jcode_submit_task(task_id, prompt, session_id?, working_dir?, model?, reasoning_effort?, read_only?, tool_allowlist?, wait_seconds?)`
4. `jcode_get_task(task_id?, session_id?, wait_seconds?)`
5. `jcode_control_task(task_id, action: "steer"|"queue"|"cancel"|"force_stop", message?, urgent?)`
6. `jcode_respond(task_id, kind: "ask"|"routing_gate", request_id?, revision?, answers?, decline?, gate_id?, choice?)`

## Task Identity & Safety

- Persists only minimal task identity metadata in a `0600` state file (`task_id -> {session_id, pre_submit_msg_count, submitted, prompt_sha256, created_at_ms}`); no mirrored live state and no credentials.
- Serializes claims with an in-process mutex + OS file lock (`<state_file>.lock`) and atomic temp-file rename writes.
- Subscribes to events before `SendMessage` and awaits `MessageAccepted` before flipping `submitted=true`. If a crash occurs beforehand, retries inspect `get_history` message count vs `pre_submit_msg_count` and explicitly report `ambiguous_submit` instead of resubmitting or falsely claiming `idle`.
- Never auto-approves `AskRequest`, `RoutingGate`, or `PermissionRequest`; surfaces them as `state: "waiting_user"` with full payload for human resolution via `jcode_respond`.
