# Grouped approval decisions

## Data shapes

- A session's pending approval set is the ordered subset of `interactive::Pending` whose `AskKind` is a human approval and whose presentation session is that session. Each row has its existing request ID, revision, kind, typed options, and argument snapshot. Local and paired clients consume the same per-ID snapshots and close events.
- An option is an `ApprovalChoice` with the exact existing `AskOption` label sent on the wire. A reusable MCP grant covers one session and server/tool pair, a tool across sessions, or all tools of that server. A session grant never authorizes other tools, servers, or sessions.
- A decision targets one request ID, or the visible IDs in the group. Each reply uses the row's existing revision and option. `AskResponse.fields` carries the optional `approval_note` context field. The daemon keeps context separate from permission. A wider grant settles matching pending rows in the daemon, not as synthetic client clicks.
- Desktop owns one draft per card: focused row ID, expanded row IDs, scroll position, and note input. Appending a row does not replace that draft. Ask questions keep their own state and their existing number keys.

## Keymap

| Key on the approval card | Action |
| --- | --- |
| `Ctrl+Shift+K` | Focus the pending approval card |
| `↑` / `↓` | Move between approval rows |
| `1` | Deny, or queue without waking |
| `0` | Not now, when distinct from Deny |
| `2` | Allow once |
| `3` | Allow for this session |
| `4` | Always allow this tool |
| `5` | Always allow this server |
| `Shift+1` / `Shift+2` | Deny all / Allow all |
| `Shift+3` / `Shift+4` / `Shift+5` | Apply an offered shared grant |
| `Esc` | Return to the composer |
| `Space` | Expand or collapse the selected row |

An unavailable option has no key action. The note and composer handle their own keystrokes, including numbers and Enter. Sending a normal message while approval is pending submits or queues an ordinary message. It does not answer or dismiss the approval.

## Execution and compatibility

The turn loops wait for the first mutating tool before dispatching its successor. The explicit `batch` tool dispatches concurrently, but a group-exclusive call takes the group lock before its approval. Desktop independently shows only the head of the queue. Register approvals ahead of the ordered execution gate. Match any prepared approval against the final invocation after validation and hooks. A changed call does not inherit approval. Do not start a later tool early merely to display its permission request.

Keep one wire request per approval. A second design would add a group event and group request. That would make old clients unable to show it, add a second authority path, and require a second queue on reconnect. With per-ID requests an older client shows its usual single card and queue, and still receives a close for each resolved request. A newer client can group old requests and uses context only when the daemon advertises the field. For group decisions, short labels only combine actions that mean the same thing on every row.

Under the MCP `server` policy a call needs a yes when `approval_check` returns `ask: true` or cannot confirm otherwise. Its card offers Deny, Allow once and Allow for this session, never an "always allow": a session grant frees that tool in that session only and is never written to the MCP config, so every later session meets the server's policy again. There is no checked-in special case for the named server. Do not treat an unrecognized or missing server policy response as permission. Computer use offers Deny, Not now, and This session. Its permission applies only to the same Mac and session. Cold wake offers Queue or This session. It remembers whether that sending session can wake cold recipients. A premium spawn approval accepts one worker at the shown model, speed, and effort. A nesting approval preserves the existing session scope for the chosen depth. The terminal keeps one visible picker and queues the other pending approvals in arrival order.

A wake message from a spawner to a ready headless worker in its own subtree uses the same authority as `swarm resume`. The cold-wake approval still applies to other recipients.
