# Connect to a Jcode daemon by public key

An iroh-enabled Jcode can reach `jcode serve` without Tailscale, SSH, or the WebSocket gateway. It carries the existing Harness API over QUIC, directly when a path is available and through iroh's public relays otherwise.

## Pair two machines

1. Use the same Jcode build on both machines. Default builds include the transport. A build made with `--no-default-features` needs `--features iroh`. Nothing listens and no key is created until a machine runs a `jcode iroh` command or enables the transport in step 3.
2. On the client, run `jcode iroh identity`. Give its **Endpoint ID** to the person running the daemon. Verify IDs through a channel you trust. A ticket is a public connection hint, not a credential. Do not copy or share `$JCODE_HOME/iroh/secret.key`.
3. On the daemon machine, use `jcode iroh allow CLIENT_ENDPOINT_ID "Work laptop"`. Add this to that machine's `config.toml`:

   ```toml
   [iroh]
   enabled = true
   ```

4. Start or restart `jcode serve`. Run `jcode iroh identity` on that machine to get its ID and an ID-only ticket. Both use iroh address lookup. If lookup is slow or unavailable, use the `ticket=` value from the daemon log. It includes the addresses known at startup.
5. On the client, run `jcode iroh ping SERVER_ENDPOINT_ID`, or pass the server ticket instead. `pong` confirms the Harness handshake and ping. Rust callers use `jcode_sdk::JcodeClient::connect_iroh(target, options)` with the SDK's `iroh` feature. To share one `IrohConnection`, pass a separate `IrohTransport` to `JcodeClient::connect_with` for each API client.

Use the same `JCODE_HOME` for `iroh identity` and the client, and the same server home for `iroh allow` and `serve`. If you try both roles on one machine, use two separate homes so the two endpoints have different keys.

## Use your own relay

iroh uses relays to set up a direct path and to carry traffic when no direct path works. By default Jcode uses iroh's public relays. Name your own HTTPS relay URLs under `[iroh]` to replace them:

```toml
[iroh]
relay_urls = ["https://relay.example/iroh-relay"]
```

- An empty `relay_urls` list (the default) keeps iroh's public relays and behaves exactly as before.
- A non-empty `relay_urls` list replaces the public relays with exactly the listed URLs. The path prefix in a URL is kept.
- A URL that is not HTTPS, does not parse, or repeats another entry is rejected when the config loads. The error names `iroh.relay_urls`.

`jcode iroh identity` prints the configured relay list and puts those relay URLs in the ticket. Both ends of a connection need the key set to use the private relay for their own home relay: the daemon sets it so peers reach it through that relay, and each client or daemon peer sets it so its own side also registers there.

The endpoint has one home relay, and a peer reaches it through that relay. A private relay usually admits only endpoint IDs on its allowlist. When a daemon's home relay is the private relay, every client that dials it must be on that relay's allowlist. A client that is not on the list cannot use the relay to carry traffic or to set up a direct path. To add a machine, run `jcode iroh identity` on it, add its Endpoint ID to the relay's `access.allowlist` with the relay runbook's "add an endpoint ID" step (edit the allowlist and restart the relay service), then set `relay_urls` on that machine.

## Peer roles

Each allowed key has a role, set with `--role` on `jcode iroh allow`:

- `owner-device`, the default, is your own Desktop or CLI. It gets the full Harness API as a remote client and can control sessions with the daemon user's authority.
- `daemon` is another Jcode daemon. It may send only `hello`, `ping` and `list_sessions`. Every other request gets a `permission_denied` error without reaching the daemon, so the client can tell a refusal from a broken connection. `list_sessions` returns only the session IDs listed in `$JCODE_HOME/iroh/published`, one per line. The file is absent by default, so a `daemon` peer sees no sessions.

Neither role becomes the local owner UI. Pairing is not a project permission or a sandbox. Keep provider credentials on the daemon machine.

`$JCODE_HOME/iroh/peers` holds one `<endpoint-id> role=<role> <label>` line per key. A line without `role=` comes from an older release and means `owner-device`.

## Project OpenRig skills and guidance on a remote seat

Only an authenticated Iroh `owner-device` peer can use these requests. They are not local Harness API requests. Typed wire payloads and the prune receipt are available in `jcode_harness_api::rig_projection`; the local decoder still treats all three request tags as unknown. The daemon offers `rig_skill_install_v1` in `hello_ok` on those connections while `$JCODE_HOME/iroh/rig-skill-grants.json` exists. It advertises `rig_skills_prune_v1` only to a peer with a rig-scoped grant. Delete the grant file to turn access off. Installed skills stay.

```json
[{"peer":"<owner endpoint ID>","rig_id":"rig-1","seat":"seat-1","generation":"g1","root":"/canonical/absolute/root","allow_agents_merge":true}]
```

The daemon rereads the grants on every request, including a replay, and before publication. The configuration must be a regular non-link file owned by the daemon user with no group or other access (`0600` recommended), at most 256 KiB. By default, the authenticated Iroh endpoint ID, rig, seat, generation and root must match one grant. Duplicate or overlapping grants, and competing grants with unverifiable roots, refuse scoped mutations. Roots must be daemon-owned, not group- or world-writable, and canonical with no symlinks in any component. For example, macOS roots under `/var` generally need the `/private/var/...` spelling. Use dedicated roots without mount aliases.

### Authorize a seat across launches

For one-time setup on the seat host, use `"seat_scoped": true` and omit `generation` entirely. `rig_id` is required. The grant authorizes all generations of only that exact authenticated peer, rig, seat and root. As with a generation grant, `allow_agents_merge` defaults to false and must be set to true for guidance.

```json
[{"peer":"<owner endpoint ID>","rig_id":"rig-1","seat":"seat-1","seat_scoped":true,"root":"/canonical/absolute/root","allow_agents_merge":true}]
```

Upgrade the seat's Jcode daemon before using this form. Replace the old generation entry for each root, rather than keeping both forms on the same or overlapping roots. Separate nonoverlapping roots need separate entries. Entries without this opt-in still require a generation. Remove a grant to revoke it for every generation it covers. Requests still carry their actual launch generation, which remains part of the scope for receipts and operation IDs. No wire changes are needed.

### Install or replace a skill

Send `install_rig_skill` with `rig_id`, `seat`, `generation`, `working_dir` and a `skill` object. The skill has `name`, `version: 1` and up to 64 `files`, each with a relative `path`, lowercase `sha256` and `content_base64`. The files total at most 1 MiB decoded and include exactly one top-level `SKILL.md`. Path components use `[A-Za-z0-9._-]`, none start with a dot, and file and directory paths cannot collide case-insensitively. The receiver verifies all content digests before writing.

Scoped skills land at `<root>/.agents/skills/<name>/`, which Jcode already discovers. The root ledger holds the authoritative manifest by rig, seat and skill name, even when no operation ID was supplied. The per-skill `.rig-skill-receipt.json` is checked against that record and cannot by itself prove ownership. An authorized generation can update the same rig and seat's old managed skills. If the grant is pinned to one generation, replace the old entry first. The daemon stages the new tree beside `skills/` and publishes it by one exclusive rename for a new skill or an atomic directory exchange for an update. Updates require a complete, clean old tree: matching paths, file digests and safe types and modes, with no extra entries. Unmanaged skills, additions, deletions and local edits are preserved and return `skill_modified_conflict:`. The success event `rig_skill_installed` includes `rig_id`, `seat`, `generation`, `name` and files sorted by path.

Legacy grants without `rig_id` still accept only unscoped v1 requests and use `.jcode/skills` without replacement. Rig-scoped grants do not authorize unscoped requests. Jcode gives `.jcode/skills` precedence over `.agents/skills`, so a scoped installation refuses a same-name entry there rather than overwriting or silently shadowing it. Inspect and move legacy content yourself before projecting that skill under a rig-scoped grant. Prune never touches `.jcode/skills`.

### Merge managed guidance

Set `"allow_agents_merge": true` on the exact entry in `rig-skill-grants.json` to let its Iroh `owner-device` peer merge one OpenRig-managed block in the root's `AGENTS.md`. The field defaults to false and does not change skill-install permissions. Only peers with an opt-in entry see `rig_agents_merge_v1` in `hello_ok`. Authorization rereads the grants for each request, including retries, and again just before publishing. Duplicate, overlapping or unverifiable competing roots block the merge, including overlap with another generation or a skill-only grant. Use dedicated directories without mount aliases, owned by the daemon user and not writable by group or others.

```json
{"v":1,"id":7,"req":"merge_rig_agents","rig_id":"rig-1","seat":"seat-1","generation":"g1","working_dir":"/canonical/absolute/root","operation_id":"merge-1","expected_sha256":null,"content":"Managed Markdown guidance.\n"}
```

`expected_sha256` is required. Use `null` for first insertion or the last acknowledged lowercase SHA-256 for updates. The digest covers only the UTF-8 `content` bytes, including the required final LF. Content is limited to 64 KiB and cannot contain NUL or the reserved `OPENRIG MANAGED GUIDANCE` marker text. The receiver chooses the only target, `<root>/AGENTS.md`, and refuses additional request fields. It refuses links, non-regular files and documents over 2 MiB. User bytes outside the managed block are preserved, with one separating LF added if necessary on insertion.

The receiver owns the `<!-- BEGIN OPENRIG MANAGED GUIDANCE -->` and `<!-- END OPENRIG MANAGED GUIDANCE -->` lines and an integrity comment between the opening line and content. It refuses edited bodies, malformed or duplicate markers and stale preconditions as `invalid_request` with `conflict:`. Success replies with `{"v":1,"reply_to":7,"ev":"rig_agents_merged","seat":"seat-1","generation":"g1","sha256":"<body digest>"}`. An exact retry of the last successful merge returns the same digest and doesn't rewrite the file. A deliberate deletion of all markers is indistinguishable from an unmanaged document. A request with a non-null precondition will reject it.

The receiver rechecks the file, then atomically publishes it relative to the opened root without following links.

### Prune stale skills

```json
{"v":1,"id":8,"req":"prune_rig_skills","rig_id":"rig-1","seat_id":"seat-1","seat_generation":"g1","target_cwd":"/canonical/absolute/root","active_skill_names":["keep-me"],"operation_id":"prune-1"}
```

`active_skill_names` is the full desired set for the rig and seat. An empty array prunes all clean skills previously managed there, including skills projected under earlier generations. The receiver compares active names case-insensitively. It detaches only clean stale trees in the root ledger, never a symlink, unrelated skill or tree managed by another rig or seat. `rig_skills_pruned` returns three sorted arrays of directory names: `removed` for clean stale skills, `skipped_modified` for known stale skills whose tree or local manifest no longer matches, and `unchanged` for managed skills in the active set. Names absent from the ledger are not returned.

### Completed operation IDs and crash boundaries

All three requests accept optional `operation_id` with a rig-scoped grant. For install and merge, `seat_id`, `seat_generation` and `target_cwd` are aliases for `seat`, `generation` and `working_dir`. Use a new operation ID for a new intended mutation and the same ID for retries. The root-local `.openrig-projected-receipts.json` is opened without following links and committed by a synced atomic rename as a daemon-owned, single-link mode `0600` file. It records each completed ID's rig, seat, generation, request kind, canonical digest and original result. The current frame ID is not part of the digest. Exact replays return the stored result without rewriting files, even after later updates. Reuse with a different scope, kind or input returns `invalid_request` with `operation_id_conflict:`. Files larger than 16 MiB, unsafe files and malformed receipt stores are refused, not reset or followed.

The receiver serializes mutations to the same root. This is not a multi-file transaction: the projection is published before the updated ledger, and prune publishes each removal separately. A process or power failure, or a receipt write failure, in that gap can leave changes without a completed ID. A retry can recognize the last merged block, but a projected skill that no longer matches the authoritative manifest is refused, not adopted or pruned. A retried prune can return a different removal list. Pre-commit recovery is not guaranteed, and a hidden stage or detached clean tree can remain. Do not edit the projection, receipts or `AGENTS.md` concurrently with receiver operations. Local editors do not take the root lock, and Unix has no atomic compare-and-rename for these paths.

## Proxy a remote Harness API on loopback

To let a local WebSocket client drive a remote daemon's Harness API, run on the local machine:

```bash
jcode iroh proxy SERVER_ENDPOINT_ID_OR_TICKET --listen 127.0.0.1:45789
```

The command prints `Proxy URL: ws://127.0.0.1:45789/harness/v1` and `Token file: ...` (default `$JCODE_HOME/iroh/proxy-45789.token`, mode `0600`). The listener refuses any non-loopback address and requires `Authorization: Bearer <token>` on every `/harness/v1` WebSocket handshake, with no query token. Requests use the local gateway's framing unchanged, so the same client code works against the proxy and the local gateway.

Each connection opens one Harness API stream over iroh to the remote daemon using this machine's iroh identity. The remote daemon must allow this endpoint ID with `--role owner-device`; a peer that is not allowed gets a Harness error `permission_denied` with the remote reason, and a `daemon`-role peer gets the remote `permission_denied` reply. When the iroh connection drops, the local WebSocket closes with a reason so the client's reconnect logic runs; nothing is queued across the reconnect.

## Direct messages between daemons

Two daemons that allow each other with `--role daemon` also speak `jcode/federation/1` on the same endpoint. A session can message one paired session on the other daemon, and the message wakes it exactly once.

1. On each machine, allow the other daemon: `jcode iroh allow OTHER_ENDPOINT_ID ai-core --role daemon`. A peer with any other role, or none, is closed before it sends a frame.
2. On each machine, pair the two sessions. On the Mac: `jcode iroh link LOCAL_SESSION_ID fox@ai-core AI_CORE_ENDPOINT_ID REMOTE_SESSION_ID`. On ai-core, the same pair the other way round, for example `owl@mac`. The address is only how this machine names the other session. A message flows only between two sessions both owners linked. `jcode iroh unlink` removes a pairing.
3. From the Mac session, `swarm action=message to_session=fox@ai-core message=...` sends it. The tool returns once ai-core has durably accepted the message. The recipient reads it as `DM from owl@mac: ...`, using its own link's address, and its next turn starts with it. If it is busy, the turn starts when the current one ends. If the session is not open on ai-core, the message waits until it is. If ai-core is unreachable, the sender retries the same operation for two minutes and ai-core applies it once.

The pairings live in `$JCODE_HOME/federation/links`, the receipts and queued deliveries under `$JCODE_HOME/federation/inbox/`. A peer daemon cannot start a session, run a tool or read a transcript. Remote messages always wake the recipient. They accept `[#img_…]` and explicit file shares with `[#file:relative/path]` on Unix.

Set `relay_only = true` under `[iroh]` to force relay connections. `relay_blob_kib_per_sec` limits aggregate outbound blob traffic on relay paths. The default is 64 KiB/s. It applies to public and private relays, but not direct paths. Set it on the sender and restart the listener to pick up changes. Leave room for control traffic when raising it.

Blob grants admit new pulls for an hour. An admitted pull keeps its source until it finishes or its stream fails. The receiver allows up to 110 seconds for preparation and pulling. At 64 KiB/s, a relay can carry at most 6.875 MiB in 110 seconds, less after setup. The receiver refuses a larger declared attachment set before pulling. Wait for a direct path or send a smaller extract or commit range.

A receipt confirms the inbox write, not that the model turn finished. A refusal means the inbox did not commit the message. If the receipt might have been lost, the tool reports `delivery unknown` and shows the operation ID. Do not resend the same content as a new message. The tool does not report late receipt recovery to the sending session.

The receiver reserves space for all attachments before starting a pull. Saved and reserved attachments share a 4 GiB quota. Each file uses at least 4 KiB of that quota. A full receiver refuses attached messages without waking the recipient. After a pre-commit refusal, the receiver removes only the files published by that attempt and keeps the verified staging bytes for a retry.

Saved attachments are not deleted automatically. A process crash between file publication and the inbox write can leave an unreferenced file that counts toward the quota. Startup cleanup of those files is outside F3a.

## Observe and stop a seat on another daemon

Both daemons need the `daemon` role for each other and an explicit seat binding. Bind only existing sessions. A direct-message link does not grant this access.

Put one of these lines in `$JCODE_HOME/federation/roster-seats` on each daemon. Use the same 32-digit lowercase hexadecimal seat ID and the same two session IDs on both ends. Use a new seat ID for a different pairing.

```text
# Coordinator's daemon
observe SEAT_ID COORDINATOR_SESSION EXECUTOR_SESSION EXECUTOR_ENDPOINT fox@executor
# Executor's daemon
execute SEAT_ID COORDINATOR_SESSION EXECUTOR_SESSION COORDINATOR_ENDPOINT root@coordinator LOCAL_OWNER_SESSION
```

The last field is optional. Without it, the executor's own session is the local roster viewer. With it, attach the TUI to that local owner session. It sees the seat and can stop it without attaching to the executor's session. Use a mode `0600` file and replace it atomically. Remove the binding on both ends to stop sharing the seat.

The TUI shows roster rows with the pinned swarm activity. Run `/swarm stop <address>` with the address shown in the row. The `swarm` tool also shows those rows with `action=list` and can stop a seat by its qualified address from the coordinator. `Stop pending` means the request is durable, not that the executor has stopped. `Stopped` appears only after the executor confirms its local stop procedure completed. A missed heartbeat marks the link `Unreachable` separately, without changing the last reported lifecycle. `Direct` or `Relayed` identifies the selected iroh path when it is known. A snapshot repairs current state after missed events and leaves a history gap marker.

## Revoke a key

Run `jcode iroh revoke ENDPOINT_ID` on the daemon machine. The running daemon re-reads `peers` and `published` every second and when a peer connects. A revoked key's live connections close, and so do the connections of a key whose role changed. The client sees a lost connection. A missing list allows nobody. A malformed list stops the listener from starting, and if it turns malformed while the daemon runs, every peer is refused until it is fixed.

This proof of concept does not add Desktop UI, automatic pairing or reconnect, remote spawn, file transfer, or private relay management. Local sockets and existing gateway clients are unchanged.
