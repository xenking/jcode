# Harness details

## Turn outcome and stdio cleanup

A bridge advertising `turn_outcome` includes `success` in `turn_done`. Natural
completion emits `true`. An abnormal stop emits `false` and `stop_reason` (the
same enum as `turn_stopped.reason`). Older bridges can omit both fields: use
their earlier `turn_stopped` and `error` events rather than assuming success.
Losing the transport is not a successful completion.

For jobs that own a temporary session, launch `jcode api-bridge --stdio
--cleanup-on-eof`, create a session on the fresh connection, and wait for
`attached` before submitting work. Closing stdin then requests cancellation
if work is pending and archives the session. Archiving is reversible, not
deletion. Plain `--stdio` does not request this cleanup. Explicit attachment,
detach, fork, transfer, or a switch of session relinquishes cleanup ownership.
This option does not reclaim an already lost daemon connection or kill a daemon.

## Persistent reasoning

`persistent_turn` describes the effective mode of a turn that requested
Persistent. It is a live, session-scoped event available at Standard speed
as well as at higher tiers. It may repeat as the turn makes provider calls.
The `state` is either `{"mode":"persistent","started_at":"…","deadline":"…"}`
(UTC RFC 3339 timestamps) or `{"mode":"fell_back_to_max"}`. A fallback
does not change the session's selected effort. Stop the timer on fallback or
turn completion. The event is not replayed from history on attach, and older
runtimes do not emit it. Explicit Max does not emit this event.

## Session follow-up policy

With the `session_followup_policy` capability, a fresh connection can send
`create_session` with all three booleans in `followup_policy`:

```json
{"v":1,"id":2,"req":"create_session","followup_policy":{"todo_reminders":false,"auto_poke":false,"todo_gate_digest":false}}
```

- `todo_reminders` controls in-turn prompts to start a todo plan.
- `auto_poke` controls daemon follow-ups when work is left open. `/poke on`
  and `/poke off` change this switch without replacing the other two.
- `todo_gate_digest` controls end-of-turn quality reviews, including validation
  and the weak-point digest. These reviews also require auto-poke.

Without an override, the daemon uses `[features]` defaults: `todo_reminders =
true`, `auto_poke = true`, and `todo_gate_digest = false`. The explicit policy
persists across attach and daemon restart. It does not disable the todo tool or
display-only completion reports.

On an attached session, even during a turn, read the effective policy with
`runtime_command`, `command: "followup_policy"`, and no `args`. To replace it,
wait until the session is idle and send one argument containing a JSON object
with all three booleans. `runtime_command_result.data` returns the effective
policy. Use the attached session's ID in `session_id`.

## Session subprocess environment

Clients can replace the current session's subprocess environment overrides using
`SetSessionEnv` (or the SDK's `setSessionEnv` / `set_session_env` helper). The map
replaces, rather than merges with, previous overrides. An empty map clears it.
Keys must be nonempty and contain neither `=` nor NUL, values cannot contain NUL,
and `JCODE_*` keys are reserved (case-insensitively).

These overrides apply to session-owned Bash subprocess launches, including queued
background launches. Each accepted job keeps its own snapshot. Updating or
clearing a session's map does not alter already accepted jobs or running
processes. Overrides do not mutate the daemon's process environment. They are
not a general override of provider authentication/configuration, shared MCP
servers, or unrelated daemon services.

Forks, transfers, and swarm children receive independent copies of their parent's
current overrides. Subsequent parent updates do not update existing children.
Clearing conversation history carries overrides to the replacement session ID.
Attaching an existing session uses that target's overrides, never the temporary
connecting session's map.
Session teardown removes the live registry entry, not environment copies already
held by running jobs. Independent sessions do not receive another session's map.

**Overrides are ephemeral and are explicitly lost on daemon restart or reload.**
They are not saved in session JSON, journals, reload recovery, or conversation
history. Loading a saved session does not restore them. Clients must reapply
overrides before submitting resumed work, including after reconnecting to a
restarted daemon. Automatic recovery may run without them: this feature adds no
fail-closed recovery barrier and must not be treated as one.

The ACP adapter defaults to `jcode acp --session-env none`, which leaves session
overrides unchanged. `jcode acp --session-env inherit` or
`JCODE_ACP_SESSION_ENV=inherit` replaces the overrides with the ACP process's own
environment after each `session/new`, `session/load`, or `session/resume`
subscription, before the request succeeds. The adapter drops `JCODE_*` keys
case-insensitively and names that are empty or contain `=` or NUL. Environment
names and values must be UTF-8, and values cannot contain NUL. An invalid value,
daemon rejection, or disconnect fails session setup instead of proceeding without
the requested environment. An explicit `--session-env` flag takes precedence over
the environment variable.

ACP automatically reconnects session connections after a daemon restart or
reload, starting a stopped daemon through the normal daemon-start path. It
re-attaches the same session ID and, with `--session-env inherit`, re-applies the
original environment snapshot before sending more work. It also restores a model
selected with `--model`, `session/set_config_option`, or `/model`. Loading or
resuming another session still keeps that session's saved model.

Reconnect attempts use exponential backoff from 100 ms up to 5 seconds, with a
120-second total deadline that includes attachment and environment/model setup.
A turn interrupted by a disconnect or reload returns an ACP error and is not
replayed. If reconnecting times out, waiting requests fail with a reconnect error.
The ACP process stays alive and the next request starts a new reconnect attempt.

For `session/new`, an explicit ACP `--model` selects the session's model even
when the daemon is already running. A bare model uses `--provider-profile` or an
explicit non-`auto` `--provider` as its route. An explicitly routed model such as
`openai:gpt-5.5` keeps its route. The adapter waits for model confirmation and fails
session setup if the daemon rejects the model. `session/load` and `session/resume`
keep the existing session's model instead of applying the ACP launch model.

This is environment isolation, not a security sandbox or secret-redaction system.
The registry does not intentionally log or persist values, but a command can print
its environment into tool output, write it to disk, or transmit it elsewhere.
Subprocesses inherit ordinary daemon environment variables unless overridden,
and OS process inspection or another program running as the same user may expose
secrets. Only supply credentials to trusted commands and trusted child agents.

## ACP session MCP servers

On macOS and Linux, `jcode acp` accepts `mcpServers` on `session/new`,
`session/load`, and `session/resume`. The adapter supports stdio, Streamable
HTTP, and legacy SSE. Stdio servers receive the requested arguments and
environment and run in the session's working directory. Remote servers use the
headers from the request, not credentials saved by `jcode mcp login`.

Client-provided servers use the session's configured MCP tool exposure mode.
Jcode does not save their definitions or cache their tool schemas on disk.
Closing the session or losing its daemon connection releases the servers.
If the adapter reconnects, it reinstalls the servers before the next turn.
Only pass trusted stdio commands and endpoints.

## Session tool HTTP proxies

`SetSessionEnv` also controls proxy routing for session-owned `webfetch` and all
local `websearch` engines: DuckDuckGo, Bing (HTML and API), SearXNG, custom HTTP
backends, and Kagi. This does not change API-key or endpoint resolution, which
still uses the existing tool configuration and daemon environment.

Recognized keys are `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, and `NO_PROXY`, plus
their lowercase aliases. Each exact key resolves from the session first, then
the daemon environment. Reqwest's uppercase-first alias precedence is applied
after that layering. Consequently a lowercase session alias does not override an
inherited uppercase alias. Scheme-specific proxies take precedence over
`ALL_PROXY`. Empty scheme-specific values fall back to `ALL_PROXY`, while an
empty uppercase alias still masks its lowercase alias. `NO_PROXY` retains
reqwest's host/domain/IP/CIDR/wildcard matching. Setting only `NO_PROXY` preserves
the inherited proxies for other hosts. As in the current reqwest system matcher,
CGI mode (`REQUEST_METHOD` present) disables proxy routing.

No proxy keys, or clearing the session map, restores the original daemon-client
behavior. Otherwise each tool invocation selects immutable effective proxy
settings before making requests. Updates affect only new invocations, not an
in-flight response, redirects, or a search invocation's fallback engines. The
existing user agents, connection/pool settings, fetch timeout overrides, and
custom/Kagi redirect and timeout policies are preserved. Invalid proxy settings
fail closed with a redacted error, never silently retry via daemon credentials.
Reqwest's existing redirect authentication behavior is unchanged: a cross-host
plain-HTTP redirect strips `Proxy-Authorization`, although it keeps the selected
proxy route. HTTPS CONNECT authentication and same-host redirects retain the
selected proxy credentials. Proxies requiring authentication on every redirected
plain-HTTP hop may reject that cross-host hop.

Clients share connection pools by effective proxy configuration and HTTP policy,
not session ID. The process-wide LRU holds at most 32 configurations/policies.
Replacement, inheritance, clearing, and session teardown remove cached clients
whose effective configuration is no longer referenced by any live session.
In-flight client clones survive eviction and cleanup. Proxy cache debug output
and transport errors do not expose proxy credentials or retain unsafe error
source chains. The ephemeral environment registry is still not a sandbox.

Provider/model requests (including provider-native web search) and daemon-internal
updates, telemetry, usage, authentication refresh, and catalogs remain on daemon
configuration. OpenAI's raw WebSocket transport is unchanged and does not gain
HTTP proxy support here. Remote HTTP/SSE MCP clients also remain daemon-scoped.
Stdio MCP servers are shared/pool-scoped processes inheriting daemon environment,
not per-session overrides. Do not use session credentials to configure shared MCP
servers without a separate per-session transport/process isolation design.

## Session context ceilings

The harness API supports a persistent compaction ceiling for each session:

```json
{"v":1,"id":42,"req":"set_context_cap","session_id":"session-id","max_context_tokens":600000}
```

The reply reports both the normalized override and the effective budget:

```json
{"v":1,"reply_to":42,"ev":"context_cap_changed","session_id":"session-id","max_context_tokens":600000,"effective_budget":600000}
```

The effective budget is the smaller of the model's context window and the session
ceiling. If no session ceiling is set, `[compaction] max_context_tokens` supplies
the ceiling instead. A global value of `0` means the model window is uncapped.
A session override replaces the global ceiling, so it can raise or lower it, but
can never exceed the model window.

Pass `0` or `null` to clear an override and return to the current global default.
Overrides are isolated between sessions, saved with the session, and restored on
resume after a daemon restart. Older sessions without this field inherit the
global default. Model changes recalculate the budget without discarding the
override.

Changes requested during a running turn wait for the session lock without blocking
the connection's request reader. Lowering the ceiling does not interrupt the
active request or immediately rewrite the transcript. Existing compaction
thresholds apply to subsequent requests. Use `compact` to request compaction
explicitly. The ceiling is a compaction budget, not an exact outbound token limit.

Rust SDK: `client.set_context_cap(session_id, Some(600_000))`.
TypeScript SDK: `await client.setContextCap(sessionId, 600_000)`.
Both return the effective budget. Live `token_usage` events also carry an optional
`effective_budget` from the daemon, allowing clients to render a context meter
without treating the model's full window as the active compaction budget.

### Reading bridge usage events

`token_usage` is a snapshot of the latest **provider request**, not a delta or a
running turn total. One turn can make several requests as it uses tools. Replace
live counters rather than summing events: providers may revise their counts while
streaming. Older daemons may also repeat the last snapshot at completion.

A remote agent may report only its final provider response. Its `token_usage`
can include a valid price for **that response**. It does not cover earlier
requests in the remote loop, so history omits the turn's token and cost totals.

Cache counters are provider-specific. OpenAI includes cache reads in `input`,
while Anthropic reports reads and writes separately. `cache_write_ttls`, when
present, splits `cache_creation_input` into `five_minutes` and `one_hour` token
counts. Do not add those counts to the write total. Missing counters are unknown,
not zero. If write prices differ by TTL, an aggregate alone is not enough to
price those writes.

From bridge v1.17, `prompt_tokens` is the full prompt for this request,
including reads and writes exactly once. Prefer it to inferring the transport
from a model name. Optional `pricing` describes the same snapshot:

- `{"status":"metered","nanos":"0"}` is an explicit zero estimate. Nanos are
  billionths of one US dollar, encoded as a decimal string on the **public
  bridge** and in TypeScript, and exposed as a `u64` in Rust.
- `{"status":"unpriced"}` means the provider reported no usable price.
- `{"status":"partial"}` means the snapshot is incomplete or ambiguous.
  Required numeric fields can contain zero placeholders. Do not price them.

An absent price is not zero. This is an API-equivalent estimate, not a
subscription bill, provider-reported USD, or an instruction to update a ledger.
The final receipt can arrive after the text ends. Both SDKs replace the latest
request's usage, including a terminal partial snapshot. In history,
`response_stats.prompt_tokens` and `response_stats.metered_cost_nanos` are
independent turn **totals**. Each requires complete, non-overflowing coverage
of its metric across all recorded assistant rounds.

By default v1 uses numeric `input` and `output` on `token_usage`, whereas
`tool_done.output` is text. Dispatch on `ev` before decoding event-specific
fields. Raw JSON clients that need distinct field names can send
`"named_token_usage":true` in `hello`. If `hello_ok.capabilities` includes
`named_token_usage`, usage frames use `input_tokens` and `output_tokens`
**instead of** `input` and `output`. Tool events remain unchanged. With an
older bridge, fall back to decoding by `ev`.

## Session compaction threshold

`set_compaction_threshold` overrides the reactive compaction trigger for one session:

```json
{"v":1,"id":43,"req":"set_compaction_threshold","session_id":"session-id","threshold_tokens":150000}
{"v":1,"reply_to":43,"ev":"compaction_threshold_changed","session_id":"session-id","threshold_tokens":150000,"effective_threshold":150000}
```

The override replaces both the configured `reactive_threshold` ratio and
`reactive_threshold_tokens`; the effective threshold is the override clamped to
the session's effective budget (minimum 1). `effective_threshold` is `null` when
the session is not in reactive compaction mode. Pass `0` or `null` to clear.
The value is saved with the session. Rust: `client.set_compaction_threshold(id, Some(150_000))`;
TypeScript: `await client.setCompactionThreshold(id, 150_000)`.

## Agent names and DMs

A daemon advertising `agent_messages_v1` lets a client that drives sessions
(an embedder such as OpenRig) treat them as swarm members:

- `set_agent_name {session_id, name}` names the attached session. The name is
  one token of letters, digits and `@._-` (at most 64 characters), unique among
  live sessions, and persisted with the session. DMs the session sends are
  signed with it, and other sessions can address it by name.
- `send_agent_message {session_id, to_session, message, tldr?}` sends a swarm DM
  from the attached session, exactly as its own swarm tool would. The recipient
  gets `agent_message` (a system entry, not a user prompt) and is woken, or the
  DM joins its running turn. The reply is `agent_message_sent {queued}`.
  `queued: true` means jcode kept the DM for a cold, large recipient's next turn
  because waking it was not approved.
  With `agent_messages_recipient_swarm_v1`, `recipient_swarm: true` selects the
  swarm of `to_session`, which must be an exact live session ID. It applies the
  same visibility rules as an explicit cross-swarm DM. Without that flag,
  ordinary DM routing is unchanged.

Related behaviour a driving client can rely on: a `queue_prompt` lifts an
earlier Stop the way `send_message` does; a first `attach_session` that names
no loadable session answers an error and keeps the connection; and a
`send_message` refused because a turn is already running is answered as an
`invalid_request` reply to that request (after its `message_accepted`), while
the running turn keeps its own `turn_done`. A shared daemon spawned or reloaded
by a client never inherits that client's `OPENRIG_*`, `RIGGED_*` or
`JCODE_SEAT_*` variables; sessions get theirs through `set_session_env`.

## Live ask cards

A daemon advertising `ask_live_cards` sends `ask_request` snapshots with a
`revision` and optional native applet `body`. Upsert by `request_id`. Show
only the latest snapshot and include its `revision` in `ask_response.response`,
including when declining. `ask_revision_changed` leaves the card pending.
`ask_not_pending` means the answer cannot be retried. `ask_closed` still removes
the card and carries the message for the user. Reattach replays the current snapshot.

## Account routing

A daemon that advertises the `routing_v1` capability (harness API minor 24) carries
account routing: which credential serves a session, a spending-limit gate that
holds a turn until a person answers, human intents, and a settings view. Clients
that do not know these events ignore them.

Events, all scoped by `session_id`:

```json
{"v":1,"ev":"routing_decision","session_id":"s1","account":"claude:team","reason":"priority 1","warnings":["budget hf-month $45.00 of $50.00"],"pending":"claude:spare"}
{"v":1,"ev":"routing_gate","session_id":"s1","gate_id":"g1","reason":"claude:team reached its 5h limit","options":[{"kind":"switch","account":"claude:spare","detail":"40% used"},{"kind":"wait_until","resets_at":1900000000},{"kind":"ack","account":"claude:team"}]}
{"v":1,"ev":"routing_gate_closed","session_id":"s1","gate_id":"g1"}
```

`routing_decision` names the account for the next turn. `pending` is the account a
warm session moves to at its next cache-cold seam, so a header chip can show the
intended move. `warnings` and `pending` are omitted when empty. A gate holds the
turn until `routing_gate_answer` arrives. `routing_gate_closed` follows every
answer, from any attached client, and also an abandoned gate: close the matching
card.

Requests:

```json
{"v":1,"id":7,"req":"routing_gate_answer","session_id":"s1","gate_id":"g1","choice":{"kind":"switch","account":"claude:spare"}}
{"v":1,"id":8,"req":"routing_intent","session_id":"s1","action":{"action":"hold","account":"claude:team","minutes":90}}
{"v":1,"id":9,"req":"get_routing_view"}
```

`choice` is `switch {account}`, `compact_switch {account}`, `redeem_reset`,
`wait`, `ack {minutes}` or `cancel`. Gate options are `switch`, `compact_switch`
(compact on the warm current account, then move), `redeem_reset {account,
expires_at}` (spend a reset grant and stay), `wait_until` and `ack`. An answer
replies `ok`, or an error when no such gate is waiting, for example because another
client answered first. `action` is `status`, `pin`, `switch`, `hold`, `ack`, `paid`
or `unstick`, with the same arguments as the TUI's `/acct`. An omitted `account`
clears a pin or switch. The reply is `routing_status {text}`, ready to show.

`get_routing_view` needs no attached session. It replies `routing_view {view}` with
the configured mode and paid setting, every account (kind, priority, per-class
priority, model globs, egress, `on_limit`) with its measured usage windows, every
budget with its live `used` next to `limit`, labelled API keys per provider (source,
active, whether a routing account exists, usage windows) and any configuration
problems. A meter that cannot be read is absent from the reply, never zero. The view
holds metadata only: no key or token ever appears.

Rust SDK: `client.answer_routing_gate(session_id, gate_id, choice)`,
`client.routing_intent(session_id, action)` and `client.routing_view()`.
TypeScript SDK: `await client.answerRoutingGate(...)`, `await client.routingIntent(...)`
and `await client.routingView()`. All three fail before sending a frame when the
runtime does not advertise `routing_v1`.

### Pin a model and its billing account

Check for `route_pin_v1` before using these `routing_intent` actions. A peer with only `routing_v1` supports account preferences, not exact pins. Do not translate a session timer into the older machine-wide `hold`.

| Intent | Applies to | Duration |
| --- | --- | --- |
| `pin_route` | The named session | Until cleared, or `duration_secs` |
| `pin_route_for_server` | Sessions without their own pin on this server | Positive `duration_secs` required |

Both actions take the same target: `model`, `provider`, `api_method`, and `account`. Use identities from the connected server's catalog, not display strings synthesized on the client. Setting a pin does not send a message. An explicit pin does not authorize falling back to another credential.

Use `route_pin_status` to read the effective pin, or `route_pin_status_for_server` to read the server default. The reply is `route_pin_status {pin}`; `null` means no pin. A pin reports its target, its `scope` (`session` or `server`), and an optional `expires_at` in Unix seconds. `unpin_route` clears the session override, revealing the server default if one exists. `unpin_route_for_server` clears only that default. Rust exposes these actions via `client.route_pin(...)`, TypeScript via `client.routePin(...)`.

## Voice transcription

A daemon that advertises `transcribe_v1` (harness API minor 26) runs its own
`[dictation]` backend on a recording a paired device sends, so a phone needs no
provider key. The request needs no attached session. The same bearer-token scope
as every other Harness request applies; the connection must hold a Harness
device token.

```json
{"v":1,"id":7,"req":"transcribe_audio","wav":"<base64>","language":"en"}
{"v":1,"reply_to":7,"ev":"audio_transcript","text":"hello there"}
{"v":1,"reply_to":7,"ev":"error","code":"transcription_not_configured","message":"Configure a valid Soniox API key (...)"}
```

`wav` is a standard-alphabet, padded base64 mono PCM16 WAV: at most 5 minutes and
10 MiB decoded (a base64 string of at most 13,981,016 bytes), 16 kHz for Nari,
Soniox and ElevenLabs. The Jcode subscription backend also takes 8 to 192 kHz.
`language` is an optional lowercase ISO 639-1 hint, used by the subscription
backend only. An empty `text` means no speech was recognised. One transcription
runs per connection at a time; a second request is `invalid_request` until the
first replies. The bridge keeps serving other requests meanwhile, and closing the
connection cancels the backend call. The largest frame is about 14 MB, inside the
bridge's 64 MiB frame bound and the paired WebSocket's 16 MiB frame default.

The backend is the one `[dictation] backend` selects, with its `base_url` and
`model`; a missing key is an error that names that backend, never a switch to
another one. `subscription` uploads the WAV; `nari`, `soniox`, `elevenlabs` and
`auto` (Nari, then Soniox, by key) stream the PCM to the provider. `command`, and
`auto` with `[dictation] command` set, record on their own and answer
`transcription_not_configured`; the daemon does not advertise `transcribe_v1`
for them. The wait is `[dictation] timeout_secs` (0 means 120 s, never more than
600 s). A provider that fails after speaking is an error, not a shortened
transcript. Audio stays in memory: nothing is written to disk, including the
recovery file live dictation keeps on failure. Only sizes and timings are logged,
never audio or text. Keys never leave the machine.

Error codes: `audio_too_large` (checked before decoding), `invalid_request` (bad
base64, language or WAV), `transcription_not_configured`,
`transcription_unavailable` (provider failed, rejected the key or audio, or is
unreachable), `transcription_timeout`, and `unknown_request` when this runtime has
no backend.

Rust SDK: `client.transcribe_audio(wav, language)`. TypeScript SDK:
`await client.transcribeAudio(wav, language)`. Both fail with an unsupported
error before sending a frame when the runtime does not advertise `transcribe_v1`,
and with `audio_too_large` before sending an oversized recording, and wait at
least ten minutes for the reply.

### Live dictation

`transcribe_stream_v1` (API minor 35) uses the same access and per-connection
limit as WAV uploads. The host advertises it when its configured route selects
Soniox, including Auto, with a locally valid key and endpoint. Network access
starts only after an explicit start request. Clients can still choose
`transcribe_v1` before recording. Never retry recorded audio automatically.

Rust uses `client.transcribe_stream_start()?` and TypeScript uses
`await client.transcribeStreamStart()`. Call `push` sequentially with 1–16,000
mono samples at 16 kHz. Both `push` and `poll()` return the latest changed
preview. Replace the whole preview, including when it becomes empty.
Call `finish()` to drain the audio and get final text, or `cancel()` to
discard. Disconnect cancels the stream. No session attachment is needed.

Each `transcribe_stream` request has a fresh recording's positive `stream_id`
and an `op` of `start`, `push`, `poll`, `finish` or `cancel`. Reuse the same
ID for that recording only. Only `push` carries `pcm`, standard base64 of
signed little-endian 16-bit samples. Each private `transcript_stream` reply
echoes `stream_id` and carries `finished`. An absent `text` leaves the preview
unchanged. Only successful `finish` returns `finished: true` with final
`text`. The server stops after 5 minutes of recording or 20 seconds without
new audio. A full queue fails the recording instead of skipping samples.

## Token optimization

`agentgrep` is jcode's grep tool, built for agents. Matches include file structure, such as functions and their locations, so an agent can understand the surrounding code without reading an entire file. Results are adaptively trimmed based on what the agent has already seen to reduce repeated context.

See the [agentgrep implementation](../crates/jcode-app-core/src/tool/search/agentgrep.rs).

## KV cache

Provider-side prompt caching lets repeated prompt prefixes reuse work from earlier requests. Jcode monitors provider-reported cache usage and compares request signatures to detect meaningful cache misses. The monitor runs inside the agent, so clients receive the same classified cache-miss events.

Cache reuse depends on the provider and the request. Monitoring makes misses visible rather than guaranteeing that every request will hit the cache.

See the [KV cache monitor](../crates/jcode-base/src/kv_cache_monitor.rs).

## Todo planning hierarchy

Define plans as **phases → lanes → items**, including plans with only one phase or lane:

```json
{
  "phases": [
    {
      "phase": 1,
      "lanes": [
        {
          "lane": "implementation",
          "items": [
            {
              "name": "Implement the change",
              "description": "Implement and validate the requested behavior",
              "status": "in_progress",
              "priority": "high",
              "confidence": "validated"
            }
          ]
        }
      ]
    }
  ]
}
```

Phases execute in declared order. Lanes within a phase can run in parallel, while items within a lane run in order. Items inherit phase and lane membership from their enclosing containers. Update existing items by `name` rather than resending the hierarchy. Names must be nonblank and globally unique across all phases and lanes. Use `description` for longer context and `rename_to` for an explicit rename, for example `{"update":[{"name":"Implement the change","rename_to":"Implement the feature"}]}`. Internal IDs are generated automatically and preserved when replacing a plan with the same task names. Legacy `id`/`content`/`details` calls remain accepted for compatibility. Flat saved todo lists remain compatible internally with storage, swarm coordination, and rendering.

A lane can optionally replace the default whole-prior-phase barrier with specific
prerequisite task names from strictly earlier phases. For example, add this phase
after the phase above:

```json
{"phase": 2, "lanes": [{"lane": "tests", "after": ["Implement the change"], "items": [
  {"name": "Test the change", "status": "pending", "priority": "high"}
]}]}
```

The tests lane can start as soon as `Implement the change` is successfully completed, even
if an unrelated lane in phase 1 is still running. Omit `after` to retain the
phase barrier. When present, `after` must contain unique, existing task names and
must not be empty. `remove`, `add.after`, and `update.lane_after` also reference
task names. Ambiguous names in legacy saved lists are rejected rather than
selecting an arbitrary task. Saved items
carry this setting as `lane_after`. Cancelled or deleted prerequisites do not
satisfy the dependency. The TUI shows concise `tests: after 1/1 · met`
progress and does not dim a prerequisite-ready lane merely because its phase is
later. This note describes the prerequisite gate, not the lane's lifecycle or
other blockers.

## Reviewing future directions

To propose next steps when a write completes the last open todo, include `future_work` in that same call. This also applies to creating an already finished list. Compare the result to the original user request, not just the last subtask. Omit `future_work` or use `[]` when there is nothing left to suggest. Clients that omit it can still complete the todo. Do not invent work.

```json
{
  "update": [{"name": "Implement the change", "status": "completed"}],
  "future_work": [
    {"name": "Verify readback on the requested target", "relevance": "necessary"},
    {"name": "Check the target logs for readback errors", "relevance": "related"},
    {"name": "Compare other platforms", "relevance": "optional"}
  ]
}
```

The completed transcript shows **Future directions** below the lane rows. The default theme uses a plain cyan heading, blue item text and relevance labels colored by urgency:

| Relevance | Default color | Follow-through |
| --- | --- | --- |
| `requested` | Red | The user explicitly asked for it. Jcode automatically adds a pending todo in a new phase. |
| `necessary` | Orange | The work is essential to deliver the request. Jcode automatically adds it as a pending todo. |
| `related` | Yellow | Authorized work that directly advances the request. Jcode automatically adds it as a pending todo. |
| `optional` | Green | A nice-to-have stays a note, even after the other directions are completed. |

Jcode adds all three actionable kinds to the same next phase during the completion write. Do not send a separate `add` call. In the example, both readback checks are already pending when the tool returns. The platform comparison stays a note. Changing auto-poke settings affects whether an unfinished checklist triggers another turn, not whether the todos are created.

Complete and verify the new todos. Split independent work between the coordinator and swarm workers in lanes of comparable effort, not necessarily equal item counts. Keep dependent steps in order.

Each direction's dot shows status separately: `●` for work added to the checklist, `○` for optional notes and `◌` for unqueued work, such as a direction held by an impossible goal or the five-round automatic expansion limit. Repeated names do not reopen completed work. Later reviews preserve the directions for this plan, including when the final review is empty. Clearing the plan or replacing all its tasks resets the history.

## Cancelling a todo

The active plan uses three statuses: `pending`, `in_progress`, and `completed`.
Cancel work you no longer intend to do with an action rather than another status:

```json
{"cancel":[{"name":"compiler-promotion","reason":"Superseded by publish-built-014"}]}
```

Cancellation removes the item from the plan and records why it was withdrawn.
It does not count as successful completion. If another lane explicitly depends
on that item, redirect its prerequisite to a replacement or explicitly clear
that dependency before cancelling (or in the same edit).

Cancellation history records the original item, reason, and timestamp under `JCODE_HOME/todos/cancellations/`. Local sessions use `<session-id>.json`. Hosted sessions use `tenants/<tenant>/<session-id>.json`, and gateway swarm workers use `workers/<worker-id>.json`. Sessions with the same name in different tenants have separate histories.

When space is tight, the collapsed pinned todo view prioritizes rows with live workers before showing `+N more`. This is a display choice only. Expanding the list restores plan order, and scheduling and dependencies are unchanged.

## Pausing a todo

A todo has no "blocked" state. If the agent replies to two consecutive automatic reminders without calling a tool, Jcode stops sending reminders for that request. The original reply does not count. A tool call resets the count, even if it fails. The todo stays open, and a new message or `/poke` resumes work. Reminders do not grant permission to take actions that require approval.

These conditions pause individual todos or goals independently of that [auto-poke limit](TODO_FOLLOWUP_CONFIGURATION.md#daemon-ownership):

| Field | Level | Pauses until | Use for |
| --- | --- | --- | --- |
| `waiting_on: {ids, reason}` | todo | the listed background tasks or `await_members` waits finish | work that is already running somewhere else |
| `requires_user_auth: {reason}` | todo | the user authenticates and the field is cleared with `null` | a login, 2FA prompt, or credential the agent has no access to |
| `cannot_complete: "<reason>"` | goal | the reason is cleared with `""` | a goal that is genuinely impossible |

```json
{
  "update": [
    {"name": "Compare benchmark", "waiting_on": {"ids": ["bench-task"], "reason": "Rerun in progress"}},
    {"name": "Deploy to production", "requires_user_auth": {"reason": "Log in to the deploy dashboard"}}
  ],
  "goals": [
    {"group": "migration", "delivery_state": "undelivered", "verification_state": "unchecked", "cannot_complete": "Source data was deleted upstream", "closed_feedback_loop": "absent", "feedback_loop": "None possible", "feedback_loop_relevance": "indirect", "feedback_loop_coverage": "narrow", "feedback_loop_traceability": "unmapped"}
  ]
}
```

These are conditions on unfinished work, not lifecycle statuses: keep the todo pending or in progress. A failed command, a retry, an approval, or a decision is not a reason to pause: `requires_user_auth` is only for authentication the agent cannot perform itself. `waiting_on` also accepts a bare list of IDs. Both todo pauses clear automatically when the todo is completed or cancelled.

The TUI shows the waiting reason on the todo row, marks a required login with **✋ Needs your login**, and lists a goal that cannot complete in the footer above the composer. Independent work stays actionable in every case.

The former `external_blocker` and `completely_blocked` item fields were removed. Saved todos that still carry them load as ordinary actionable todos, and a tool call that sends them is rejected with a pointer to the fields above.

## Live worker status in todo lanes

An assigned worker's todo lane shares the opened session's live status renderer: activity spinner, observed input/output tokens, streaming throughput, connection, elapsed time, and current tool intent. Missing telemetry is not guessed from context size or lifetime totals. Waiting and stopped workers show their available reason instead of a live spinner. A todo that needs the user to log in pauses only itself, without hiding independent work in the same lane.

Passive worker status is displayed with the todo lanes rather than in a second list beside the pinned todo band. Focused worker navigation and transcript controls remain available.

## Hill-climbable measurements

A hill-climbable task has a concrete objective and a repeatable way to measure progress. Instead of stopping at an assertion that the work is done, an agent can make a change, measure the result, and iterate against that feedback.

Jcode's todo assessments record the feedback loop, its coverage, how directly it tests the requested outcome, and the evidence for stopping. This distinguishes an implementation change from a validated user workflow.

See the [todo tool implementation](../crates/jcode-app-core/src/tool/todo/todo.rs).

Portable downstream decoder fixtures for both wire formats are in [fixtures/bridge-v1](fixtures/bridge-v1/README.md).

## Inline HTML previews (mobile and desktop)

On mobile, send `"supports_inline_html":true` in the initial `hello` alongside
`"client":"jcode-ios/2"` (or your own client name). Repeat on reconnect.
Rust clients set `ConnectOptions.supports_inline_html` or
`SshConnectOptions.supports_inline_html`. Omitted means off, even if the
client name contains `inline_html_v1`. Only opt in with a sandboxed renderer.

The bridge adds the private slash-delimited `inline_html_v1` marker to daemon
`client_name`. The eager `inline_html` tool is available for the issuing
connection's turn, not for other clients attached to the session. No separate
capability frame or tool callback is needed.

Match the top-level tool call to its successful result by call ID. Render the
persisted input, e.g. `{"title":"Plot","html":"<canvas></canvas>"}`, on both
live completion and history replay. Both fields are required nonblank strings.
`html` is limited to 262144 UTF-8 bytes. The output is just `Interactive preview
ready.` Never render partial, failed or unmatched calls. Unsupported clients
can show a normal tool row.

Treat HTML as untrusted even on replay. Display the title as plain text. Run
the document in an isolated sandbox with no ambient file, credential or native
access. `inline_html_v1` only promises a renderer. A client can stay fully
offline. Neither the tool input nor the receipt selects the network policy.

Live previews on supporting mobile clients can load HTTPS resources, use
fetch and open secure WebSockets automatically, including on history replay.
The sandbox has an opaque origin and normal CORS restrictions. Passive
snapshots stay offline. `window.jcode?.web` reports support, not connectivity.
Keep core content usable offline. Never embed secrets in HTML or send private
data to external services without the user's instruction.

Tapped HTTP(S) links and `window.open(url)` go to the system, not a new page
inside the sandbox. `<input type="file">` lets the user choose a file. If
`window.jcode` is present, directly handle a user click with **one** of
`openURL(url)`, `copyToClipboard(text)`, `share(text)` or `sendPrompt(text)`.
Each takes one nonblank string of at most 4,096 UTF-8 bytes and returns a
promise indicating acceptance. `sendPrompt` creates a separate editable draft,
never a sent turn. These actions are not agent tools.
