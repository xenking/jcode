# Governance daemon API

`jcode/governance/1` lets a control-plane service address seats in missions the daemon owner enrolled. It cannot list arbitrary sessions, attach as the owner UI, approve Jcode tools, or choose a path, provider account, or command to run on the host.

## Enroll a service

With an iroh-enabled build, run this on the daemon host:

```sh
jcode iroh governance controller --endpoint "$ENDPOINT_ID" --mission mission-1 \
  --bind 'mission-1=native-swarm-id'
```

`--mission` is an exact key, not a prefix or wildcard. Repeat it to set the service's full list. `--bind` names an existing native Jcode swarm. It is set only by the host owner. One native swarm cannot be bound to two missions, and a binding cannot be replaced. Without a binding, `ensure_swarm` creates a logical swarm with no seats. G1 does not provision seats. `jcode iroh revoke ENDPOINT_ID` closes the remote key's existing connections and rejects new ones. Governance keys cannot use the Harness or federation ALPNs.

Transcript reading is a separate permission from seat status scope. It is off by default. Grant it per enrollment and per mission with `--transcript-mission MISSION`, which must also be one of the service's `--mission` scopes. Each enroll replaces the service's transcript set, so omitting the flag revokes every transcript grant. Like scopes, the daemon reloads enrollment for each request and on each subscription replay iteration; revocation stops transcript delivery on the next iteration while the seat status stream keeps the new contract. Without the permission the stream is exactly the G1 stream.

For local Unix clients, generate a private 128-bit credential without passing it on the command line:

```sh
(umask 077; openssl rand -hex 16 > "$CREDENTIAL_FILE")
jcode iroh governance controller --local-token-file "$CREDENTIAL_FILE" \
  --mission mission-1 --bind 'mission-1=native-swarm-id'
```

The local daemon serves `<daemon-socket>.gov`, protected by a mode-0600 socket and the provisioned credential. Start it after the first local enrollment. This is a restricted protocol, not an operating-system sandbox for a process running as the daemon owner. An existing credential follows changes to its service's exact scope list.

## Request and reply framing

On iroh, open a bidirectional stream per request. The authenticated endpoint determines the service. On the local socket, open one connection per request and send the credential as a JSON string frame before the request. Both entrances use a four-byte big-endian length and a JSON payload. The frame bound is 1 MiB.

An unrecognized request type, field or command returns `unsupported` without applying an effect. A `submit` refusal echoes its operation ID when readable. Stop retrying that request when an older daemon refuses it as unsupported. The stream may take a different request unless the client has closed its write side. Malformed JSON or a frame larger than 1 MiB receives one `invalid_request` refusal, then that stream closes.

| Request `type` | Fields | Reply |
| --- | --- | --- |
| `ensure_swarm` | `op`, `mission`, `spec: {}` | `ensured` with the stable `swarm` ID |
| `submit` | `op`, `seat: {swarm, seat}`, `command` | `submitted` with a receipt, refusal or unknown outcome |
| `inspect` | `swarm` | `snapshot` with opaque seat IDs, names, statuses and a cursor |
| `subscribe` | `swarm`, `after`, optional `transcript: [{seat, after}]` | `replay` stream with scoped seat changes, transcript items, gaps and heartbeats |
| `get_object` | `swarm`, `object` | Scoped refusal until blob transfer is integrated |

Use a fresh 32-digit lowercase hex operation ID for each new mutation. Keep that ID and the same payload when retrying. Treat a disconnected or timed-out `submit`, or an unrecognized outcome or effect, as unknown for that operation. An unrecognized refusal reason retains its original text and is still a refusal. `send` is idempotent and uses the daemon's durable DM inbox. Sending to an authorized stopped seat returns `seat_stopped`. `stop` fences new turns and asks the runtime to cancel active turns. Retrying a committed stop returns its receipt, even after the host resumes the seat. A receipt does not prove that all external effects have stopped. Until F4d, `start` and `restore` return `start_unavailable` and `restore_unavailable`. Until F3a integration, authorized `get_object` requests return `object_transfer_unavailable`.

Snapshots and status changes carry a typed `SeatStatus`. Its JSON form is a string. Clients preserve an unrecognized status in `Unknown` with the original text.

## Federated seats

A swarm this daemon roots can include seats hosted on another daemon (a remote spawn). `inspect` and the status stream include those seats from the federation roster: an Observe row whose coordinator session is a member of the mission's bound native swarm. Each appears once with its opaque roster seat ID and an additive `remote` object: `address` (`name@machine`), `host` (the host daemon label), `link` (`connected`, `connecting` or `unreachable`), optional `last_seen_unix_ms` and optional `stop` (`pending`, `refused` or `unconfirmed`). Local seats omit `remote`, so a client tells remote from local by that field. `status` remains a known `SeatStatus` (a remote seat with no host status yet reports `pending`); unreachability and stop progress live in `remote`. A client built for the local shape ignores unknown fields and still sees a known status, never a missing seat.

Remote changes arrive as `seat_status` items with the same optional `remote` object whenever the host status, link liveness or stop state changes, including `unreachable` and back. Their cursors share the native event sequence and resume like other status events. A roster row that disappears emits `seat_left`.

`Send` to a remote seat takes the coordinator's direct-message path under the same mission scope. One remote operation ID is derived from the governance service and the submit `OpId`, so a retry with the same submit key, including after a dropped link, returns the same receipt and the host inbox delivers once. A missing link refuses with `unavailable`; a stopped seat or a pending stop refuses `submit` with `seat_stopped`. `Stop` uses the federation stop a coordinator uses and returns `stop_accepted` with additive `stopped` and `detail`: `stopped: true` means the host proved its stop now; `stopped: false` means the stop is queued and host proof is still outstanding. A retry of a committed stop returns the same receipt.

The mission scope that gates `inspect` and `subscribe` also gates `submit`: a service enrolled for another mission cannot send or stop a remote seat, and a service outside the mission cannot discover it. This protocol has no separate read-only mission scope.

A daemon that only hosts a seat does not expose it through its own governance entrance. It has no mission binding for the coordinator's rooted swarm, and Execute (`hosted_here`) roster rows are excluded from the governance projection.

### What stays local

A remote seat's turn-by-turn transcript is journaled only on the host daemon and is not read across the federation link. A transcript-permitted subscription receives `transcript_unavailable { seat }` once per connection for each remote seat and keeps delivering local transcript items. A `transcript` resume entry for a remote seat replays nothing from the host. `get_object` and byte-backed features remain local to the daemon holding the object.

Persist the last consumed event cursor and supply it as `after` when reconnecting. Skip an unrecognized replay item. If it carries a valid cursor later than the last consumed one, record that cursor just as for a known item. If it has no valid cursor, keep the last one. A heartbeat confirms liveness but does not advance the cursor. Use a read deadline longer than the two-second heartbeat interval. If the cursor has expired, the daemon restarted, or the daemon first sees a native binding for the mission, the stream sends `gap` for an old cursor. Read a fresh snapshot and reopen from its cursor. A new binding never replays native activity preceding its activation.

## Seat transcript items

The turn loop of an observed seat is the source; the transcript is not reconstructed from stored session files. A transcript-permitted subscription observes the seats currently in the mission's bound swarm. A prompt, a completed assistant message and a tool call with its name and result are emitted when the session stores them for the turn. The turn end with its stop reason, a turn error, the turn's summed usage and its model are emitted at the turn exit that knows them. A governance journal per swarm records each item with its seat and a durable per-seat `position`. Positions start at one and continue across a daemon restart. Position zero is before the first retained item. Only completed items are sent: `transcript_prompt`, `transcript_message`, `transcript_tool_call`, `transcript_turn_end`, `transcript_turn_error` and `transcript_usage`. No token deltas or live typing are carried. A tool call item carries its name and result text, not its arguments. The stop reason is reported by the turn exit (`completed`, `failed` or `interrupted`; the value set is open). A governance stop that removes a seat still closes the turn that seat opened, with `turn_end { interrupted }`. A turn suspended for a reload writes no turn end and no usage; if the same process resumes it, it closes under the same turn id, and if the reload replaced the process the resumed part gets a new turn id because in-memory writer state does not survive a restart.

A seat's transcript begins when the daemon first observes it: stored history and records from before that moment are not emitted, like native activity before a binding. A turn already running when the seat becomes observed reports its tail items and its turn end but no usage item, because a partial total would look like a full one; usage starts with the first turn that opens while the seat is observed. Rewinds and compactions do not retract or change already-emitted records: the transcript records what happened when it was emitted and later stored messages are new records. A seat that leaves the bound swarm stops opening new observed turns; a turn that opened while observed still emits its remaining items and its end. If it rejoins, later turns emit with new facts only. Journaled records survive a daemon restart: a turn killed mid-way keeps the items already emitted, and resumes with its end recorded if it resumes while observed. Turns that run after a daemon restart before the first transcript-permitted subscribe are not recorded and leave no gap. Each record has a source identity (seat, source message id or turn id, kind), so a repeated fact never writes twice. A failed journal append never fails the turn: the seat is marked and the next append that succeeds writes a `transcript_gap` first.

For observed seats the daemon syncs each appended batch before advancing its checkpoint or notifying subscribers. On Unix it also syncs the parent directory when creating or replacing the journal. Retention syncs the replacement and saves the seat positions before retiring the old file, so positions survive even when a seat has no retained items. On startup the daemon reconciles the checkpoint with the journal. Any missing tail in a legacy or damaged journal is reported as a `transcript_gap` before later records.

Transcript items carry `seat` and `position` and never carry a status `cursor`, so a G1 client keeps its status cursor and skips the item as an unrecognized kind. Seat status items and transcript items arrive on one connection; track the two watermarks independently. A client reconnects with one `transcript` resume entry per seat it has seen, holding that seat's last applied position; seats absent from the list replay from their first retained item. The daemon retains at most 4096 journal items per swarm; older positions are evicted. A resume position before the retained range, or ahead of what the daemon emitted, receives `transcript_gap` with `resume_after` naming where the retained range resumes, followed by the retained range. Re-subscribing with `resume_after` reads the retained range again.

If a crash leaves the journal shorter than the saved checkpoint, the lost positions stay claimed so new records never reuse them. A subscriber resuming before the lost range receives the surviving records and one `transcript_gap` whose `resume_after` is the end of the lost range; the next new record carries the position after the saved checkpoint.

The daemon does not redact transcript text. OpenRig redacts at read time. The stream can therefore contain file contents, command output, whatever the agent printed, and provider error text. One text-bearing field of an item is capped at 16384 UTF-8 bytes; larger text is cut on a character boundary and the item carries `truncated: true`. A slow subscriber does not hold a turn or grow daemon memory without bound: the turn loop appends records to the durable journal, a subscriber is woken on an append (the notification carries no data; a lagged wake delivers from the journal), it receives retained items in batches, retained items are bounded per swarm, and a connection that stops reading reaches the frame write deadline and closes. Nothing durable is lost; reconnecting from the last positions resumes exactly once.
