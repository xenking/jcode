# Swarm Architecture

Status: Largely implemented.

Swarm mode (`/effort swarm`) does not change the system prompt. It appends
"Use swarms to get things done in parallel." to each user message and runs the
root at the configured `agents.swarm_root_effort`. The former deep task-graph
mode (`swarm-deep`, critique/verify gates, `task_graph`/`expand_node`/
`complete_node`/`inject_gap`) has been removed.

This document captures the swarm coordination design. It describes how agents
coordinate, plan, communicate, and integrate work with optional git worktrees.

## Goals

- Parallel work across many agents without locks.
- A comprehensive initial plan, but allowed to evolve as work progresses.
- Plan distribution is out-of-band (not stored in the repo).
- Swarm runtime state survives reloads and crash recovery via daemon snapshots.
- Explicit coordination via broadcast updates, DMs, and channels.
- Optional git worktrees used only when they make sense.
- Integration handled by worktree managers, not the coordinator.

## Roles

### Spawn grants

A user-started root is depth 0. By default it may spawn one generation. A worker
cannot spawn unless its parent supplied `spawn: { depth, max_agents }` when
creating it. `depth` is the number of generations below that worker. Each edge
spends one generation and one live slot. A worker's `max_agents` reservation is
taken from its parent's slots, including any further reservations. The swarm
still has an absolute live-member ceiling and the configured worker limit.

`swarm spawn` accepts `modes`, `profile`, `tools`, `spawn`, and `limits`. Modes
must resolve in the worker's checkout before it starts. The registry applies
the effective profile and allowlist even to direct, SDK, batch, and codemode
calls. `tools: []` allows no tools. `mcp`, `mcp__server`, and
`mcp__server__tool` address MCP at different scopes. A narrower scope confers no
MCP management authority. The daemon saves the effective grant, including
inherited exclusions, with the worker and publishes it in swarm status.

### Worker checkout isolation

Every explicit `swarm spawn` selects `isolation`:

- `shared` uses the spawner's directory, or an explicit `working_dir` override.
- `worktree` creates `wt/<name>` under `$JCODE_HOME/wt/<name>-<repo>` (normally
  `~/.jcode/wt`). The base is the local tracking ref for `origin`'s default
  branch, not the spawner's branch or uncommitted files. `working_dir` selects
  the source repository. A non-Git directory is refused. The daemon never
  deletes a worker's worktree or branch, including after stop or reload.
- `read-only` shares the selected directory. The worker's system prompt forbids
  changing the checkout, including through shell commands. `edit`, `write`,
  and `apply_patch` refuse mutations whose resolved destination is in the
  checkout. Scratch and temp reports outside it are allowed. Other tools and
  hooks work normally, including `bash` under the standard destructive-command
  gate. This is a working agreement with a file-tool guard, not a sandbox.

The spawn response and `swarm list` show the mode and working directory.
Older wire clients and automatic lane dispatch can omit `isolation`. They
retain the previous behavior, including the old nested checkout check.

To enable nesting, configure `[agents.nesting]`. `default_depth` defaults to 1.
`max_depth` limits what a root can request, up to the hard ceiling of 3. A root
request above `default_depth` requires approval from that root's attached owner.
Approval applies to that session only. It does not let an existing worker raise
its grant. Nested escalation is unsupported: a worker that asks for more depth
than its grant leaves is refused and must ask its parent for a deeper grant.
Without a nesting table there is no depth approval path.

Owner approvals (this depth card and premium worker spawns) are shown to and
answered by the owner's own UI only. That is the local TUI, verified as a
same-user Jcode build, or a local Desktop panel, verified as a same-user process
named `jcode-desktop-panel` or `jcode-desktop-private-seat`. Remote, paired, SDK
and other non-interactive clients cannot see or answer them. The owner accepted
that an agent driving Desktop through the `desktop` tool can therefore answer
these cards too, so that tool gets no extra restriction.

```toml
[agents.nesting]
default_depth = 1
max_depth = 3

[agents.nesting.level.1]
profiles = ["orchestrator"]
max_agents = 8
effort_cap = "high"
requests = 200

[agents.nesting.level.2]
profiles = ["task", "scout"]
max_agents = 4
requests = 120
```

A level can set `profiles`, `models`, `effort_cap`, `max_agents`, `requests`,
`tool_calls`, `runtime_secs`, `cost_usd`, and `context_tokens`. Unspecified fields inherit the
previous level. The daemon saves the model and effort ceiling in the effective
grant. Retuning, fallback, and resume cannot widen it. A spawn's `limits` field
expresses cost as `cost_usd_milli`. At a cost threshold, the next round includes
a reminder. At 150% it uses FinishNow, with a bounded closing window. Workers
without a native ledger still use that closing policy for provider requests.
With a native ledger, `limits.requests` is an exact dispatch cap. Zero grants
no request until a coordinator approves an extension. A context cap rejects an
over-cap estimate before provider dispatch. A level or explicit spawn limit of
zero is a limit, not a way to bypass a parent's cap.
A level `max_agents` of zero, or a spawn right with no agents, refuses the spawn
for good instead of queueing it until capacity frees.
Known cost is estimated from reported usage and route pricing, not a billing
guarantee. With a cost limit, unpriced previous usage blocks another request.
Each request is saved as unsettled before dispatch and settled when its usage is
booked. One still unsettled at the next round, because the daemon or the turn
stopped mid-flight, counts as unpriced. A provider that replays a request after
a mid-stream transport fault waits for the worker before it sends the replay.
The worker books the failed attempt and admits the replay exactly like a new
round, so a cost limit refuses the replay of an unpriced attempt. The unknown
cost rule applies in the closing window too.

### Worker budget extensions

```toml
[swarm]
worker_default_tool_calls = 600
worker_default_runtime_secs = 28800
worker_budget_retry_secs = 30
worker_budget_escalate_secs = 30
worker_budget_timeout_secs = 60
```

These defaults apply to new workers. Set either value to zero to make that
configured default unlimited. A level or parent's grant can still narrow it.
`runtime_secs` includes idle time but pauses while a budget request is pending.
An in-flight tool is not killed when a budget expires. The daemon refuses the
next non-reporting call, including through batch or codemode. The worker sees
one warning at 80% of its current budget and a `worker_budget_exhausted` error
at the limit. A grant rearms the warning.

The worker calls `swarm request_budget` with extra `tool_calls`, `runtime_secs`,
or `requests`, plus `reason` and `remaining_work`. At a native `limits.requests`
cap, the daemon submits the typed request on the worker's behalf before another
turn dispatch, including a mid-stream replay. It asks for enough to cover any
existing overrun and up to eight more rounds, capped at the current request
limit (one round for a zero limit). The coordinator can grant fewer rounds.
A grant resumes the pending work. A denial stops it with the coordinator's
reason and uses no additional provider request. The direct parent receives
the request even when idle with a client attached. The wake includes usage and
limits. `swarm status` and `swarm list` show budgets and pending request IDs for
visible workers. The coordinator uses `grant_budget` or `deny_budget` with
`to_session` and the exact `request_id`. Denial also requires a `reason`. An
attached person can decide through the Grant/Deny card. For provider-only
requests the card appears on escalation, giving the coordinator time to
decide first. Requests for tools or runtime show a card immediately.

An unanswered request gets one reminder. If it remains unanswered, or if the
coordinator becomes unavailable, the daemon redirects it to the swarm root
when that changes the recipient. The old request ID can no longer be used.
If the final window expires, the worker receives a denial with a timeout reason.

A grant cannot exceed the requested amount, the per-request ceiling (600 tool
calls, 28,800 seconds, and 600 provider requests), or a budgeted coordinator's
remaining authority. The coordinator's budget is debited when it delegates.
It cannot raise a worker's provider request cap above its own. Extensions do
not alter cost, context, tool allowlist, or spawn-depth limits.

The daemon records usage, pending requests and both decisions in its persistent
worker budget ledger. An approved worker continues with the same session and
history. A tool allowlist that excludes `swarm` prevents explicit budget tool
calls, not the daemon's notice that it has stopped at a provider request cap.

Budgets live only in the daemon's native ledger. A legacy `worker-budget`
`pre_tool` hook gets no special treatment: if one is still configured it runs
like any other hook, so remove it from `[hooks]`.
Workers without a native ledger keep the runtime limits in their original
spawn grant.

A worker with a native ledger may not write the ledger, `$JCODE_HOME/hooks/`
or `$JCODE_HOME/config.toml`. The guard reads where a call writes, not what
it says: `edit`, `write` and `apply_patch` are checked by resolved target
path, and `bash` by its redirect destinations and the operands of programs
that may write (`cp`, `tee`, `sed -i`, `sqlite3`, ...), after a literal `cd`.
A report, commit message or heredoc that only names these files is allowed.
This is a guard against mistakes, not a sandbox: a script that computes the
path at runtime is not seen.

After five minutes of work in a turn, a root with the `swarm` tool and fewer
than two active workers gets a one-time reminder at the next eligible tool
boundary. It asks whether independent tasks would benefit from parallel work
and how to balance them. It does not start workers or interrupt a tool. The
reminder appears as a system notice in live chat and restored history.

The spawn/parent edge is encoded by `report_back_to_session_id`: a child spawned
by `P` reports back to `P`. Walking that chain reconstructs ancestry and depth,
so each agent "owns" the subtree it spawned. An agent may stop any agent in its
own subtree (itself or a transitive descendant); `force=true` is still required
to stop sessions outside the requester's subtree (e.g. user-created peers).

Interrupting a coordinator cancels only its own turn. Workers keep running
and can still report back. To stop a worker, target it explicitly with
`swarm stop`.

When a mid-tree member leaves (stop, crash, disconnect, feature-off), its direct
children are reparented rather than orphaned: they attach to their live
grandparent, falling back to the current coordinator, else they become roots.
Session renames (resume) rewrite children's report-back edges to the new id.
This keeps ownership, stop permissions, subtree broadcast scope, and completion
report-back coherent across member churn.

The single per-swarm "coordinator" slot still exists, but only for shared,
swarm-level plan operations (propose/approve/assign/task-control on the one
shared plan). Only a root session claims that slot, and only when it is empty or
stale.

Nested owners coordinate their own subtree through spawn prompts, direct
messages, and stop. Only the assigned lane mirrors to the parent's todo list.
Lanes created for descendants stay in the orchestrator's own plan.
`plan_status` shows the subtree with each
session's todos, and `list` and `plan_status` show own and subtree usage. A deep
worker's ask is shown on the root client with the worker's path.
Plan/task operations on the shared plan
(`assign_task`, `assign_next`, `task_control`, `approve_plan`, `reject_plan`)
deliberately stay gated to the root coordinator because there is exactly one
`VersionedPlan` per `swarm_id`; allowing multiple coordinators to mutate it
concurrently would make the shared plan incoherent.

### Coordinator

- Owns the shared swarm-level plan: creates it, assigns scopes, approves updates.
- Reviews plan update proposals and broadcasts approved updates.
- Can issue plan updates directly when it discovers a plan issue.
- Decides if a git worktree is needed and groups agents per worktree.
- Holds the per-swarm coordinator slot for shared plan operations
  (propose/approve/assign/task-control). This is a root-session role, not a
  prerequisite for spawning.
- Does not perform merges or integration.

### Worktree Manager

- Owns a single worktree scope.
- Knows the full plan and the worktree scope.
- Coordinates work inside that worktree.
- Responsible for integration when that worktree scope is done.

### Agents

- Execute tasks in parallel.
- Receive their assigned todo lane, prepopulated and rendered before work starts.
  The existing lane is the source of truth and syncs only with that worker.
  The spawn `prompt` is optional extra context, so coordinators need not repeat
  lane tasks or details in a long prompt. A missing lane is created from the
  prompt or label. The spawn result confirms the lane and seeded item count.
- Propose plan updates when they discover issues or new requirements.
- Coordinate directly with other agents via DM or channels.
- Emit lifecycle events when they start, finish, or stop unexpectedly.
- Cannot spawn agents. Stopping agents outside their own subtree requires
  `force=true`.

## Agent Lifecycle States

- spawned: session created, not yet ready.
- ready: plan and scope received, waiting for work.
- running: actively executing a task or tool.
- blocked: cannot proceed (dependency, conflict, or missing info).
- completed: assigned scope done, waiting for new assignment.
- failed: unrecoverable error, needs coordinator decision.
- stopped: intentionally shut down by coordinator.
- crashed: unexpected exit (no clean shutdown).

## Agent Lifecycle Notifications

- Each agent emits a completion event when its assigned scope is done.
- Each agent emits a stop event when it cannot continue or exits unexpectedly.
- The coordinator receives these events and decides next steps (respawn, rescope,
  shutdown, or mark complete).
- Lifecycle updates drive the swarm info widget status indicators.

## Automatic Worker Output

- When an owned worker finishes a prompted turn, the server automatically forwards
  a bounded tail of its output to the owning coordinator. Workers do not need a
  reporting tool call, a special completion format, or a separate final-report DM.
- Automatic output delivery covers spawn prompts, assigned plan tasks, and explicit
  start/wake/resume/retry task-control runs. Lifecycle notifications still communicate
  failures and status changes independently of the captured output.
- Idle spawn-without-prompt sessions and user-created peers without a report-back
  owner do not create completion deliveries.
- Ordinary messages remain available for interactive coordination while work is
  underway. The legacy explicit reporting action is retained only for compatibility
  with old transcripts and scripts, and is not advertised to models.

## User Interaction

- The user primarily interacts with the coordinator.
- Other agents do not surface directly to the user unless the coordinator routes
  updates or requests.

## Plan Distribution and Updates

- Swarm plan is a server-level object scoped by `swarm_id` (not a session todo list).
- Session todos remain private to each session and are not used as swarm plan storage.
- Plan v1 is created/owned by the coordinator.
- Plan updates are proposed by agents and must be reviewed by the coordinator.
- Plan updates are propagated to plan participants, not every agent in the swarm.
- Plan participation is explicit (coordinator assignment/spawn policy or resync attach).
- The plan is not stored in a repo file.
- Agents can explicitly request plan attachment/resync when needed.

Plan update flow:

```mermaid
flowchart LR
  Agent[Agent] -->|propose update| Coordinator
  Coordinator -->|approve update| Plan[Swarm Plan]
  Coordinator -->|direct update| Plan
  Plan --> Participants[Plan Participants]
```

## Worktree Usage

- Worktrees are optional and used only when isolation helps (large refactors,
  risky changes, or divergent dependencies).
- Most work should remain in the main workspace unless a worktree is justified.
- Many agents can share a single worktree.
- Each worktree has a Worktree Manager who owns integration.
- Each worktree is assigned a logical `swarm_id` so communication, plan updates,
  and UI views span all worktrees in the same swarm.

Worktree grouping:

```mermaid
flowchart TB
  Coordinator --> Plan
  Plan --> A1[Agent 1]
  Plan --> A2[Agent 2]
  Plan --> A3[Agent 3]
  Plan --> A4[Agent 4]

  Coordinator --> WTM1[Worktree Manager 1]
  Coordinator --> WTM2[Worktree Manager 2]

  WTM1 --> WT1[Worktree Group 1]
  WT1 --> A1
  WT1 --> A2

  WTM2 --> WT2[Worktree Group 2]
  WT2 --> A3
  WT2 --> A4
```

Integration:

```mermaid
flowchart LR
  WTM1 -->|integrate| Integration[Integration Branch]
  WTM2 -->|integrate| Integration
  Integration --> Main[Main Branch]
```

## Communication

Explicit agent-to-agent communication is required for coordination and conflict
resolution. The system supports:

- Direct messages (DMs) - the preferred exception channel
- Subtree broadcast (reaches only the sender's spawned subtree; the swarm
  coordinator keeps whole-swarm reach as an escape hatch)
- Topic channels (group chats) - discouraged; prefer DMs
- Shared context keys (set/read/append) - discouraged; prefer the repo and
  typed node artifacts. Share notifications are subtree-scoped like broadcasts.
- Channel discovery and member inspection

All agents can send DMs and subtree broadcasts.

### Swarm labels and cross-swarm DMs

Each swarm can carry a short, human-readable label (`set_swarm_label`), unique
case-insensitively across swarms and persisted in
`~/.jcode/state/swarm-labels.json`. `list_swarms` returns the live swarm
directory: id, label, coordinator, member count, and which swarm is yours.

Cross-swarm communication is DM-only. `dm` (or `message`) with
`to_swarm=<label or id>` delivers to `to_session` inside that swarm, or to the
swarm's coordinator when `to_session` is omitted. The recipient sees
`Cross-swarm DM from <name> (swarm '<label>')` plus reply instructions.
Broadcasts, channels, and shared context never cross swarm boundaries, so one
swarm cannot flood another.

All inter-agent communication is delivered as notifications (DMs, channel messages,
broadcasts, plan updates, intent notices, and lifecycle events). Notifications are
queued as soft interrupts and injected into running agents at safe points, so
messages can be interleaved during a turn without starting a new turn.

Completed or idle agents do not resume automatically when notifications arrive.
They only resume when the coordinator assigns new work, explicitly starts or wakes an
assigned task, or respawns them. Recovery handoffs are explicit too: retry keeps the
same assignee, reassign moves work to another existing agent, replace swaps to a new
assignee after safe state checks, and salvage reassigns with preserved task-progress
context.

Status snapshot, summary read, and full context read are separate operations:

- Status snapshot: lock-free member metadata plus current processing/tool snapshot. This
  must stay available even while the target agent is busy.

- Summary read: short activity feed (tool calls with intent, brief results, and
  optionally exposed thoughts).
- Full context read: explicit, heavy read of an agent's full context and tool
  outputs. This should be used sparingly to avoid context bloat.

Communication topology:

```mermaid
flowchart LR
  A1[Agent 1] -->|DM| Comms[Comms Router]
  A2[Agent 2] -->|DM| Comms
  A3[Agent 3] -->|DM| Comms

  A1 -->|channel| Comms
  A2 -->|channel| Comms
  A3 -->|swarm| Comms

  Comms --> A1
  Comms --> A2
  Comms --> A3

  A1 --> Summary[Summary Feed]
  A2 --> Summary
  A3 --> Summary

  A1 --> Full[Full Context Store]
  A2 --> Full
  A3 --> Full
```

## UI (TUI)

Two real-time widgets accompany the swarm system: a swarm info widget and a plan
info widget. Both update continuously from event streams.

### Swarm info widget

- Graph view of agents, worktree managers, coordinator, and channels.
- Edges represent communication paths: DM, channel, and swarm broadcast.
- Nodes show status (idle, running, blocked) and current task or intent.
- Updates in real time based on communication events, lifecycle events, and tool intent events.

Swarm graph view:

```mermaid
flowchart LR
  Coord[Coordinator] -->|broadcast| A1[Agent 1]
  Coord -->|broadcast| A2[Agent 2]
  A1 -->|DM| A2
  A2 -->|channel:#parser| Chan[Channel]
  A1 -->|channel:#parser| Chan
  WTM[Worktree Manager] --> A1
  WTM --> A2
```

### Plan info widget

- Graph view of the task DAG with dependencies.
- Nodes show owner, scope, and status (queued, running, running_stale, done, blocked, failed).
- Checkpoints are shown as node badges or subnodes.
- Coordinators can inspect durable per-task progress, including assignment metadata, heartbeat age, and last checkpoint summary.
- Progress is visible through completed node count, critical path status, and persisted checkpoint/heartbeat data after reloads.
- Updates in real time from plan broadcasts and task status events.

Plan graph view:

```mermaid
flowchart TB
  T1[Define API] --> T2[Refactor Parser]
  T1 --> T3[Update Tests]
  T2 --> T4[Integrate]
  T3 --> T4
```

## File Touch and Intent

- File touch notifications are used for conflict detection.
- An optional short `intent` field on tool calls is planned to provide a
  preemptive summary of what a tool is trying to do.
- Intent should be brief and is used to build the summary activity feed.

## Conflict Handling (No Locks)

- The system is optimistic by default (no locks).
- Conflicts should prompt the involved agents to communicate directly.
- Coordination happens via DM or channel, not through the coordinator.

## Summary

This design emphasizes parallelism, explicit communication, and optional worktree
isolation. The coordinator is responsible for planning and plan updates; worktree
managers are responsible for integration; agents collaborate directly to resolve
conflicts.

## `ask` from a worker

A spawned worker runs its turns on the daemon with no attached client of its
own. Its `ask` is routed to a person, never to a model:

1. The question is registered once, keyed by its ask id, with the spawn chain
   above the worker (`report_back_to_session_id` ancestry: spawner first, root
   last). The worker's tool call parks on it and spends no tokens.
2. A first-level worker's card is shown on the nearest client in
   `[worker, root]`. A deeper worker's card is shown only on the root's
   client, never on an intermediate orchestrator session. It is an ordinary
   `ask_user_request`. The question text names the worker
   (`Worker "rabbit": ...`) when the card is shown away from it. When several
   clients are attached to that session all of them see it; the first answer
   wins and the others are dismissed. The client answers with
   `ask_user_response`, and the answer is the worker's ordinary `ask` tool
   result.
3. If no client is reachable the ask stays pending, with no timeout, and is shown
   as soon as a client attaches to a session that may show it. Nothing answers it
   for the owner: there is no recommended-option fallback and no escalation to a
   coordinator model. A card whose clients all go away moves to the next
   reachable client.

Stopping or removing the worker withdraws its pending asks and fails the tool
call as cancelled. A daemon reload or rollout exec interrupts the worker's turn;
the persisted interrupted call is replayed after restart and registers the ask
again, so it reappears on the first client that attaches. A plain stop and start
of the daemon does not resume workers (see the recovery rules), so their asks go
with them.
