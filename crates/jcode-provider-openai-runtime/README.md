# OpenAI Responses transport

By default, a tool wait or other gap between responses does not expire a
healthy persistent WebSocket. Background keepalive checks the socket during
the pause. Before reuse, if there has been no socket activity for 15 seconds,
the client runs a ping/pong health check with a 1.5-second budget. If that
check fails, the client reconnects before sending the request. The 50-minute
maximum connection age still applies, as do the credential and route-key
checks for continuation.

Set `JCODE_OPENAI_WS_IDLE_RECONNECT_SECS` to a positive integer to opt into
rotation after that many seconds without a completed model response, even
if keepalive succeeds. An unset or invalid value, or `0`, disables this idle
rotation. It does not disable health checks or the maximum age. Reusing the
socket preserves the response chain, not a guarantee of upstream cache hits.
