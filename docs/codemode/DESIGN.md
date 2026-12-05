# Code Mode result artifacts

## Data shapes

A stored result is immutable UTF-8 bytes, indexed by `result:<sha256>` within a session. The artifact contains the exact rendered text for plain/direct results and compact JSON for a typed value or a Code Mode return. A descriptor contains `handle`, `bytes`, `type`, optional `keys`, `length` and `element_keys`, and a UTF-8 `preview`. Descriptor key counts and text are bounded. The full logical result never travels in descriptor metadata. Identical bytes in a session reuse a blob. A handle is not a filesystem capability and cannot address another session.

A read request is `{handle, select}`. `select` is tagged by `kind`: `bytes {offset,limit}`, `lines {offset,limit}`, `json {pointer,offset?,limit?,fields?}`, or `search {query,offset,limit}`. Offsets start at zero. JSON `pointer` uses RFC 6901. JSON pagination is by array elements and projection is by object fields. Byte pages use base64 so arbitrary UTF-8 boundaries round trip exactly. A page reports its continuation or points to byte reads when an individual logical item cannot fit. One tool, `read_result`, serves the model and scripts.

Byte pages seek directly. Line pages scan buffered bytes and retain at most one page-sized line; oversized lines still have an exact byte fallback. Search streams physical lines and retains at most one physical line plus the page. JSON selectors deserialize the JSON tree and bound only the returned projection.

## Boundaries

- Save at the registry boundary, after dispatch and policy, before the result can enter model/tool-card history. Direct calls and batch do not receive raw oversized results. Code Mode nested calls still receive the original typed data; use the same store for oversized results and final returns. Keep result metadata small and preserve tool status and receipts. Text-only tools keep their intentional query/window limits.
- MCP `isError` is an explicit structured failure in scripts, distinct from a return whose real value is plain text. Preserve the server message and structured details if present. A client cannot recover a body the server omitted. Document `fields` and pagination.
- Persist with private permissions and an atomic publish. Use the persisted session ID as the only namespace. Archive is reversible and does not delete results. Cleanup belongs with permanent session removal, not disconnect, because a resumed session can page a result.
- Keep existing QuickJS runtime, policy gates and approval path. Layer compatible Codex script helpers and names where local authority and tool semantics match. Do not copy a second host or imply support for persistent cells unless it exists.
- Preserve honest resource ceilings (transport, VM heap and timeout) separately from the model budget. A valid result above the model budget does not become an error solely because it is large.

## Why the owner's GitLab script failed

An external GitLab MCP facade computes `{data,nextPage}`, projects `fields` first, then enforces a 48 KiB response limit. It emits `response too large to return whole` when the serialized result exceeds the cap. `fail()` sends MCP `isError: true` and text, not the rejected JSON. Base jcode converted that reply into a successful string prefixed with `Error:`. The owner's `typeof === 'string'` branch then threw it. No calls were made to the real server to confirm this. The matching message and local source establish its origin, not the running server's checkout SHA.

There was also a distinct jcode problem. `3df61ee49` delivered typed MCP results on success but left `isError` as text. `4f3114b3f` added adaptive direct MCP budgets. Baseline Code Mode requests `accept_large_output`, which bypasses those budgets, but the registry still applies its context guard to the nested call and can cut an otherwise successful JSON page into invalid JSON. The fixture has both cases: a genuinely successful oversized page and a server refusal with no page body.

## Result limit inventory

| Layer | Baseline | This change |
| --- | --- | --- |
| External GitLab facade | 48 KiB on compact `{data,nextPage}`, optional projection before the check. Separate 512 KiB subprocess capture setting. | Unchanged. Use `fields` and smaller `per_page`, following `nextPage`. |
| MCP wire (`mcp/remote.rs`) | HTTP success body and SSE receive/frame limits of 8 MiB. HTTP error body read at 8 KiB. Stdio reads newline-framed JSON-RPC without the HTTP-sized cap. | Unchanged transport resource/failure limits. |
| MCP proxy and unified `mcp call` | 8,000 estimated tokens; structured pruning or text slicing. Nested calls bypass this with `accept_large_output`. | Render the full received text, then send it through the registry boundary. |
| Registry | Near-full context check at 90%; a single result could spend 30% of window or 50,000 tokens, whichever was smaller. Withheld by default, sliced when opted in or repeated, and refused with no headroom. It applied to nested Code Mode too. | At most 16 KiB inline, or less near a full context. Recoverable notice. Nested scripts get the full value regardless of context headroom. |
| Composition | Batch dropped text past `50000 / N` bytes per child. Code Mode kept 64 KiB of logs; final report capped at 60,000 chars or opt-in estimated tokens, writing a raw spill path after rendering. | Batch and Code Mode use the same artifact store. Oversized console capture streams to a spool; returns are stored before report rendering. |
| Shell | 30,000 bytes in `format_command_output` after ordinary foreground capture. | Remove that discard. The registry decides whether to inline. |
| Producers with their own contracts | `read` defaults to 5000 lines, 2000 bytes of a long line, 256 KiB text, and 20 MiB image guard; `agentgrep` defaults to 200 match regions; `webfetch` limits fetched input to 5 MiB and normally clips rendered text at 40,000 chars. Other tool-specific query and transport limits also apply. | Distinct from the registry boundary. The artifact contains the complete result a tool actually produced, not unrequested file lines or upstream data that never reached it. Existing image/attachment handling is separate. |
| QuickJS | 64 MiB heap, 1 MiB stack, 300 s deadline, 2,000 host calls. | Jcode's hard execution deadline is 30 min. It is separate from foreground handoff. Memory, stack, call count, and transport resource limits remain. |

## Upstream comparison

- A separate JS bridge provides discoverable tool catalogs and typed tool access. Its artifact design stores spill files beside each session, with bounded display and selectable local handles. Adopt that lifecycle and streamed spill without importing another runtime or truncating stored artifacts.
- **pi-codemode:** [extension README](https://github.com/boozedog/pi-codemode/blob/a08ba0461572c57441aa4e354925ac9828d98704/README.md) describes `execute_tools` with typed QuickJS globals, explicit MCP discovery, `print`, return values and expandable UI elision. Keep compact discovery and script-side projection. Do not copy its separate TypeScript checker, configured CLI command surface, or output UI as storage.
- **Codex CLI:** [exec description](https://github.com/openai/codex/blob/902eb4c08d10aea938a829d06a0ceeb065aea952/codex-rs/code-mode-protocol/src/description.rs) exposes raw JS `exec`, `wait` for yielded cells, `tools.*`, `ALL_TOOLS`, `text`, and session `store/load`. [Tool output](https://github.com/openai/codex/blob/902eb4c08d10aea938a829d06a0ceeb065aea952/codex-rs/tools/src/tool_output.rs) passes the MCP result envelope to nested scripts, minus private `_meta`. Model outputs have separate host truncation. Jcode adapts raw `exec` and the familiar helpers to its existing runtime. It retains Jcode's typed MCP values and exceptions. It does not implement yielded cells, timers, or media helpers.

## Native Responses adapter

The provider wire pair is `{type: "custom_tool_call", call_id, name: "exec", input: source}` and `{type: "custom_tool_call_output", call_id, output}` under the [Responses API](https://developers.openai.com/api/reference/resources/responses/methods/create). The internal call still has normal argument JSON with `code: source` and provider-only provenance for replay. The model never writes this internal object on a raw call. The registry continues to route `exec` to `codemode`, with the same checks, session, and QuickJS runtime.

Two shapes are possible. A new transcript call variant would make provenance explicit but require every provider, stream consumer, and protocol translator to understand it. Keep the existing tool call type and translate at the Responses boundary instead. Mark only the native `exec` definition as text input. Accumulate raw source by call ID, encode it as regular arguments at the boundary, and persist the provenance so replay can distinguish raw calls from pre-existing function-backed `exec` calls. Keep the matching output kind when replaying. Test raw input containing quotes, newlines and non-ASCII text over a private Responses peer, alongside existing function calls.

`wait` requires a separate lifecycle change: a session-owned live cell with cancellation, deadlines, and in-flight approval handling across turns. Do not advertise `wait` until that lifecycle exists. Use Jcode's `bg` handles for foreground handoff instead.

## Foreground handoff

The agent gives its live tool task to the existing background manager and returns its task ID when the foreground budget expires. A script is neither replayed nor serialized. Use `bg` to wait for its report or cancel it. Jcode retains a 30-minute hard execution budget. Scripts that may request interactive MCP approval get a five-minute foreground grace rather than the normal configured timeout. This changes their old five-minute teardown point to a handoff, not the ownership rules for an interactive approval.
