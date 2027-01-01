# Choosing evidence for a long session

This experiment builds on [native context](NATIVE_CONTEXT.md). A result can be
shortened only through the existing digest policy. The original must remain
available to the current reader. Choosing evidence never executes an old
command, changes a saved user message or grants access to a source.

## Start with a disposable home

Use a fresh process and a private absolute `JCODE_HOME`. Pick **one** example
below for its `config.toml`. Omitted keys take their defaults. In an existing
configuration check the matching `[compaction.providers.NAME]` and
`[compaction.models.NAME]` overrides too. The model wins over the provider.
Each key resolves independently. A provider-owned loop or restricted session
can further limit the effective mode. Follow the [route table](NATIVE_CONTEXT.md)
for worker, signed history and native summary restrictions.

### A0

This is the default. There is no extra tool, history scan or weight load.

```toml
[compaction]
native_context = "off"
native_ranking = "off"
native_semantic_search = false
native_cold_resume = false
```

### C

Use P0 and the original deterministic digest rules.

```toml
[compaction]
native_context = "digest"
```

### D

Allow P0 and agent-requested folding of eligible completed groups. A receipt
can remain deferred while the old prefix is warm.

```toml
[compaction]
native_context = "fold"
```

### C-L

Prefer lexical matches, including exact symbols, paths and diagnostics.
No model is required.

```toml
[compaction]
native_context = "digest"
native_ranking = "lexical"
```

### C-Q

Use local attention on eligible tool output. Check the effective mode, since
a missing or slow model can lead to lexical selection.

```toml
[compaction]
native_context = "digest"
native_ranking = "neural"
```

### C-H

Fuse lexical and attention ranks over the same candidates.

```toml
[compaction]
native_context = "digest"
native_ranking = "hybrid"
```

### B-S

Allow semantic lookup alongside literal search, with original tool output.
The same switch works under `digest` and `fold`.

```toml
[compaction]
native_context = "links"
native_semantic_search = true
```

### D-K

Allow historical excerpts after a new goal at a safe cold boundary on a
fold-capable root. Result ranking and semantic search stay off.

```toml
[compaction]
native_context = "fold"
native_cold_resume = true
```

### D-H-S-K

Enable all four experimental changes. K requires a confirmed projection
and eligible sources. A switch alone cannot force it to run.

```toml
[compaction]
native_context = "fold"
native_ranking = "hybrid"
native_semantic_search = true
native_cold_resume = true
```

## Build and provision local inference

From the checkout root, build the default backend, the CPU backend, or the
Apple Metal backend. The first command has no inference dependency. Use
separate target directories when comparing binaries.

```bash
justrust build --locked --profile selfdev -p jcode --bin jcode
justrust build --locked --profile selfdev -p jcode --bin jcode --features context-scorer
justrust build --locked --profile selfdev -p jcode --bin jcode --features context-metal
```

Provision [Qwen3-1.7B-Base](https://huggingface.co/Qwen/Qwen3-1.7B-Base/tree/ea980cb0a6c2ae4b936e82123acc929f1cec04c1)
under its Apache-2.0 license in a **new**, private directory. No model is
bundled. Only the following manual preparation needs a connection to the
model host. For a disconnected machine, copy the five verified files and
repeat the checksum check there. Use regular files.

```bash
set -eu
umask 077
MODEL="$(mktemp -d "$HOME/native-qwen.XXXXXXXX")"
MODEL="$(cd "$MODEL" && pwd -P)"
REV=ea980cb0a6c2ae4b936e82123acc929f1cec04c1
CHECKS="$PWD/scripts/native_context/reference/SHA256SUMS"
for file in LICENSE config.json tokenizer.json tokenizer_config.json model.safetensors
do
  curl --fail --location --proto '=https' --proto-redir '=https' --retry 3 \
    "https://huggingface.co/Qwen/Qwen3-1.7B-Base/resolve/$REV/$file" \
    --output "$MODEL/$file"
done
(cd "$MODEL" && shasum -a 256 -c "$CHECKS")
export JCODE_CONTEXT_SCORER_DIR="$MODEL"
export JCODE_CONTEXT_SCORER_DEVICE=metal
```

For a persistent local installation, place the same verified files in
`models/context/qwen3-1.7b-base-ea980cb0` under the active absolute `JCODE_HOME`
(default `~/.jcode`). The server checks this directory when
`JCODE_CONTEXT_SCORER_DIR` is unset. An explicit absolute path takes precedence.
An empty or relative override disables checkpoint lookup. The Metal build
selects Metal on macOS by default. Installing weights alone does not enable
ranking, search or cold resume.

Choose `cpu` for the CPU build. The optional runtime loads only local
safetensors, configuration and tokenizer files. It verifies their digests and
runs a partial forward pass in Rust. It never generates tokens or contacts a
model service. See [scorer bounds, attribution and parity checks](../crates/jcode-context-scorer/README.md)
and the [independent reference](../scripts/native_context/reference/README.md).

The default deadline is 2,000 ms, including queue and first load. A process
has one inference owner and at most three waiting tickets. Request text
travels only after admission. Each call owns its prefix cache. Cancellation
is cooperative. A running kernel may finish later, but its late scores cannot
change the result. Oversized inputs, unsupported devices, bad files and
queue pressure can all prevent neural scoring.

For **isolated measurements** set `JCODE_CONTEXT_SCORER_TIMEOUT_MS=60000`
and add `auto_background_timeout_ms = 65000` under `[tools]` in every arm.
These settings let a cold load finish within a foreground call. They change
latency and must be reported separately from default operation. Explicit
timeouts are capped at 120,000 ms. Zero forces a timeout for testing.

## What the model receives

- **Results.** The caller captures a bounded goal before dispatch. Independent
  calls can have different goals. Ranking operates on eligible final search,
  path and diagnostic groups, including safe background, batch and code-mode
  output. Reads, patches, interactive work, restoration and ambiguous output
  stay with their existing handlers. The selector reserves mandatory rows,
  keeps file and subtask boundaries, then spends the remaining budget on
  original excerpts in source order. A shared pool of at most 1,024 candidates
  gives exact identifiers priority before sampling. H adds the reciprocal of
  60 plus each rank, with equal ranks for ties. Header and omission costs count.
  The ranked body also has a byte ceiling of four times its token budget,
  so an underestimated unbroken word cannot consume an unbounded page.
  A high rank does not guarantee that a complete row will fit. Use
  `read_result` with the receipt to inspect remaining source pages.
- **Search.** With S active, `{"action":"search","mode":"semantic","query":"why did the lease expire?"}`
  is a `context` call. Omitting `mode` preserves literal lookup. Exact hits get
  precedence. The bounded scan samples episodes, considers up to 48 sources
  and 96 passages, and can miss relevant material. Semantic pages contain up
  to eight excerpts. Honor incompleteness and historical provenance. Follow
  the returned restore arguments to verify a hit. Start again without a
  cursor after a stale-cursor error. A model failure can yield `exact_fallback`.
  No permanent semantic index is built.
- **Resume.** K considers a fresh user message only when the existing cache
  and projection guards allow rebuilding. The selector looks for a reference
  to the past, a code identifier or corroborating distinctive terms. This
  conservative test can miss implicit paraphrases. The selected evidence goes
  on the corresponding fold receipt and remains marked as historical. It is
  limited to four excerpts and 768 estimated tokens in total, subject to
  available space and a generation reserve. The journal keeps canonical
  tool pairs. Losing access, a stale prefix or a timeout can leave the old
  projection unchanged. A later warm send does not recompute the selection.
  Recheck current files, decisions and permissions before acting on a hit.

## Inspect decisions without another model request

Set `JCODE_CONTEXT_SELECTION_TRACE=1` before starting a disposable process
with an explicit private `JCODE_HOME`. This local opt-in observer appends
`context_selection_v1.jsonl`. Read existing metadata directly or use the
synthetic fixture below. Do not start a conversation to inspect a record.

```bash
jq -c '{phase,state,requested,effective,fallback_reason,fallback_applied,
        available,map_truncated,incomplete_source,volumes,elapsed_ms,queue_ms}' \
  "$JCODE_HOME/context_selection_v1.jsonl"
jq '.vectors[] | {name,expected_exact_map,decision}' \
  tests/fixtures/context_selection_v1/examples.json
justrust test --locked -p jcode-app-core --lib context_selection::trace
```

The [server DTO](../crates/jcode-app-core/src/context_selection/trace.rs)
exports `Decision`, `Identity`, `Volumes`, `Range` and `SelectionState` through
`jcode_app_core::context_selection`. The
[versioned vectors](../tests/fixtures/context_selection_v1/examples.json)
are pinned by the [round-trip test](../crates/jcode-app-core/src/context_selection/trace/tests.rs).
Their SHA-256 is `d6892efe7b3b3ce6c409195238de2ff8702f6eea8aab864621113319e5140f2b`.
A consumer can use these objects without running a model or loading a session.

A decision identifies one representation. Scope hashes and row IDs confer
no source access. Retain unknowns on legacy, unavailable, partial or
hypothetical records. A missing line map is unknown. Check `exact_map()`
before interpreting omissions. Line ranges start at one and include both
ends. Byte spans use half-open UTF-8 offsets starting at zero. Generated
headers and gap markers have no original line. Ranks are ordinal. Savings
use the recorded units and may be negative. Distinguish a fallback that
shortened a result from returning stock output. On result records,
`effective = "digest"` with `fallback_applied = true` identifies the installed
P0 reduction. The ordinary overflow guard uses `effective = "stock"` and
`fallback_applied = false`. An offer, deferred fold and
actual projected send are different stages. The fixture describes all
three. A real P1 send requires the separate request evidence described in
the [measurement guide](../scripts/native_context/README.md).

Records are limited to 96 ranges and 16 KiB. The local observer stops writing
when its 64 MiB file limit is reached. Delivery is best effort. An absent
trace leaves activation unknown. Keep the file private and count
missing observations explicitly. No trace data goes into model messages.

## Disable and recover

To keep P0/P1, set `native_ranking = "off"` and both new booleans to
`false` everywhere they resolve. For a full rollback use A0, including
matching overrides. Start a fresh process with those settings and unset the
scorer and trace variables. A fresh process releases the resident model.
Use the [rollback procedure](NATIVE_CONTEXT.md) for existing receipts and
access checks. Keep the original home and artifacts until recovery is verified.
