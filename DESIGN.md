# Paired Harness multiplexing
1. A tab carries its own attachment, request IDs, history and live events. The Desktop state link syncs layout. Discovery and accounts use short-lived calls.
2. At limit four, the isolated WORK build attached four of 17 tabs and refused layout sync and session creation. Raising the ceiling retains that failure mode.
3. Multiplex instead of detaching idle tabs: inactive tabs still need their own session events, and the state link cannot replace them.
4. Desktop shares one authenticated WebSocket per paired origin and credential across tabs, machine state, and short-lived requests.
5. The gateway counts physical sockets. A separate per-socket logical-channel bound protects bridge resources.
6. `/harness/v1` keeps its legacy text protocol unless the gateway echoes the client's mux upgrade header.
7. Binary Open, Data and Close frames tag chunks with a channel ID. The existing bridge reads each independent stream as NDJSON.
8. Reuse scoped-token checks, revocation, keepalive and account masking. Bound queues and isolate slow or closed logical streams.
9. After transport loss, existing clients reopen logical streams on one new socket. A capacity refusal on a tab is not a machine disconnect.
