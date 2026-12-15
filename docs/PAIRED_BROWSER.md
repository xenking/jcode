# Connect a browser to the paired Harness gateway

## Open locally

After a paired macOS install, run `jcode web` on the daemon machine. It opens the system browser. You do not have to run a web server, build anything or copy a device token. If the browser gateway is off, the command prints the settings rather than changing them.

Set these values in the existing `[gateway]` section of `~/.jcode/config.toml` once and restart the daemon after saving. If you use another port, match it in both places. Use a literal loopback IP, not a public interface.

```toml
[gateway]
enabled = true
harness_enabled = true
bind_addr = "127.0.0.1"
port = 7643
harness_browser_origin = "http://127.0.0.1:7643"
```

The page has the authority of a paired Harness device. The CLI checks the active gateway first. It opens a URL with a single-use, five-minute Harness invitation in the fragment, not in the request path or query string. The page removes the fragment, exchanges the invitation locally and keeps the device credential in memory. Do not share the launch URL. Starting again pairs the same `local-desktop-web` device and disconnects its old tab. To revoke it, use `jcode pair --revoke local-desktop-web`. Closing or reloading the page loses unsent drafts.

## Optional remote terminal

Terminals are **off by default**. On a Unix daemon, set `harness_browser_terminal = true` in the existing `[gateway]` section only if every paired Harness browser using the trusted origin may open a shell as the daemon user. Restart the daemon after changing this setting. The shell starts in the attached session's directory. **That directory is not a sandbox.** The shell can access whatever the daemon user can access. This is not a read-only preview or an agent tool. No CLI switch or browser request can grant this permission.

The button appears only when the gateway advertises `browser_terminal_v1` to an authenticated browser ticket. Native Bearer, phone, stdio and ordinary IPC clients do not receive it. Each browser connection gets at most one PTY, with eight slots across the daemon. The server accepts 2–400 columns and 2–160 rows, 4096 bytes per input and 16 KiB per read. The client stops polling on close. A 120-second gap between terminal operations expires the PTY. Closing the pane, changing sessions, dropping the socket or revoking the device ends the terminal. Reconnection does not recreate it or resend input. Detached processes are not a supported lifecycle guarantee.

## Remote HTTPS access

Browser tickets are off by default. Enable them only for an origin that serves trusted code.

```toml
[gateway]
enabled = true
bind_addr = "127.0.0.1"
harness_enabled = true
harness_browser_origin = "https://harness.example.net"
```

Set one exact origin, including a nondefault port if used. Do not add a trailing slash, path, or wildcard. The gateway stays on loopback. Only a direct `http://` connection on the daemon machine may use the gateway's literal loopback IP and listening port.

Terminate TLS on the same origin that serves the browser app. Proxy only the exact paths `/harness/v1/ticket` and `/harness/v1` to the local gateway over HTTP/1.1. Preserve the external `Host` and the browser's `Origin`. Forward `Authorization` for the ticket POST and support the WebSocket upgrade.

Discard inbound `X-Forwarded-Proto` at the proxy. Set it to `https` only on TLS requests. Do not forward plaintext requests to either path or expose `/pair` or `/ws` on the app origin. Do not cache ticket responses or log `Authorization`, `Sec-WebSocket-Protocol`, or ticket response bodies.

1. Obtain a paired Harness device token out of band. Send it in `Authorization: Bearer <token>` on an empty `POST /harness/v1/ticket`, using the same origin without cookies. Never put it in a URL, embed it in the app, or send it in the WebSocket upgrade.
2. Read `{"ticket":"<64 lowercase hex digits>","expires_in":30}`. No ticket response has CORS headers.
3. Open `wss://harness.example.net/harness/v1` with `new WebSocket(url, ["jcode-harness-v1", "jcode-ticket." + ticket])`. The gateway selects only `jcode-harness-v1`. Send and receive the existing Harness text frames.

A browser needs a fresh ticket for every connection attempt. A rejected origin or host gets HTTP 403. A missing or invalid credential gets HTTP 401. Tickets are usable once, last 30 seconds, and cannot be redeemed after the paired device is revoked or re-paired. The gateway returns HTTP 429 when there are eight outstanding tickets for one paired credential or 256 across the listener. Revoking a device also disconnects its active browser connections. A native Harness client still uses its existing Bearer handshake.
