# First-request prompt audit

> **Integration note, 2026-12-08.** The tables below were measured on the `prompt-lean` branch alone at `750528ca9`. The merged tree at `3974430ef` differs in three ways. The 20 tool-definition trims listed under "Owned tool definitions" were reverted, because they removed wording that tests pin on purpose. The rule to emit independent tool calls in one response is now shared by every family, so the OpenAI workflow section is 441 bytes, not 348. `user_response` is not advertised without a Desktop client. Measured wire bytes on the merged binary against base `f55686d29`, main session:
>
> | Route | Static system | Tool array | Raw HTTP body |
> |---|---:|---:|---:|
> | GPT-6.1-Sol | 32,679 → 20,978 | 36,875 → 34,952 | 71,011 → 57,258 |
> | Claude Opus 5.5 | 32,679 → 20,648 | 45,656 → 43,627 | 79,761 → 65,571 |
> | DeepSeek V4.1 Flash | 32,679 → 20,648 | 46,498 → 44,440 | 80,379 → 66,160 |
>
> `task` workers: body 64,336 → 50,704, 74,240 → 60,168 and 74,796 → 60,695. The remaining tool-array saving comes from `swarm`, `todo`, `ask`, `schedule`, `websearch`, `desktop`, `skill_manage` and the hidden `user_response`. On the same requests OpenAI carried `parallel_tool_calls: true`. One sample per route and role.

The first request carries less instruction and schema text without dropping tools, repository instructions, or any of the 109 discovered model-invocable skill names. The system prefix fell by 11,739 to 12,031 measured wire bytes across the six requests. This is a request-size result, not a token, latency, cost, or task-success result.

## Capture method

Build revisions `f55686d29` and `750528ca9` with `justrust build --profile selfdev --bin jcode` in an isolated target. Set `JCODE_BUILD_GIT_HASH` from `git rev-parse --short HEAD` and `JCODE_BUILD_GIT_DIRTY=0` on a clean revision. The dev build otherwise can reuse a stale version string. Use [the loopback fixture](scripts/capture_init_prompt.py) on macOS arm64. It launches the CLI and a private daemon with isolated `HOME`, `JCODE_HOME`, `TMPDIR`, socket, fake keys, and `JCODE_TEST_SESSION=1`. It links the owner's global `AGENTS.md` and skills, and reads the checkout's `AGENTS.md` and project skills. It does not load the owner's config or credentials. It sets Code Mode on for both revisions. It sends a real `swarm spawn` with profile `task` on each route. Measure one first POST per route, role, and revision. No synthetic worker writes to the checkout. The OpenAI route uses Responses, Claude uses Messages at a custom endpoint, and DeepSeek uses OpenCode Go's compatible Chat Completions route. The fake Claude worker also needs `ANTHROPIC_BASE_URL` because worker credential selection clears the Jcode-specific profile URL.

```sh
PYTHONDONTWRITEBYTECODE=1 python3 docs/research/harness-efficiency/scripts/capture_init_prompt.py "$BASE_BIN" "$OUT/before"
PYTHONDONTWRITEBYTECODE=1 python3 docs/research/harness-efficiency/scripts/capture_init_prompt.py "$LEAN_BIN" "$OUT/after"
PYTHONDONTWRITEBYTECODE=1 python3 docs/research/harness-efficiency/scripts/measure_init_prompt.py "$OUT/before" "$OUT/after"
```

The first number in each pair is the before state. The body and tool arrays are exact byte slices of the uncompressed HTTP JSON. System and history text counts are decoded UTF-8 from those same requests. Static section counts include the separator before the next section. Do not add the decoded counts to the raw body. Raw captures stay local because they contain the owner's instructions. The earlier [audit](jcode-harness-audit.md#1-system-prompt-assembly-and-first-request) captured a different checkout and catalog.

## Before and after on the wire

| Route | Role | Static system, measured wire bytes | Tool array, measured wire bytes | Raw HTTP body, measured wire bytes |
|---|---|---:|---:|---:|
| GPT-6.1-Sol, `openai-api` | main | 32,679 → 20,885 | 36,875 → 35,634 | 70,775 → 57,712 |
| GPT-6.1-Sol, `openai-api` | task | 33,048 → 21,309 | 29,675 → 28,779 | 64,105 → 51,439 |
| Claude Opus 5.5, `anthropic-api` | main | 32,679 → 20,648 | 45,656 → 43,254 | 79,528 → 65,060 |
| Claude Opus 5.5, `anthropic-api` | task | 33,048 → 21,072 | 39,608 → 37,551 | 74,007 → 59,939 |
| DeepSeek V4.1 Flash, `opencode-go` | main | 32,679 → 20,648 | 46,498 → 44,096 | 80,146 → 65,678 |
| DeepSeek V4.1 Flash, `opencode-go` | task | 33,048 → 21,072 | 40,363 → 38,306 | 74,563 → 60,495 |

### Static section inventory and cuts

All sizes are decoded measured wire bytes. Where the family columns agree, one cell covers all three routes.

| Section | Main, before → after | Task, before → after | What the model uses it for and why the cut is safe |
|---|---:|---:|---|
| Identity | 157 → 69 | 157 → 69 | Keep the Jcode coding assistant identity. Remove the repository URL and redundant intensity adjectives. Neither serves a model action. |
| Autonomy and persistence | 905 → 627 | 905 → 627 | Track work, finish and fix it, respect intent, ask only when blocked, pause on irreversible actions, and keep the summary short. Merge repeated autonomy and blocking rules. |
| Coding | 269 → 188 | 269 → 188 | Keep commit cadence, delegation, noninteractive commands, and file edits through file tools. Delete examples for nonexistent `replace` and duplicate edit-tool names. |
| Common tool selection | 742 → 393 | 461 → 167 | Keep direct file reads, swarm coordination, shell scope, and gated native UI consent. Remove argument names already in schemas. Move family-specific routing out of this section. |
| Constraints | 157 → 132 | 157 → 132 | Keep punctuation constraints, academic help, and avoidance of regrettable actions. Shorten the phrasing. |
| Previous Code Mode module | 653 → 0 | 653 → 0 | Remove the duplicated shared block. The runner's schema still teaches raw source, tool introspection, and output paging. Keep workflow choice in the next row. |
| Family tool workflow | 0 → 348 OpenAI or 111 Claude/DeepSeek | 0 → 348 OpenAI or 111 Claude/DeepSeek | Add only the applicable steering. The table below gives the shipped rules and their measured basis. |
| Mermaid | 51 → 51 | 51 → 51 | Tell the model which fenced diagram syntax renders. |
| Task profile | 0 → 0 | 650 → 650 | Set implementation scope, preserve unrelated edits, verify behavior, and report risks. |
| Project `AGENTS.md` | 10,895 → 10,895 | 10,895 → 10,895 | Keep the repository's rules byte for byte. |
| Global `AGENTS.md` | 2,129 → 2,129 | 2,129 → 2,129 | Keep the owner's rules byte for byte. |
| Skill catalog | 16,721 → 6,053 | 16,721 → 6,053 | Keep all 109 model-invocable names. Shorten the common heading and share the description budget. Do not send skill bodies until requested. |

Empty gated headings and fully gated blocks now leave no text or blank sections. This is a 0-byte cut in these six requests because their relevant sections still contain rules. A regression test covers an empty parent and child. An unavailable `skill_manage` also removes the entire catalog. Self-development instructions, explicit model appends, prompt-file overlays, preferred-tool files, SDK custom text, active skills, recalled memory, and screen context were absent in this fixture: 0 measured wire bytes before and after. Their behavior was not cut.

### First history and protocol fields

| Section | OpenAI main | OpenAI task | Claude main | Claude task | DeepSeek main | DeepSeek task | Reader and purpose |
|---|---:|---:|---:|---:|---:|---:|---|
| Session context, decoded measured wire bytes | 277 → 265 | 277 → 265 | 277 → 265 | 277 → 265 | 277 → 265 | 277 → 265 | Model. Keep date, time zone, platform, one build identity, working directory, and Git state. |
| Version line within session context, decoded measured wire bytes | 49 → 37 | 49 → 37 | 49 → 37 | 49 → 37 | 49 → 37 | 49 → 37 | Model. `jcode_build_meta::version()` already supplies the SHA. Remove the second copy. |
| Timestamp and initial prompt, decoded measured wire bytes | 78 → 78 | 49 → 49 | 78 → 78 | 49 → 49 | 78 → 78 | 49 → 49 | Model. Supply the timestamped user goal or delegation brief. |
| Assigned todo lane, decoded measured wire bytes | 0 → 0 | 175 → 175 | 0 → 0 | 175 → 175 | 0 → 0 | 175 → 175 | Worker model. Supply the authoritative lane and item. |
| `input` or `messages` value, raw measured wire bytes | 521 → 509 | 671 → 659 | 495 → 483 | 645 → 633 | 33,521 → 21,455 | 34,048 → 22,037 | Provider and model. Wrap history. On DeepSeek, this also carries the system message. |
| Separate `instructions` or `system` value, raw measured wire bytes | 33,067 → 21,253 | 33,444 → 21,685 | 33,140 → 21,086 | 33,517 → 21,518 | 0 → 0 | 0 → 0 | Provider and model. Wrap the separately transmitted system prompt. |
| Remaining keys, options and punctuation, raw measured wire bytes | 312 → 316 | 315 → 316 | 237 → 237 | 237 → 237 | 127 → 127 | 152 → 152 | Provider. Supply model, stream and reasoning options, cache identifiers and JSON framing. Values can vary between runs. |

### Owned tool definitions

Values are raw measured wire bytes for full tool objects. Where present in `task`, the object size equals `main` on the same route. `n/a` means absent from that route's first request, not removed by the change. OpenAI still defers eleven rarely used definitions. The task profile still omits `macos_computer_use` and `rollout_wait`.

| Tool | OpenAI | Claude | DeepSeek | What was cut and why it is safe |
|---|---:|---:|---:|---|
| `agentgrep` | 1,733 → 1,552 | 1,438 → 1,257 | 1,467 → 1,286 | Remove repeated modes and obvious limits. Keep file requirement, query semantics, and trace example. |
| `applet` | 1,128 → 1,003 | 1,177 → 1,052 | 1,206 → 1,081 | Replace the redundant constructor list with `action=catalog`. Keep widget triggers and a tested Express example. |
| `apply_patch` | 332 → 304 | 273 → 245 | 302 → 274 | Remove the label repeating `patch_text`. Keep both supported patch formats. |
| `bg` | 1,784 → 1,682 | 1,669 → 1,567 | 1,698 → 1,596 | Shorten descriptions already evident from action and field names. Keep defaults, wait and progress behavior. |
| `browser` | n/a | 1,335 → 1,325 | 1,364 → 1,354 | Group input actions already enumerated. Keep setup order, scope and distrust of page content. |
| `calendar` | n/a | 1,770 → 1,630 | 1,799 → 1,659 | Remove the repeat of event actions and list-window default. Keep input formats, defaults and confirmation. |
| `conversation_search` | n/a | 487 → 373 | 516 → 402 | Remove labels that repeat query, turn bounds and stats keys. |
| `edit` | 815 → 643 | 704 → 532 | 733 → 561 | Remove labels already expressed by key names and cardinality. Keep ordering and the single-match rule. |
| `gmail` | n/a | 1,276 → 1,231 | 1,305 → 1,260 | Shorten OAuth, draft revision and attachment descriptions. Keep recipient syntax, draft retention and confirmation. |
| `jcode_docs` | n/a | 665 → 536 | 694 → 565 | Remove duplicate enum action descriptions. Keep default, required arguments and exact bundled path. |
| `load_tools` | 418 → 406 | n/a | n/a | Shorten the directive. Keep the complete list of deferred tool names. |
| `macos_computer_use` | 3,717 → 3,411 | 3,009 → 2,703 | 3,038 → 2,732 | Remove the repeated action list and coordinate unit. Keep consent, Accessibility preference and discovery. |
| `maintainer_feedback` | n/a | 1,008 → 777 | 1,037 → 806 | Drop explanations of obvious enum values. Keep telemetry behavior, approval and privacy. |
| `mcp` | 1,793 → 1,560 | 1,810 → 1,577 | 1,839 → 1,606 | Remove repeated action and server/transport labels. Keep raw call arguments, CLI OAuth and credential precedence. |
| `memory` | n/a | 747 → 689 | 776 → 718 | Remove the repeated action label and shorten the result limit. Keep its minimum and recall default. |
| `panel` | n/a | 950 → 744 | 979 → 773 | Remove repeated default and field labels. Keep exclusivity, same-session panel IDs, and relative paths. |
| `rollout_wait` | 584 → 545 | 525 → 486 | 554 → 515 | Shorten transaction field labels. Keep pinning, reload and direct-call constraints. |
| `session_search` | n/a | 2,625 → 2,437 | 2,654 → 2,466 | Remove repeated labels. Keep inclusive bounds, zero-based index, image addressing and raw-tool search semantics. |
| `webfetch` | n/a | 353 → 301 | 382 → 330 | Remove URL and format labels already expressed in keys and enum. Keep timeout units. |
| `write` | 339 → 296 | 328 → 285 | 309 → 266 | Remove two field labels that repeat the keys. Make overwrite behavior explicit. |

## Family defaults and catalog budget

The data shape is one table of `(TokenFamily, FamilyPrompt)`. Each entry has a cache key, gated tool-preference text, and whether to retain the standard tool workflow. Resolve the family from the model ID, not the transport. With the stock base, append family guidance first and matching `[[agents.model_prompts]]` appends next. A matching `replace` suppresses the stock guidance. Project or global base overrides also suppress it. An unknown family keeps the standard workflow without the OpenAI edit preference. The existing prompt snapshot freezes the text and resolved key on the first request. A model swap within the same prompt key can keep the prefix. Changing a config file alone does not rewrite it.

| Family | Shipped rule | Measurement that informed it |
|---|---|---|
| OpenAI | Search code with `agentgrep`. Use Code Mode for 5+ calls, dependent chains, loops or large summaries. Use `batch` when independent results must be returned verbatim. Prefer `apply_patch` for multi-hunk edits. | GPT-6.2-Sol and GPT-6.1-Sol workers sent 11.0% and 13.7% of calls to `exec`. Across measured families `apply_patch` failed 1.2% versus 4.5% for `edit`. |
| Claude | Emit independent tool calls in one response. Wait for results before making dependent calls. | Claude workers made 69.1% to 75.2% of calls in bash and used each steered wrapper below 1%. Native concurrent calls occurred in 7.1% of sampled tool responses. |
| DeepSeek | Emit independent tool calls in one response. Wait for results before making dependent calls. | DeepSeek Flash workers made 68.3% of calls in bash with each steered wrapper below 1%. Native concurrent calls occurred in 5.2% of sampled tool responses. |

Sources: [tool use and parallel calls](README.md#tool-use-by-family-under-the-same-prompt) and [edit error counts](usage-measurement.md#tool-demand-bytes-and-failures). Those observations inform the defaults; they do not prove a causal effect or rank models.

The catalog cap is 6,144 decoded wire bytes, about 37% of the measured 16,721-byte baseline. Reserve room for names and share the remainder across descriptions. Limit each description to 120 decoded wire bytes even in a small catalog. Clip on UTF-8 boundaries. If names alone exceed the cap, show `skill_manage` with `action: list` instead of a partial index. Large list results can use the existing saved-result paging. The permission check is the same `list_for_model()` filter used by the loader. A user-only installed skill was absent from the captured index. All 109 names present in the before state remain present in the measured after state.

## Verification and limits

- The six first requests and the three root continuations passed the wire assertions. Each main continuation kept the exact static text and the same tool definitions. Only OpenAI received the wrapper/patch preference. Only Claude and DeepSeek received the independent-call rule. Every eager tool name, parameter shape, required key, enum, and bound matched its baseline. Excluded tools were unchanged.
- A fixture using real `[[agents.model_prompts]]` TOML verified that `replace` suppresses OpenAI defaults and `append` follows Claude defaults in main and task. The worker role profile stayed active.
- Rust checks passed in isolated test homes. The two cache and late-skill fixtures now register the real loader rather than expecting an empty registry to advertise skills.

| Command (add the private `--target-dir`) | Result |
|---|---|
| `justrust test --profile selfdev -p jcode-base -p jcode-app-core --lib prompt` | 173 passed, including prompt freeze and restore. |
| `justrust test --profile selfdev -p jcode-base --lib config::` | 145 passed. |
| `justrust test --profile selfdev -p jcode-base --lib skill::` | 41 passed. |
| `justrust test --profile selfdev -p jcode-applet-types --test express` | 7 passed. |
| `justrust clippy --profile selfdev -p jcode-base -p jcode-config-types -p jcode-app-core -p jcode-applet-types --all-targets` | Passed with warnings in unchanged code. |
| `deslop-please --allow .deslop-please.allow` | Workspace reported 93 diagnostics. The only diagnostic in a changed file was the `AgentsConfig` module's existing function census. That file changed documentation only. |
| `python3 scripts/check_private_refs.py` | Reported 17 matches in unchanged research files from the base revision. |

The private OpenAI fixture hit a startup credential-selection race on both revisions. Retrying with a fresh isolated home reached the endpoint. No routing code changed.

## What stayed intact

Account routing, tool capabilities, profile instructions, remembered context, explicit owner text, and confirmation rules are unchanged. The wire comparison checks serialization and cache-prefix stability. Skill tests and the owner capture check that user-only skills stay out of the model catalog. These checks do not measure model compliance, external providers, remote cache hits, or regressions in completion quality.

Code and fixture commit: `750528ca9`. Cache regression test commit: `379b67e40`. The report is a separate commit. The branch was not pushed, and the shared daemon was not restarted.
