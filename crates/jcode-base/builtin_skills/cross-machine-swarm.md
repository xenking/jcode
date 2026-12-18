---
name: cross-machine-swarm
description: Use when a swarm address has @machine, a member shows Unreachable or Waiting, or work needs another machine.
---

# Cross-machine swarm

One swarm can span machines. The root machine owns the plan, limits and approvals. Each worker runs as a real session on its host machine, with that machine's tools, model accounts and files.

- An address is `name@machine`. A bare name is a session on this machine. `fox@ai-core` is the worker `fox` on `ai-core`.
- A path belongs to the machine that wrote it. `/home/x/repo/src/a.rs` opens only on that machine. Name files by repo-relative path and commit, and move bytes as attachments.
- An unreachable link is not a stop. The worker stays alive on its host under its lease. New turns and paid effects wait once the lease expires, and status catches up when the link returns.
- A worker's approval goes to the owner on the root machine. The card names the worker's seat and host, and the action waits for the owner's answer.

## Run a worker on another machine

### Choose placement

Spawn on another machine for one of four reasons: the work needs that machine's hardware or OS, its checkout, a model account only it holds, or this machine is full. Run any other work locally. A local spawn needs no transfer and no lease.

Done when you can state the reason for the host in one sentence and put it in `prompt="..."`.

### Check the host's offer

Both daemons need an iroh-enabled build and `[iroh] enabled = true`. Each owner allows the other daemon's endpoint for the daemon role with `jcode iroh allow <peer-endpoint-id> <label> --role daemon`. Without that allow, the listener refuses the federation connection before enrollment matters. Without the build or config, a remote spawn fails with `Remote spawn needs an iroh-enabled build with [iroh] enabled = true; this daemon has no federation transport.`

The owner of the host daemon then enrolls your daemon for remote spawn with `jcode iroh enroll <peer-endpoint-id> --root <path>`. Your endpoint ID comes from `jcode iroh identity`. A peer that is not enrolled is refused and the refusal names the enroll command.

To see what the host offers, run `jcode iroh offers <endpoint-id-or-ticket>`. To resolve one placement and have the host confirm it, run `jcode iroh offers <endpoint-id-or-ticket> --model <route> --effort <level> --require-tool <tool>`. The output lists offered routes, their efforts and tool names. It does not list directories on the host.

Done when the model and tools your task needs are in the offer. Spawn resolves the host's offers for you. If no offered route is permitted, the refusal lists the routes to compare.

### Spawn

Call `swarm` with `action="spawn"`, `placement={"peer":"ai-core"}`, `isolation="shared"`, `label="fox"`, `prompt="..."` and `limits={"requests":40,"tool_calls":200,"runtime_secs":900}`.

- `placement={"peer":"ai-core"}` names the host daemon by label or daemon ID. Set the host directory with `placement={"peer":"ai-core","workspace":"/srv/repo"}` only when it already exists there, inside a root the host owner enrolled for your daemon. Without a workspace, the host creates a fresh empty directory under its own Jcode home. The path is on the host; do not open it from this machine.
- `label="fox"` is required and names the worker. Spawn returns the worker address, for example `fox@ai-core`. A live seat with the same address is refused, so choose another label.
- `isolation="shared"` is the only isolation a remote spawn accepts. `isolation="worktree"` and `isolation="read-only"` need a local spawn.
- `limits` needs `requests` above zero. Always pass `requests`, for example `limits={"requests":40,"tool_calls":200,"runtime_secs":900}`. A remote spawn with no `requests` above zero, including `limits={"runtime_secs":900}` or `limits={"tool_calls":200}` alone, is refused before any network call with `A remote spawn needs a budget with requests above zero: pass limits with requests (and optionally tool_calls, runtime_secs).` `requests`, `tool_calls` and `runtime_secs` are enforced. `tool_calls` defaults to the configured worker default (600 by default) or an inherited ceiling, and falls back to `requests` only when neither is set. A remote spawn refuses `limits={"cost_usd_milli":1}` and `limits={"context_tokens":1000}`.
- A remote spawn refuses a nonempty `tasks=["first"]`. It also refuses `modes=["native-ui"]` and `profile="reviewer"` with `Remote spawn supports only numeric limits; modes and profile need a local placement.` Use a local spawn for those. A tool grant works on a remote spawn: `tools=["read","bash"]` gives the worker only the tools your session can use, the grant names and the host offers. A tool the grant names that the host does not offer refuses the spawn and names the tool and host. The spawn reply and the worker's `swarm list` row show `tools`: the effective list. A tool that appears on the host later does not join a running seat.
- The spawn prompt is text. It carries no attachments, so send files and images in a message after the worker starts.

Done when spawn returns an address and the prompt stands alone. The worker shares none of your files or history, so the prompt names the outcome, the files by repo-relative path and base commit, the checks to run and what to report.

### Message the worker

Call `action="message"` with `to_session="fox@ai-core"` and `message="..."`. A message to a remote address always wakes the worker. Omit `delivery` or use `delivery="wake"`, since other delivery modes are refused. Put `[#img_…]`, `[#file:relative/path]` or `[#commits:<base>..<head>]` in the message text as described under Handing over files and results.

The tool prints `External DM sent to <address>` after a receipt. A refusal means nothing was stored. `delivery unknown (operation ...)` means the receiver may have stored the message, so do not send the same content as a new message.

Only a seat you spawned gets a link from your session automatically, and a hosted worker gets a link to its coordinator. A message to any other remote address returns an error that starts `No link to <address>` and is not delivered to any local session. Pair existing sessions on each daemon with `jcode iroh link <local-session> <address> <endpoint-id> <remote-session>`.

### Await and read states

Call `action="await_members"` with `session_ids=["fox@ai-core"]`. The wait runs in the background and completes when the worker reaches a target status or its link is unreachable. Call `action="list"` to inspect the worker's row under `Federated seats:` at any time.

A list row is a JSON object. Read `link` (`connected`, `connecting`, `unreachable` or `local`), `path` (`direct` or `relayed` when known), `execution.lifecycle.status` (`idle`, `running`, `waiting`, `blocked`, `completed`, `failed` or `stopped`) and `stop.status` (`pending`, `refused` or `unconfirmed`).

A wait returns flat entries with a `status` and a `done` flag. The status is `ready`, `running`, `waiting`, `blocked`, `completed`, `failed`, `stopped` or `unreachable`. A wait never returns `connected` or `pending` and has no path.

- A row with link `connected` and path `direct` or `relayed` has a live link.
- A row or wait status `waiting` means the worker is not running yet: initial startup, recovery after a host restart, or a session that is waiting or queued. Keep waiting.
- A row link `unreachable` means heartbeats stopped. A wait status `unreachable` means either missed heartbeats or a stop that is unconfirmed while the link still works. The wait returns at once, and the worker may still run on its host. New turns and paid effects wait after the lease expires. Do not spawn a replacement until the row shows `stopped`, unless the work is idempotent and overlapping attempts cannot duplicate side effects.
- A row with stop status `pending` has recorded a stop with proof outstanding. Treat the worker as running until the row shows `stopped`.
- Row status `completed`, `failed` or `stopped` is terminal. A report wake carries the worker's status and final message, except that a seat stopped by `runtime_secs` reports status `stopped` with no final message.

An approval or question from the worker opens a card on the owner's client on the root machine. The card names the seat and host. Wait for the owner to answer, since the worker cannot answer for itself.

### Collect the result

The host daemon reports the worker's status and final message to your daemon and wakes you once. A lost reply is retried under the same report identity until your daemon acknowledges it, so a retry does not wake you again and an acknowledged report is not resent after a host restart. That report is text only and capped at 4000 characters. Commits and files arrive only in a message the worker sends.

A commit message imports `refs/jcode/review/<message-id>` in your repository and appends `[Attached commits: ...]` to the message. Your checkout, index and HEAD do not move. Read the result with `git show <ref>` or `git log <base>..<ref>`. If the review ref already exists at a different commit, or is the HEAD of a worktree on this machine, the receiver refuses the message and imports nothing.

Done when you have read the review ref or the attached files, and you know every item the worker could not verify.

### Stop

Stop with `action="stop"` and `to_session="fox@ai-core"`. A hosted worker cannot spawn other workers, so this stop covers that seat and its session tree.

- `Stop pending on <host>: <address>` means the request is durable and proof has not arrived. Treat the seat as running.
- `Stop unconfirmed on <host>` means the lease bound passed without proof. Treat the seat as running and retry the stop.
- `Stopped (best effort)` means the host finished its stop procedure. Detached processes the worker started from a shell may still run, so check the host when the task started one.

Done when the stop result says stopped, or `action="list"` shows the seat `stopped` with no pending stop.

## Work for a root on another machine

You run on the host machine. The coordinator, plan and owner are on the root machine. Your tools, MCP servers, model account and files are this machine's.

- Your workspace is the working directory your session started in. The host created it or selected it from `placement.workspace`, and it was not copied from the root machine. Check that it has the commit your brief names. If it does not, report the blocker with the commit and path.
- The spawn prompt is text. Files arrive in the coordinator's messages with a local path, and images arrive in the message as images.
- Your `limits` grant enforces `requests`, `tool_calls` and `runtime_secs`. Credit runs out as requests and tool calls are spent. `runtime_secs` stops the seat when reached and reports status `stopped` with no final message. When request or tool call credit runs out, the next provider request or tool call waits. A hosted seat can ask for more: call `swarm` with `action="request_budget"`, the amounts you need, `reason` and `remaining_work`. Your coordinator on the root machine sees the request with your `name@machine` address and answers with `grant_budget` or `deny_budget`. While you wait the request is pending, and a denied request returns the coordinator's reason. A seat already stopped by its limit stays stopped, so ask before the runtime runs out. Your tool set is fixed: a tool outside it is refused with the spawn grant refusal, and the refusal survives a host restart.
- You cannot spawn workers. A spawn from a hosted seat is refused and tells you to ask your coordinator. Ask the coordinator to spawn another worker when the task needs one.
- Message your coordinator with `action="message"` and no `to_session`. The message goes to the coordinator session. You can also use `to_session="coordinator"`. The coordinator's messages arrive as `DM from <address>: ...`. Reply with `to_session="<address>"` from that line, or omit `to_session`.
- When a tool or question needs the owner, a card opens on the owner's client on the root machine and names your seat and host. The action waits until the owner answers or withdraws the card with a reason.
- If the root is unreachable, new turns and paid effects wait after the lease expires. Messages retry. If a send returns `delivery unknown (operation ...)`, do not send the same content as a new message. When the link returns, the coordinator renews the lease and deferred work runs.
- Commit as you go on a local branch. Send commits, files and images in a message with the markers under Handing over files and results.
- Your final assistant message is sent to the coordinator as the completion report and wakes it. The report is capped at 4000 characters, and longer text ends with `[Report truncated by jcode.]`. State the outcome, the commit range or artifact names, every check with its result, and what you could not verify. Send long results in a message, commit range or files instead of leaving them only in the final message.

## Handing over files and results

Bytes cross machines as attachments on a direct message. Use `action="message"`. A worker sends to its coordinator with no `to_session`, and a coordinator sends with `to_session="fox@ai-core"`. A path in plain message text is only text, and nobody on the other machine can open your path.

### Images and files

- Images use the same `[#img_…]` marker as locally. The image travels with the message and the receiver's model sees it.
- Files use `[#file:relative/path]`. The path is relative to the sending session's working directory and must name one regular file inside it. Absolute paths, `..`, directories and symlinks are refused. The sending daemon must run on Unix.
- One message carries at most 8 attachments, counting images, files and one commit range, and at most 1 GiB in total.
- The receiver's message ends with a line like `[Attached file: "<path>", <bytes> bytes]`. That path is the receiver's local copy, so read the file there. Directories do not attach. Send an archive or a commit instead.

### Commits

Commit on a local branch before you send. Uncommitted changes do not travel. Shallow, partial and alternates-backed repositories do not transfer commits.

- Send `[#commits:<base>..<head>]` when the receiver already has the base commit, or `[#commits:<head>]` to send the full history. Send at most one commit range per message.
- A range counts as one attachment against the 8 item and 1 GiB limits. The receiver imports the pack into `refs/jcode/review/<message-id>` without moving HEAD, the index or the checkout, and appends `[Attached commits: <ref>, head <oid>, base <oid|none>, <n> commits]` to the message. Read it with `git show <ref>` or `git log <base>..<ref>`. The receiver refuses the message and imports nothing when the ref already exists at a different target or is checked out in a worktree.

### Limits and failures

- The receiver allows 110 seconds to pull. Each chunk is checked against its hash. A bad chunk is refused and no partial set reaches the recipient's turn. An interrupted pull resumes from the chunks already verified.
- On a relay path the sender allows 64 KiB/s by default over the 110 second deadline, about 6.875 MiB per message. The receiver refuses a larger declared set before pulling and names the declared size and limit. Wait for a direct path or send a smaller archive or commit range.
- A receiver keeps at most 4 GiB of received attachments, counting pulls in flight, and charges each file at least 4 KiB. A full receiver refuses the message before pulling and does not wake the recipient. Received files are not deleted automatically, so the host owner must free space.
- A successful send reports `External DM sent to <address>`. A refused send stored nothing and names the reason, so fix it and send again. `delivery unknown (operation ...)` means the receiver may have stored the message and the confirmation was lost. Do not resend the same content as a new message. Ask the recipient what arrived and quote the operation ID.
- A path someone sent you from another machine is not yours to open. Ask its owner to send the bytes as an attachment.

Check: after a send, confirm the tool printed `External DM sent to` or the recipient reports the message. After receiving commits, confirm `git show <ref>` reads the head commit and `git status` shows your checkout unchanged.
