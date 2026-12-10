# Skill suggestions and mode state

Two client features share one daemon-side model, **skill advice**:

1. **Skill suggestions.** After a user-driven turn completes, a cheap sidecar
   judge may propose one skill. The user can start it with one action, dismiss
   it, or mute suggestions for the session.
2. **Mode state.** A pinned mode that declares `states` reports its current
   state (its position in the mode's workflow). Clients show it next to the
   mode's icon.

Nothing here is ever written into the model's context or the session
transcript. Advice lives in its own per-session store, so the provider request
prefix (and its prompt cache) is byte-identical with or without a pending
suggestion. A suggestion reaches the model only when the user accepts it, and
then only through the normal skill-invocation path.

Nothing is hardcoded per mode. Behavior comes from skill frontmatter alone.

## Frontmatter

Both fields are optional and work for any skill. They only matter for skills
used as modes.

```markdown
---
name: flow-mode
description: A staged plan, build and verify workflow
mode: true
suggests: review-helper, test-helper
states:
  - plan | Planning | 📝
  - build | Building | 🔨
  - verify
---
```

### `suggests`

The skills this mode proposes while it is pinned. Accepts an inline comma list
(`suggests: a, b`), a flow sequence (`suggests: [a, b]`) or a block sequence
(one `- name` per line). Names that are not installed are ignored.

### `states`

The states this mode can be in, in workflow order. A YAML sequence, one item
per line, each `- <id> | <label> | <icon>`. Label and icon are optional: a
missing label falls back to the id. Inline lists (`states: [plan, build]`)
also work and give id-only states.

Both fields appear in the runtime skill listing (`skills` runtime command,
`data.skills[]`):

```json
{
  "name": "flow-mode",
  "description": "A staged plan, build and verify workflow",
  "icon": null,
  "mode": true,
  "suggests": ["review-helper", "test-helper"],
  "states": [
    {"id": "plan", "label": "Planning", "icon": "📝"},
    {"id": "build", "label": "Building", "icon": "🔨"},
    {"id": "verify", "label": "verify"}
  ]
}
```

`icon` is omitted from a state when the declaration has none.

## When the judge runs

- Only for sessions a user drives: turns started by a client message. Swarm
  workers, autonomous runs and daemon-started turns never run it.
- In the background after a turn completes, never during a turn, and never
  holding the session while it waits for the sidecar.
- Every `every_turns` completed turns (default 3), plus one extra run when the
  active task changed since the previous completed turn. The task is the todo
  plan title plus the active todo phase.
- Not at all when nothing could change: no candidates (or muted) and no pinned
  mode declares states.

A failed sidecar call or a malformed reply is logged and dropped. It never
reaches the user as an error.

### Candidates

- With pinned modes: only the skills those modes declare in `suggests`.
- With no pinned mode: the whole catalog, including skills hidden from the
  model by `disable-model-invocation` and including modes themselves.

Never proposed: a skill that is active or pinned, one already used this session
(pinned, invoked, loaded with `skill_manage`, or its `SKILL.md` read with the
`read` tool, matched against the installed skills' paths), or one the user
dismissed for the current task.

### Judge input and output

The judge sees a compact digest of the last four turns (user text, the final
assistant text truncated, tool names, questions the agent asked with the
options the user picked, and the skill files the agent read as
`<skill>/<file>`), the candidate names and descriptions, the pinned modes'
declared states, and the skills already used or dismissed. It is told to answer
`"skill": null` when the session already follows a candidate or the user just
chose it. It must answer with one JSON object:

```json
{"skill": "review-helper", "reason": "The parser is done and untested.", "confidence": 0.82, "state": "verify"}
```

`skill` and `state` may be `null`. A suggestion is shown only when `skill` is a
candidate and `confidence >= min_confidence`. A verdict without a usable skill
clears any older pending suggestion. The same skill proposed again keeps its id.

Each judge run writes one line to the daemon log at info level, without the
digest:

```text
Skill judge: session=session_abc trigger=cadence model=openai:<model> latency_ms=1712 input_tokens~830 output_tokens~38 candidates=5 skill=review-helper confidence=0.82 state=build result=shown
```

`trigger` is `cadence` or `task_change`. Token counts are estimates. `result`
is `shown`, or `dropped reason=<no_skill | not_a_candidate | muted |
below_threshold | already_used_or_dismissed | malformed_reply | sidecar_error |
store_error>`.

## Mode state resolution

For each pinned mode that declares `states`, in this order:

1. **Todo** (`source: "todo"`). The first match, compared case-insensitively
   with the state ids:
   1. an in-progress todo item whose name equals a state id;
   2. the lane (group) of an in-progress item, then the lane of open work in
      the active phase;
   3. the active phase (the first staged phase with open work), which answers
      to `N`, `phase N`, `phase-N` and `phaseN`.
2. **Judge** (`source: "judge"`). The state the judge last inferred, if it is
   one of the mode's declared ids.

A mode with no resolved state is omitted from `mode_states`. Todo changes push
a fresh snapshot right away; judge states update after a judge run.

## Configuration

```toml
[skill_suggestions]
enabled = true        # run the judge for user-driven sessions
every_turns = 3       # judge after every N completed turns; 0 disables the cadence
min_confidence = 0.6  # minimum judge confidence for a suggestion
# model = "..."       # sidecar model override; defaults to the memory sidecar model
```

`enabled = false` stops the judge. Mode states from todos keep working.

## Wire contract

Two transports carry the same payload: the daemon socket (TUI) and the harness
API (Desktop). The payload is a whole snapshot. Replace the previous copy on
every event, never merge.

### Payload: `SkillAdvice`

| Field | Type | Meaning |
| --- | --- | --- |
| `suggestion` | object or `null` | The pending suggestion. `null` when there is none or the session is muted. |
| `suggestion.id` | string | Opaque id, unique per suggestion. Dismissals name it. |
| `suggestion.skill` | string | Skill name, as typed after `/`. |
| `suggestion.reason` | string | One short sentence from the judge. May be empty. |
| `suggestion.is_mode` | bool | Whether the skill is a session mode. |
| `mode_states` | array | One entry per pinned mode with a resolved state, in pin order. |
| `mode_states[].mode` | string | Pinned mode (skill) name. |
| `mode_states[].state` | string | Declared state id. |
| `mode_states[].label` | string | Declared label, or the id. |
| `mode_states[].icon` | string, optional | Declared icon. Absent when none. |
| `mode_states[].source` | `"todo"` or `"judge"` | Where the state came from. |
| `muted` | bool | The user muted suggestions for this session. |

Clients must ignore unknown fields.

### Harness API event (Desktop)

Streamed without `reply_to`, for the attached session:

```json
{
  "v": 1,
  "ev": "skill_advice",
  "session_id": "session_abc",
  "suggestion": {
    "id": "sug-3",
    "skill": "review-helper",
    "reason": "The parser is done and untested.",
    "is_mode": false
  },
  "mode_states": [
    {"mode": "flow-mode", "state": "build", "label": "Building", "icon": "🔨", "source": "todo"}
  ],
  "muted": false
}
```

Nothing pending and no stateful mode:

```json
{"v": 1, "ev": "skill_advice", "session_id": "session_abc", "suggestion": null, "mode_states": [], "muted": false}
```

### Daemon socket event (TUI)

Same fields, tagged with `type`:

```json
{"type": "skill_advice", "session_id": "session_abc", "suggestion": null, "mode_states": [], "muted": false}
```

### When it is sent

- When a client attaches to an existing session (harness `attach_session`,
  daemon `subscribe` with `target_session_id`, or `resume_session`), right
  after the todo snapshot and before `history`.
- After every visible change: a judge result, a dismissal or mute, a pin change
  that resolves the suggestion, and any todo write that changes a mode state.
  Identical snapshots are not resent on the same connection.
- A brand-new session starts with the empty snapshot and gets no event until
  something changes.

A daemon that predates this feature never sends `skill_advice`. Treat its
absence as "nothing to show".

### Snapshot on request

The `skills` runtime command includes the same payload under
`data.skill_advice`. The `skill_suggestion` runtime command with no arguments
(or `["status"]`) returns it as `data` without changing anything.

### Dismiss and mute: `skill_suggestion` runtime command

| Args | Effect |
| --- | --- |
| `[]` or `["status"]` | Read only. |
| `["accept", "<id>"]` | Accept suggestion `<id>` and start a turn. See [Accept](#accept). |
| `["dismiss", "<id>"]` | Dismiss suggestion `<id>`. The skill is not proposed again for the current task. |
| `["dismiss", "<id>", "--mute"]` | Dismiss it and mute suggestions for the rest of the session. |
| `["mute"]` | Mute without naming a suggestion. |
| `["unmute"]` | Lift the mute. |

Everything except `accept` runs without the session lock, so it answers
during a running turn.
Dismissals and the mute persist with the session across client reconnects and
daemon reloads. A dismissal for an id that is no longer pending changes nothing
and reports `changed: false`.

Harness API request:

```json
{"v": 1, "id": 42, "req": "runtime_command", "session_id": "session_abc",
 "command": "skill_suggestion", "args": ["dismiss", "sug-3", "--mute"]}
```

Reply:

```json
{"v": 1, "reply_to": 42, "ev": "runtime_command_result", "session_id": "session_abc",
 "command": "skill_suggestion",
 "data": {"suggestion": null, "mode_states": [], "muted": true, "changed": true},
 "message": "Skill suggestions muted for this session."}
```

A `skill_advice` event with the new snapshot follows. Hide the row
immediately on the user's action. Do not wait for the event.

Daemon socket form:

```json
{"type": "runtime_command", "id": 42, "command": "skill_suggestion", "args": ["dismiss", "sug-3"]}
```

### Accept

`skill_suggestion accept <id>` is the one accept path for every client. Do
not send `/<skill>`, `mode --invoke-skill` or a message with `active_skill`
for a suggestion: those replace the pinned set with the one skill.

What the daemon does:

- **The skill is a mode** (`suggestion.is_mode`): it is appended to the
  pinned set. Every mode already pinned stays pinned, in order. The pinned
  modes are announced to the model the usual way.
- **Any other skill**: the pinned set is not touched. The skill's
  instructions go to the model once, as a user-role system reminder on the
  turn below, saying the skill applies to the current task and that the
  active modes stay in force. They are not re-sent on later turns and never
  appear in `pinned_skills`.
- In both cases the skill counts as used (it is never proposed again), the
  suggestion is cleared, a new `skill_advice` snapshot is pushed, the pinned
  modes' `mode_states` are unchanged, and **the daemon starts a turn itself**
  with the user message `Use /<skill> for the current task.` (for a mode:
  `Use the /<skill> mode for the current task.`). The client sends no
  message. The turn streams like any other, ending with `done` whose `id` is
  the request id of the accept command.
- Before the turn streams, every attached client (the one that accepted and
  any other window on the session) receives the turn's user message as the
  same event a message typed in another window produces: harness
  `{"ev": "peer_user_message", "session_id": "session_abc", "content": "Use /review-helper for the current task."}`
  (daemon socket: `{"type": "peer_user_message", "content": "..."}`). Show it
  as the user's message; the client that accepted has not shown it yet.

Harness API request:

```json
{"v": 1, "id": 43, "req": "runtime_command", "session_id": "session_abc",
 "command": "skill_suggestion", "args": ["accept", "sug-3"]}
```

Reply for a skill that is not a mode, with `flow-mode` pinned:

```json
{"v": 1, "reply_to": 43, "ev": "runtime_command_result", "session_id": "session_abc",
 "command": "skill_suggestion",
 "data": {"suggestion": null,
          "mode_states": [{"mode": "flow-mode", "state": "build", "label": "Building", "source": "judge"}],
          "muted": false, "changed": true,
          "accepted": {"skill": "review-helper", "is_mode": false},
          "pinned_skills": ["flow-mode"], "started": true},
 "message": "Running /review-helper for the current task."}
```

Reply for a mode (`lint-mode` joins `flow-mode`):

```json
{"v": 1, "reply_to": 44, "ev": "runtime_command_result", "session_id": "session_abc",
 "command": "skill_suggestion",
 "data": {"suggestion": null,
          "mode_states": [{"mode": "flow-mode", "state": "build", "label": "Building", "source": "judge"}],
          "muted": false, "changed": true,
          "accepted": {"skill": "lint-mode", "is_mode": true},
          "pinned_skills": ["flow-mode", "lint-mode"], "started": true},
 "message": "Pinned /lint-mode alongside the active modes."}
```

`pinned_skills` is the session's pinned set after the accept. Adopt it as the
client's pinned set and keep reporting its first entry (or nothing) as
`active_skill` on later messages, never the accepted plain skill.

An unknown or stale id (already accepted, dismissed or replaced) changes
nothing and starts no turn:

```json
{"v": 1, "reply_to": 45, "ev": "runtime_command_result", "session_id": "session_abc",
 "command": "skill_suggestion",
 "data": {"suggestion": null, "mode_states": [], "muted": false, "changed": false},
 "message": "That suggestion is no longer pending."}
```

Accept needs the session: while a turn is running it fails with an `error`
reply whose message starts with `Session is busy.` Keep the row and let the
user retry after the turn. Daemon socket form:

```json
{"type": "runtime_command", "id": 43, "command": "skill_suggestion", "args": ["accept", "sug-3"]}
```

The suggestion's `reason` is never sent to the model.

## TUI

- The suggestion is one row above the status line:
  `✦ try /review-helper skill · <reason>  alt+s`. The row never wraps. The
  reason is cut with an ellipsis first, and the key hint stays whole.
- `Alt+S` focuses the row. While focused: `Enter` sends `skill_suggestion
  accept` (the draft in the composer is kept), `d` dismisses, `m` dismisses
  and mutes, and `Esc` (or any other key) returns to the composer.
- The status line shows the active mode's state after its name, for example
  `mode: flow-mode › 🔨 Building`, when there is room. Otherwise only the mode
  name is shown.
