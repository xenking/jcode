# Governance daemon API

`jcode/governance/1` lets a control-plane service address seats in missions the daemon owner enrolled. It cannot list arbitrary sessions, attach as the owner UI, approve Jcode tools, or choose a path, provider account, or command to run on the host.

## Enroll a service

With an iroh-enabled build, run this on the daemon host:

```sh
jcode iroh governance controller --endpoint "$ENDPOINT_ID" --mission mission-1 \
  --bind 'mission-1=native-swarm-id'
```

`--mission` is an exact key, not a prefix or wildcard. Repeat it to set the service's full list. `--bind` names an existing native Jcode swarm. It is set only by the host owner. One native swarm cannot be bound to two missions, and a binding cannot be replaced. Without a binding, `ensure_swarm` creates a logical swarm with no seats. G1 does not provision seats. `jcode iroh revoke ENDPOINT_ID` closes the remote key's existing connections and rejects new ones. Governance keys cannot use the Harness or federation ALPNs.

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
| `subscribe` | `swarm`, `after` | `replay` stream with scoped seat changes, gaps and heartbeats |
| `get_object` | `swarm`, `object` | Scoped refusal until blob transfer is integrated |

Use a fresh 32-digit lowercase hex operation ID for each new mutation. Keep that ID and the same payload when retrying. Treat a disconnected or timed-out `submit`, or an unrecognized outcome or effect, as unknown for that operation. An unrecognized refusal reason retains its original text and is still a refusal. `send` is idempotent and uses the daemon's durable DM inbox. Sending to an authorized stopped seat returns `seat_stopped`. `stop` fences new turns and asks the runtime to cancel active turns. Retrying a committed stop returns its receipt, even after the host resumes the seat. A receipt does not prove that all external effects have stopped. Until F4d, `start` and `restore` return `start_unavailable` and `restore_unavailable`. Until F3a integration, authorized `get_object` requests return `object_transfer_unavailable`.

Snapshots and status changes carry a typed `SeatStatus`. Its JSON form is a string. Clients preserve an unrecognized status in `Unknown` with the original text.

Persist the last consumed event cursor and supply it as `after` when reconnecting. Skip an unrecognized replay item. If it carries a valid cursor later than the last consumed one, record that cursor just as for a known item. If it has no valid cursor, keep the last one. A heartbeat confirms liveness but does not advance the cursor. Use a read deadline longer than the two-second heartbeat interval. If the cursor has expired, the daemon restarted, or the daemon first sees a native binding for the mission, the stream sends `gap` for an old cursor. Read a fresh snapshot and reopen from its cursor. A new binding never replays native activity preceding its activation.
