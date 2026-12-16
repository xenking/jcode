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

To revoke a key, remove its line from the server's `$JCODE_HOME/iroh/peers` and restart the daemon. The listener reads the list at startup. Missing lists allow nobody, and malformed lists prevent the iroh listener from starting.

An allowed peer can control sessions with the daemon user's authority. It cannot become the local owner UI. Pairing is not a project permission or a sandbox. Keep provider credentials on the daemon machine.

This proof of concept does not add Desktop UI, automatic pairing or reconnect, swarm federation, file transfer, or private relay management. Local sockets and existing gateway clients are unchanged.
