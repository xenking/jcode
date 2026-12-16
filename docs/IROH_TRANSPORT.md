# Connect to a Jcode daemon by public key

An iroh-enabled Jcode can reach `jcode serve` without Tailscale, SSH, or the WebSocket gateway. It carries the existing Harness API over QUIC, directly when a path is available and through iroh's public relays otherwise.

## Pair two machines

1. Build Jcode on both machines with `cargo build --bin jcode --features iroh` and use that binary for the commands below. The feature is off in default builds.
2. On the client, run `jcode iroh identity`. Give its **Endpoint ID** to the person running the daemon. Verify IDs through a channel you trust. A ticket is a public connection hint, not a credential. Do not copy or share `$JCODE_HOME/iroh/secret.key`.
3. On the daemon machine, use `jcode iroh allow CLIENT_ENDPOINT_ID "Work laptop"`. Add this to that machine's `config.toml`:

   ```toml
   [iroh]
   enabled = true
   ```

4. Start or restart `jcode serve`. Run `jcode iroh identity` on that machine to get its ID and an ID-only ticket. Both use iroh address lookup. If lookup is slow or unavailable, use the `ticket=` value from the daemon log. It includes the addresses known at startup.
5. On the client, run `jcode iroh ping SERVER_ENDPOINT_ID`, or pass the server ticket instead. `pong` confirms the Harness handshake and ping. Rust callers use `jcode_sdk::JcodeClient::connect_iroh(target, options)` with the SDK's `iroh` feature. To share one `IrohConnection`, pass a separate `IrohTransport` to `JcodeClient::connect_with` for each API client.

Use the same `JCODE_HOME` for `iroh identity` and the client, and the same server home for `iroh allow` and `serve`. If you try both roles on one machine, use two separate homes so the two endpoints have different keys.

## Peer roles

Each allowed key has a role, set with `--role` on `jcode iroh allow`:

- `owner-device`, the default, is your own Desktop or CLI. It gets the full Harness API as a remote client and can control sessions with the daemon user's authority.
- `daemon` is another Jcode daemon. It may send only `hello`, `ping` and `list_sessions`. Every other request gets a `permission_denied` error without reaching the daemon, so the client can tell a refusal from a broken connection. `list_sessions` returns only the session IDs listed in `$JCODE_HOME/iroh/published`, one per line. The file is absent by default, so a `daemon` peer sees no sessions.

Neither role becomes the local owner UI. Pairing is not a project permission or a sandbox. Keep provider credentials on the daemon machine.

`$JCODE_HOME/iroh/peers` holds one `<endpoint-id> role=<role> <label>` line per key. A line without `role=` comes from an older release and means `owner-device`.

## Revoke a key

Run `jcode iroh revoke ENDPOINT_ID` on the daemon machine. The running daemon re-reads `peers` and `published` every second and when a peer connects. A revoked key's live connections close, and so do the connections of a key whose role changed. The client sees a lost connection. A missing list allows nobody. A malformed list stops the listener from starting, and if it turns malformed while the daemon runs, every peer is refused until it is fixed.

This proof of concept does not add Desktop UI, automatic pairing or reconnect, swarm federation, file transfer, or private relay management. Local sockets and existing gateway clients are unchanged.
