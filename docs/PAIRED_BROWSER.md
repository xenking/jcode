# Connect a browser to the paired Harness gateway

Browser tickets are off by default. Enable them only for an origin that serves trusted code.

```toml
[gateway]
enabled = true
bind_addr = "127.0.0.1"
harness_enabled = true
harness_browser_origin = "https://harness.example.net"
```

Set one exact origin, including a nondefault port if used. Do not add a trailing slash, path, or wildcard. The gateway stays on loopback. For local tests only, an `http://` origin may use the gateway's literal loopback IP and listening port.

Terminate TLS on the same origin that serves the browser app. Proxy only the exact paths `/harness/v1/ticket` and `/harness/v1` to the local gateway over HTTP/1.1. Preserve the external `Host` and the browser's `Origin`. Forward `Authorization` for the ticket POST and support the WebSocket upgrade.

Discard inbound `X-Forwarded-Proto` at the proxy. Set it to `https` only on TLS requests. Do not forward plaintext requests to either path or expose `/pair` or `/ws` on the app origin. Do not cache ticket responses or log `Authorization`, `Sec-WebSocket-Protocol`, or ticket response bodies.

1. Obtain a paired Harness device token out of band. Send it in `Authorization: Bearer <token>` on an empty `POST /harness/v1/ticket`, using the same origin without cookies. Never put it in a URL, embed it in the app, or send it in the WebSocket upgrade.
2. Read `{"ticket":"<64 lowercase hex digits>","expires_in":30}`. No ticket response has CORS headers.
3. Open `wss://harness.example.net/harness/v1` with `new WebSocket(url, ["jcode-harness-v1", "jcode-ticket." + ticket])`. The gateway selects only `jcode-harness-v1`. Send and receive the existing Harness text frames.

A browser needs a fresh ticket for every connection attempt. A rejected origin or host gets HTTP 403. A missing or invalid credential gets HTTP 401. Tickets are usable once, last 30 seconds, and cannot be redeemed after the paired device is revoked or re-paired. The gateway returns HTTP 429 when there are eight outstanding tickets for one paired credential or 256 across the listener. Revoking a device also disconnects its active browser connections. A native Harness client still uses its existing Bearer handshake.
