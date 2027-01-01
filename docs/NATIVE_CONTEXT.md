# Native context for long sessions

For optional result ranking, semantic lookup, cold resume and the local
decision log, see [Choosing evidence](NATIVE_CONTEXT_RELEVANCE.md).

This opt-in experiment changes how the model sees completed tool calls. The session keeps the original order, tool call IDs, error flags and receipts. The experimental layer never runs an old command to reconstruct its output. See the [private benchmark guide](../scripts/native_context/README.md) for the measurement contract.

## Select a mode

Set one value in the existing `[compaction]` section of the configuration read by the process. Start a fresh process with that configuration. Use a separate `JCODE_HOME` for experiments. An existing daemon can still be running with its original configuration.

| Arm | Setting | Model-facing change |
| --- | --- | --- |
| A | Baseline executable | Original guard and replay |
| A0 | `native_context = "off"` | Default. No extra tool, reminders or new digests |
| B | `native_context = "links"` | One `context` tool for status, search and restore on eligible profiles |
| C | `native_context = "digest"` | B plus short result receipts before the ordinary guard (P0) |
| D | `native_context = "fold"` | C plus reversible completed groups on eligible routes (P1) |

For P0 alone, use

```toml
[compaction]
native_context = "digest"
```

For both stages, use

```toml
[compaction]
native_context = "fold"
```

For a controlled rollout, the model override wins over the provider override, which wins over the global setting. Keys match the selected execution provider and model. This example uses synthetic names from the configuration test.

```toml
[compaction]
native_context = "links"
[compaction.providers.test]
native_context = "digest"
[compaction.models.delta]
native_context = "fold"
[compaction.models.legacy]
native_context = "off"
```

### Disable and recover

Set the effective mode to `off`. Remove any enabling provider or model overrides, or change them to `off` as well. Resume the same session in a process using the new configuration.

```toml
[compaction]
native_context = "off"
```

A0 renders ordinary history without the fold overlay. An ordinary checkpoint can still cover older messages. Existing P0 receipts remain readable with `read_result` while their original files and reader permission remain available. Keep `session-tool-results` with the session, including when backing it up. Turning a feature off does not delete its files or recover externally deleted bytes. Treat a missing source as unavailable. Do not repeat an action with side effects to fill that gap.

## Who gets each operation

| Execution context | Digest | Status, search and restore | Fold |
| --- | --- | --- | --- |
| Local, persistent coordinator using Jcode text replay | C/D with authorized reader | B/C/D with both readers | D when a safe offer exists |
| Native Responses summaries | Same | Same | Disabled |
| Local swarm worker or child | Same | Own visible transcript only | Disabled |
| Session without the original `read_result` implementation or permission | Disabled | Disabled | Disabled |
| Session with only result access and no transcript permission | Eligible outputs only | Disabled | Disabled |
| Provider-owned loop, hosted turn scope, managed remote execution, SDK override, federation budget binding or migrated ownership | Disabled | Disabled | Disabled |

The live tool list, session ceiling, current policy and runtime binding take precedence over this table. No grants are enlarged. A missing or replaced reader prevents a new projection. A custom `context` implementation cannot obtain a native binding. An external client talking to the same daemon uses the owner's checks. A transport that transfers ownership is different. The cloud move and return paths reject transfers that would strand digest artifacts. The transfer remains blocked until the destination can reopen the original files.

P0 runs on completed, top-level agent calls. It recognizes specific Rust build or test progress, direct shell search and path listings, agentgrep, completed background output, batch and supported Codemode reports. It can omit repetitive progress while retaining diagnostics and exit information. It leaves source edits, unrecognized text, interrupted calls, conflicting structured data, nested program inputs and retrieval results to ordinary handling. The normal guard can still externalize those results. The digest requires at least 750 estimated original tokens, a receipt of at most 1,000, at least 128 estimated tokens saved, room under the current guard and an original of at most 2 MiB. A shorter stock preview wins. Estimates use the active token family. Output identity for storage is content based. Call identity for replay is independent of content.

## Follow one failing test across a restart

The following are illustrative arguments sent through Jcode's real tool loop. The model receives the current schema and supplies the actual IDs. The [daemon fixture](../.jcode/skills/verify-jcode/scripts/native_context.py) executes the sequence on generated diagnostics and source files.

1. On D, a local build returns long progress output, a compiler diagnostic with a source location and exit code 101. Its model-facing first line starts with `Context digest` and a `result:` handle. The UI can display the full original. A worker with the same permissions can read its own bytes.
2. Finish a group of source inspections and continue with later work. At a new user turn or completed milestone, Jcode may append one stage invitation if eligible offers total at least 4,096 estimated tokens and enough headroom remains. Declining it causes no additional model call. Workers get no invitation.
3. Ask `context` for status. Check `occupied_estimate`, `remaining_estimate`, `protected`, `candidates` and `cache`. Choose one settled candidate. Include exact facts, decisions, reversals, checks and remaining questions in the summary. Cite the result IDs returned by status.

```json
{"action":"status"}
```

```json
{"action":"fold","candidate":"<candidate>","topic":"Build investigation","summary":"Reviewed the parser call sites. Build still fails at src/item_abcd.rs:50:23 with E0001. No fix verified. Reopen the source before editing.","evidence":["<event from this candidate>"]}
```

4. The receipt reports a block ID, deferred state and before/after token estimates. It preserves one copy of the summary in the original call. The result closes the tool group. After a safe rebuild, use status to check actual projection. A receipt alone cannot establish that a request became shorter.
5. Resume in the same home after restart. Search literally within the current session, then pass a hit's source and UTF-8 byte offset to restore. The appended excerpt is historical evidence. Check the latest instruction and read the current file before changing it.

```json
{"action":"search","query":"verification id build_abcdef_root","limit":2}
```

```json
{"action":"restore","source":"<source>","offset":0,"limit":4096}
```

In a worker, search for its own diagnostic identifier. Use the offset from the search result to start near a match. `offset: 0` starts at the beginning. A block ID resolves to the first accessible result and lists other source IDs. Follow `next` for subsequent pages. For byte-exact recovery use the ordinary `read_result` tool and the handle from step 1.

```json
{"handle":"result:<sha256>","select":{"kind":"bytes","offset":0,"limit":4096}}
```

Decode `data` from base64 and follow `next_offset` until null. Verify SHA-256 over the concatenated bytes. Other selectors include `lines`, `search` with `query`, and `json` with `pointer` or `fields`. The ordinary reader caps pages at 8 KiB. Navigation redacts recognized secrets and reports redaction and incomplete pages. Search accepts up to 256 UTF-8 bytes, returns up to eight hits per page and accepts `cursor` from `next`. Restore accepts 1–4,096 bytes and requires a character boundary. Search checks a 24 MiB work budget between results and verifies artifact availability. There is no shared search index.

## Durable groups and cache behavior

- Offers cover at most six consecutive closed single-call pairs in the last 256 messages. There are at most four offers and 32 independent blocks. Topic and summary are limited to 160 and 2,400 UTF-8 bytes. Evidence is required and validated against the range. Recent groups, user corrections, active plans, pending questions, uncertain dependencies and provider-sensitive content constrain eligibility.
- The ledger belongs to the session. References bind the session, migration epoch, ordinal and a fingerprint of the canonical event. Repeated message IDs or identical output text alone cannot identify a source. The runtime checks the range, carrier, history revision, permissions, route and artifact dependencies again. A malformed ledger cannot replace the canonical transcript.
- A new fold waits for a cold boundary or an existing rebuild. Receipt and summary cost, a retrieval allowance and the suffix at risk are exposed as estimates. Projection preserves the ordinary checkpoint position. A competing compaction or invalid source can suppress a block. An active projection change invalidates provider continuation state. An explicit read appends a new result without unfolding the old range.
- P0 does not enable background or idle worker compaction. The normal context guard, reactive compaction, provider retry limits and tool accounting remain in effect. No recursive summaries or separate inference service are introduced.

## Background

The fork baseline is [f0d8550a](https://github.com/xenking/jcode/tree/f0d8550a5c49119f2d1eaaa8ec41aa15eff9d912). Design comparisons used the [v0.2 paper](https://github.com/ranxianglei/billion-context/blob/157f0ed4ddd1c03d12aa7f67e6f870cd679da1df/paper/model-driven-incremental-hierarchical-compression-training-free-multi-generational-context-management-for-long-lived-coding-agents.md), [range projection](https://github.com/ranxianglei/billion-context/blob/157f0ed4ddd1c03d12aa7f67e6f870cd679da1df/kernel/src/unit-projection.ts), [excerpt retrieval](https://github.com/ranxianglei/billion-context/blob/157f0ed4ddd1c03d12aa7f67e6f870cd679da1df/kernel/src/decompress.ts), [cache accounting](https://github.com/ranxianglei/billion-context/blob/157f0ed4ddd1c03d12aa7f67e6f870cd679da1df/kernel/src/cache-report.ts) and a [Rust session design](https://github.com/MoRanYue/billion-context-rs/blob/45af6fa27f44dd5f4fb4cbbe02d66910fa50e059/billion-context/src/session.rs). This implementation uses Jcode's own session, registry, provider replay and artifact APIs.
