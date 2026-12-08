# Jcode harness overhead at a1ad56731

**PASS | Scope.** At audit start, `HEAD` and the local `origin/master` ref both resolved to `a1ad56731f03190654e9c5a62f6d173d82442b57`. The worktree and installed macOS arm64 binary stayed pinned to that SHA; the remote-tracking ref advanced during the audit. This audit covers first inference requests, not a replay of the owner's production account. No source edits, production credentials, or paid requests.

**Evidence labels.** **Measured** means decoded payloads from the pinned CLI to a loopback HTTP endpoint, or an explicitly marked UTF-8 source-file count. **Inferred** means source reading, arithmetic on those bytes, or a token approximation. **Guess** means a proposed experiment, not an observed outcome. In tables `~tokens` is bytes divided by four, rounded. It is a single comparison yardstick, not a provider tokenizer, billing figure, or an estimate of cache reads. In particular, compact JSON punctuation and English prose do not tokenize alike. Jcode has a more nuanced family-aware estimator for its own accounting (`crates/jcode-message-types/src/token_estimate.rs:20-82,330-355`, `tool_prompt_size.rs:9-40`; call at `crates/jcode-app-core/src/agent/context/prompting.rs:149-162`).

## 1. System prompt assembly and first request

**Measured.** Ran `jcode run --no-update --no-serverless --socket <private.sock> -p <route> -C <checkout> --json 'MAIN_PROBE return ok'` with an isolated `HOME`, `JCODE_HOME`, `TMPDIR` and `JCODE_TEST_SESSION=1`. The fake endpoints streamed a stub `ok` or one real `swarm`/`load_tools` tool call, then `ok`. First request bodies were decoded and measured as UTF-8. The worker request was identified by a unique startup prompt without the root marker. OpenAI HTTPS Responses used fake `OPENAI_API_KEY`, `JCODE_OPENAI_API_BASE` and `JCODE_OPENAI_MODEL=gpt-6.1-sol`, without `-m` (the isolated picker rejected explicit `gpt-6.1-terra`). Claude used `anthropic-api` with `JCODE_ANTHROPIC_API_BASE`, which **is not** first-party for capability checks. DeepSeek used `opencode-go` with `[api_key_profiles.opencode-go].base_url` and explicit `deepseek-v4.1-flash`. An owner-context variant linked only instruction and skill paths into the isolated home, not config or auth. Use `$JCODE_HOME/external/AGENTS.md` for the global file under isolation (`crates/jcode-storage/src/lib.rs:303-322`). Existing code supports reproducing the shape via `Agent::debug_context()` / `prepare_debug_context()` (`crates/jcode-app-core/src/agent/context/prompting.rs:109-146`) and the existing worker HTTP test (`crates/jcode-app-core/src/agent_tests/worker/worker_http_capture.rs:27-143`).

**Measured payload; inferred token estimate.** Prompt bytes below include newline separators counted in the preceding section. Tool array bytes include tool wrappers and delimiters but not the enclosing `tools` property. Body bytes are the raw uncompressed JSON, with escaping, history and provider options. The system and tool columns should not be added to the raw body.

| First request | System B | Tools count / array B | System + tools ~tokens | Body B |
|---|---:|---:|---:|---:|
| DeepSeek main, full default | 14,301 | 32 / 46,498 | 15,200 | 61,726 |
| DeepSeek worker, unspecified profile | 14,301 | 32 / 46,498 | 15,200 | 61,938 |
| DeepSeek worker, `scout` | 13,264 | 11 / 21,867 | 8,783 | 36,260 |
| DeepSeek worker, `reviewer` | 13,253 | 11 / 21,867 | 8,780 | 36,249 |
| DeepSeek worker, `sonic` | 13,280 | 12 / 22,526 | 8,952 | 36,937 |
| DeepSeek worker, `task` | 14,670 | 29 / 40,363 | 13,758 | 56,180 |
| DeepSeek root, `orchestrator` opt-in | 13,508 | 11 / 19,841 | 8,337 | 34,272 |
| Claude Opus 5.5, custom Messages endpoint | 14,301 | 32 / 45,656 | 14,989 | 61,045 |
| OpenAI GPT-6.1-Sol, Responses | 14,301 | 22 / 36,875 | 12,794 | 52,360 |
| DeepSeek main, owner instructions and catalog linked | 33,238 | 32 / 46,498 | 19,934 | 80,821 |

**Measured timing, not a benchmark.** A first-POST timestamp is CLI process launch to receipt of the complete request at the loopback server. The representative fresh-root requests above took 283 ms (DeepSeek), 362 ms (Claude), 203 ms (OpenAI), one observation each, with some processes scheduled concurrently. These times include startup, setup, serialization and local transport, not remote queueing, model generation or cache-hit behavior. Do not rank families or predict production wall time from them. The fixture sent synthetic usage counters. None are used as token evidence.

**Inferred order.** In production assembly, `crates/jcode-app-core/src/agent/context/prompting.rs:218-312` selects an SDK full replacement if present, otherwise builds `PromptComposition` from the session tool gate, resolved agent profile and model prompt match. `crates/jcode-base/src/prompt.rs:82-111,798-891` joins the following with `\n\n`:

| Order / section | Default B / ~tokens | Source and variability |
|---|---:|---|
| 1. Identity | 157 / 39 | **Measured wire.** `crates/jcode-base/src/prompt/system_prompt.md:1-4`. |
| 1. Autonomy and persistence | 905 / 226 | **Measured wire.** Same file `:6-17`. Tool-gated. |
| 1. Coding | 269 / 67 | **Measured wire.** Same file `:19-24`. Tool-gated. |
| 1. Tool selection | 742 / 186 | **Measured wire.** Same file `:26-33`. Tool-gated. |
| 1. Dont | 157 / 39 | **Measured wire.** Same file `:35-39`. |
| 2. Per-model appends | 0 / 0 | **Inferred default, measured absent.** `prompt.rs:82-98,818-824`. Model replacement supersedes project `.jcode/system-prompt.md`, then global override, then compiled base. Gated tags are stripped and some paragraphs or empty headings omitted (`prompt.rs:14-34,152-207`). Raw compiled base file is 2,533 B **measured source**, not 2,533 B of model context. |
| 3. Mermaid | 51 / 13 | **Measured wire.** `prompt.rs:37-38,68-75,99-104`. Feature-gated. |
| 3. Code Mode guidance | 653 / 163 | **Measured wire.** `prompt.rs:40-50,102-104`. Feature and tool gated. The tool description is a separate charge. |
| 4. Profile | 0 / 0 | **Measured wire.** Appended only with instructions. With headers and separators, orchestrator 534 B (~134), task 650 (~163), sonic 528 (~132), scout 634 (~159), reviewer 623 (~156). `prompt.rs:113-149`; `crates/jcode-base/src/agent_profile.rs:70-119`. |
| 5. Self-development | 0 / 0 | **Measured absent.** Optional Desktop workdir or CLI canary. **Measured source** template sizes: Desktop 3,403 B (~851), CLI base 2,721 (~680), maintainer 786 (~197), TUI focus 465 (~116). No claim that all are concatenated. `prompt.rs:396-429,833-841`. |
| 6. Project `AGENTS.md` | 10,895 / 2,724 | **Measured wire.** Raw checkout file is 10,858 B. One file at bound CWD, not a recursive path walk in this assembler. `prompt.rs:843-851,1223-1278`. |
| 6. Global `~/AGENTS.md` | 0 / 0 isolated; 2,129 / ~532 linked | **Measured wire.** Appended after project, canonical duplicates skipped. Raw local file is 2,091 B. Same source as project. |
| 7. Prompt overlay | 0 / 0 | **Measured absent.** Project then global `.jcode/prompt-overlay.md`, can concatenate, same-file dedup. `prompt.rs:853-858,1282-1323`. |
| 8. Preferred tools | 0 / 0 | **Measured absent.** Project then global `.jcode/preferred-tools.md`, similarly deduped. `prompt.rs:860-865,1326-1369`. |
| 9. Available skills | 472 / 118 isolated; 17,280 / 4,320 linked | **Measured wire.** Names + clipped descriptions, not bodies. `prompt.rs:439-472,867-873`. |
| 10. Session append | 0 / 0 | **Measured absent.** SDK append, optional Jarvis coordinator section, and read-only worker instruction are at the end of static text (also apply after an SDK full override). `crates/jcode-app-core/src/agent/context/prompting.rs:252-260,360-376`. |

**Inferred cache boundary.** The static prompt and eager tool snapshot are frozen at first real request and persisted for restore. The request path builds tools first, freezes prompt, then gathers history; it skips provider prewarm for workers (`crates/jcode-app-core/src/agent/turn/streaming_mpsc/request.rs:86-113`; `agent/context/prompting.rs:50-81,293-332`; `agent/tools/tool_surface.rs:388-425,484-575`). This is prefix reuse, not a promise that the bytes are omitted from every request or cost nothing. Provider boundaries differ:

- **Measured + inferred, Claude.** The Messages request marked the static text `cache_control: {type: ephemeral, ttl: 1h}`. The adapter sets breakpoints at the eager tool boundary and on a history block when eligible; screen/dynamic text is appended after the reusable history boundary. OAuth can add an identity block and maps eligible tool names. First-party hosted search may replace local `websearch`. See `crates/jcode-provider-anthropic/src/lib.rs:672-805,986-1010`, `lib_tool_schema.rs:53-105`; runtime `crates/jcode-provider-anthropic-runtime/src/lib.rs:2058-2063,2137-2170`.
- **Measured + inferred, OpenAI.** HTTPS Responses sent 14,301 B `instructions` and `prompt_cache_key` again after the loader call; the same 22-tool array stayed top-level. Stable history is material for reuse; the persistent WS continuation uses `previous_response_id` and new input items when the prefix and request settings permit it. See `crates/jcode-provider-openai-runtime/src/response_request.rs:158-259`, `openai_stream_runtime.rs:464-531,868-1034`.
- **Measured + inferred, DeepSeek via OpenCode Go.** It sent a `system` history item, then user items, and repeated the tool array on continuation. No remote cache hit was measured. See `crates/jcode-provider-openrouter-runtime/src/openrouter_provider_impl.rs:52-141,209-229`; the generic split fallback preserves stable system and inserts dynamic context on the message side (`crates/jcode-provider-core/src/lib.rs`, `complete_split`).

## 2. Ranked tool inventory and deferred tools

**Measured.** `name / description / schema` are bytes of decoded name and description strings and compact JSON of `parameters` or `input_schema`, respectively. For OpenAI custom `exec`, the third number is the raw text format declaration. Sort order is the sum of those three DeepSeek columns; the worker was identical in all 32 rows. Claude custom endpoint had the same names and the same column values except `todo` schema was 6,659 B instead of 6,621. OpenAI reorders the size ranks and omits rows marked deferred. Registry evidence: `crates/jcode-app-core/src/tool/registry/builtin.rs:10-226`, `agent/tools/tool_surface.rs:287-350,466-481`; adapter evidence: `crates/jcode-provider-anthropic/src/lib_tool_schema.rs:44-105`, `crates/jcode-provider-openai/src/request/tool_schema.rs:1-70`.

| Tool | DeepSeek main and default worker B | OpenAI Responses main B |
|---|---:|---:|
| `todo` | 4 / 118 / 6621 | 4 / 118 / 6621 |
| `swarm` | 5 / 839 / 3955 | 5 / 839 / 4820 |
| `macos_computer_use` | 18 / 303 / 2644 | 18 / 303 / 3322 |
| `session_search` | 14 / 81 / 2486 | deferred |
| `ask` | 3 / 1070 / 1484 | 3 / 1070 / 1468 |
| `desktop` | 7 / 69 / 2391 | 7 / 69 / 2746 |
| `mcp` | 3 / 265 / 1498 | 3 / 265 / 1450 |
| `calendar` | 8 / 77 / 1641 | deferred |
| `codemode` | 8 / 1319 / 339 | `exec` 4 / 1434 / 15 |
| `bg` | 2 / 71 / 1552 | 2 / 155 / 1552 |
| `agentgrep` | 9 / 69 / 1316 | 9 / 69 / 1581 |
| `browser` | 7 / 208 / 1076 | deferred |
| `gmail` | 5 / 10 / 1217 | deferred |
| `applet` | 6 / 326 / 793 | 6 / 326 / 713 |
| `bash` | 4 / 67 / 949 | 4 / 151 / 949 |
| `maintainer_feedback` | 19 / 73 / 872 | deferred |
| `schedule` | 8 / 34 / 891 | deferred |
| `panel` | 5 / 76 / 825 | deferred |
| `batch` | 5 / 259 / 503 | 5 / 259 / 487 |
| `memory` | 6 / 14 / 683 | deferred |
| `edit` | 4 / 68 / 588 | 4 / 68 / 669 |
| `jcode_docs` | 10 / 70 / 541 | deferred |
| `read_result` | 11 / 82 / 492 | 11 / 82 / 639 |
| `rollout_wait` | 12 / 70 / 399 | 12 / 70 / 428 |
| `read` | 4 / 55 / 404 | 4 / 55 / 472 |
| `conversation_search` | 19 / 28 / 396 | deferred |
| `user_response` | 13 / 62 / 281 | 13 / 62 / 298 |
| `webfetch` | 8 / 12 / 289 | deferred |
| `skill_manage` | 12 / 14 / 237 | 12 / 14 / 300 |
| `write` | 5 / 13 / 218 | 5 / 13 / 247 |
| `websearch` | 9 / 15 / 207 | 9 / 15 / 259 |
| `apply_patch` | 11 / 65 / 153 | 11 / 65 / 182 |
| `load_tools` | not advertised | 10 / 165 / 169 |
| **Totals, name / description / schema** | **264 / 5,902 / 37,941** | **161 / 5,667 / 29,387** |
| **Full tool array B / ~tokens** | **46,498 / 11,624** | **36,875 / 9,219** |

**Measured.** Claude totals are 264 / 5,902 / 37,979 component bytes; full array 45,656 B (~11,414). OpenAI's three largest tools by component sum are `todo` 6,743 B, `swarm` 5,664 B and `macos_computer_use` 3,643 B. The OpenAI loader row is 418 B with its wrapper. After the fixture invoked it, the second Responses request kept the same top-level array and added a 506 B `developer` / `additional_tools` item for `webfetch`, plus call and output. In a second loopback pair on the same OpenAI model, isolated project, same prompt and no registered MCP servers, `--mcp-tools auto` sent 22 defs / 36,875 B; `--mcp-tools on-demand` sent 32 / 51,110 B. System text was 14,301 B in both. The loader eliminated 14,235 B (~3,559 by the byte yardstick) from the first tool array and raw body. The observed first body sizes were 52,358 versus 66,593 B. This isolates the deferral setting; the between-provider difference does not.

**Inferred.** `load_tools` starts hidden. The filter adds it with only the currently deferred names when `mcp_tools` is Auto/Deferred, the provider supports native deferral, and the loader is itself allowed. SDK custom tools with matching names stay eager; without the loader nothing in this built-in group is deferred. It returns tool references, not direct execution. The eager array is locked, and native deferred definitions refresh outside that prefix. OpenAI omits these schemas from the first request, then inserts `additional_tools` after the matching output and persists schema snapshots for replay. First-party Claude still serializes deferred schemas with `defer_loading: true` and later `tool_reference`: context/prefix savings, not necessarily HTTP bytes. This was inferred for first-party Claude, not measured against the custom endpoint. Gemini Interactions can also defer natively by capability. With non-native MCP auto mode the fixed `mcp` broker stays eager and per-server `mcp__*` schemas do not; explicit eager mode can expose them. See `crates/jcode-app-core/src/tool/registry/load_tools.rs:18-79,107-162`, `agent/tools/tool_surface.rs:211-233,333-349,383-425`, `crates/jcode-provider-openai/src/request.rs:60-163`, `crates/jcode-provider-openai-runtime/src/openai_provider_impl.rs:1014-1017`, `crates/jcode-provider-anthropic-runtime/src/lib.rs:2058-2063`, `crates/jcode-provider-gemini-runtime/src/lib_provider_impl.rs:395-407`.

## 3. Other injected context and replay

| Source | When it appears, and at what size |
|---|---|
| `# Session Context` | **Measured** 418 B (~105) in the selected current-worktree fixture, excluding message envelope. **Inferred** first persisted user-role, system-display item for an empty session; can refresh after CWD binding before a visible conversation. Includes time/date/timezone, OS/arch, build and checkout/git when available. It is not a new clock reminder per request. The same item replays with history on full requests. See `crates/jcode-base/src/prompt.rs:962-1002`, `session.rs:1150-1224`, `crates/jcode-app-core/src/agent/session/construction.rs:100-118,182-200`. |
| `AGENTS.md` and catalog | **Inferred** both are captured at bootstrap, frozen when inference starts, and persisted across reload. Editing `AGENTS.md` or a skill after that does not rewrite the static prefix. On turn start the harness can append one announcement for newly discovered skills not already announced, not re-inject all skill bodies. The separate prompt-file watcher adds a user-role reminder with changed override/overlay/preferred sections and records their fingerprints. See `crates/jcode-app-core/src/agent/context/prompt_context.rs:32-44,154-220`, `agent/context/prompting.rs:334-356`, `agent.rs:1197-1208`, `agent/tools/tool_surface.rs:165-207`, `crates/jcode-base/src/prompt.rs:265-303`. |
| Active skill/mode bodies | **Inferred** mode activation/invocation writes a user-role `# Active Skill` reminder with the full selected body or roster, including invocation arguments where set. It is not a static system module in this path. It reappears through history replay; request shaping drops superseded notices and duplicate recent copies, mode clear can emit the off reminder, and restore/spawn mode inheritance can supply an applicable notice. Raw installed `swarm` 3,448 B (~862) and `poteto-mode` 15,396 B (~3,849) **measured source**, not this worker's wire bytes. Mode metadata parsing, body rendering, roster wrapper and arguments make runtime sizes differ. See `crates/jcode-app-core/src/agent/context/prompting.rs:405-463,489-605`, `agent/context/await_notices.rs:20-47`, `crates/jcode-base/src/session/pinned_skill.rs:58-157`, `session/spawn_modes.rs:28-62`. |
| Other reminders | **Inferred** submitted turn reminders are checked and appended as model-visible messages; event reminders (late MCP, compacted plan, worker completion, tool recovery) are event driven, not universal per request. `swarm` effort adds `Use swarms to get things done in parallel.` to each new human input if missing, not to the frozen base. The text alone is 41 B (~10). See `crates/jcode-app-core/src/agent/turn/turn_execution.rs:180-208,374-385,528-546,615-624`, `agent/tools/tool_surface.rs:90-163`, `crates/jcode-base/src/prompt.rs:354-390`, `compaction/replay.rs:11,281-308`. |
| Dynamic recall and live screen | **Inferred** live screen context is the dynamic system suffix when available. The production turn prepares the base with `None` for memory; pending recall is normally placed in request-only history for fresh human input, not emitted after every tool continuation or notification-only turn. There were 0 B of these in the first-request fixture. See `crates/jcode-app-core/src/agent/context/prompting.rs:21-48,165-205,218-247`, `agent/turn/streaming_mpsc/request.rs:105-149`; regression fixture `agent_tests/request_only_recall_wire.rs:135-230`. |

## 4. Adaptation already present

- **Inferred. Model-family prompts exist.** `[[agents.model_prompts]]` matches model globs with optional provider; config-order appends and last matching replacement compose with the selected profile. No default built-in model rules. On a model switch, prompt re-rendering is keyed by changed model and changed match key; editing config alone does not rewrite the frozen text. The three measured main adapters used the same text. See `crates/jcode-base/src/model_prompt.rs:10-65`, `crates/jcode-config-types/src/sections/agents.rs:135-147,234-272`, `sections/agents/defaults.rs:38-40`, `crates/jcode-app-core/src/agent/context/prompting.rs:284-332`.
- **Inferred. Profiles are role selection, not model inference.** New roots opt into `agents.root_profile`; a spawn chooses explicit profile, otherwise the lane `lane_profile`; no profile is implicit for a stock root or unnamed worker. Custom profile config can add instructions or choose `tools`, `exclude_tools`, `skills`, `model` and `effort`. Per-spawn requested effort wins over profile/global defaults, and worker policy applies route constraints/caps. `swarm` effort on a root also changes the turn reminder. See `crates/jcode-base/src/agent_profile.rs:1-7,124-201`, `crates/jcode-app-core/src/agent/session/profile.rs:25-130`, `server/coordination/workers/comm_session.rs:489-575`, `agent/session/provider/spawn_model_policy.rs:227-258`.
- **Inferred + measured. Tool policy intersection.** An allowed set is intersected with explicit/granted limits when present; exclusions accumulate. Tool visibility is not permission: enforcement also applies to nested calls and read-only effects. A plain unnamed worker is not automatically narrower; in the controlled spawn it had the same 32 tools/static text, with a distinct lane kickoff and `reasoning_effort` request option. Grant modes can add pinned instructions, and read-only isolation appends a static safety line independently of the named profile. See `crates/jcode-app-core/src/agent/session/profile.rs:25-58`, `server/coordination/workers/comm_session/granted_tools.rs:37-95`, `tool/registry/session_policy.rs:107-129,218-275`, `agent/tools/tool_surface.rs:622-698`, `server/coordination/workers/comm_session.rs:618-623,769-776,838-861`.
- **Measured profile recipes; inferred source intention.** Scout/reviewer in the captured shared spawn held `read, agentgrep, batch, bash, bg, todo, swarm, websearch, webfetch, ask, applet`, with no skills list. Both instruct read-only work; enforce the checkout boundary with explicit read-only isolation, not the persona name alone. Sonic kept the same group minus the two web tools and plus `edit, write, apply_patch`, and no skills list. Task kept full tools minus `macos_computer_use, desktop, rollout_wait`, with skills. Orchestrator kept `read, agentgrep, batch, todo, swarm, ask, user_response, applet, skill_manage, websearch, webfetch` in this fixture. Its source allowlist also permits `load_tools, selfdev, advisor` when they are available. Source: `crates/jcode-base/src/agent_profile.rs:13-119`; `crates/jcode-app-core/src/agent/tools/tool_surface.rs:236-274,333-349`.
- **Measured + inferred. Provider-native shape.** OpenAI route `openai` and codex / `gpt-5.6-*` / `gpt-6.*` / `gpt-6-*` use raw custom `exec` instead of JSON `codemode`, unless a custom SDK tool prevents the rename. Both resolve to the same host implementation; DeepSeek via OpenCode Go retains `codemode`. Claude OAuth can map `read/edit/write/bash` to native-looking PascalCase. `edit`, `apply_patch`, `write` otherwise coexist as independent registered implementations and are gated by the session/profile, not hardcoded family choices. `replace` is mentioned in the stock text but neither registered nor a canonical tool alias at this SHA. See `crates/jcode-app-core/src/agent/tools/tool_surface.rs:15-28,466-481`, `tool/registry/builtin.rs:50-85`, `crates/jcode-provider-openai/src/request/raw_exec.rs:1-42`, `crates/jcode-provider-anthropic/src/lib_tool_schema.rs:53-79`, `crates/jcode-tool-types/src/lib.rs:85-126`.

## 5. Prompt steering away from native habits

**Inferred from verbatim instruction excerpts.** Core stock system prompt at `crates/jcode-base/src/prompt/system_prompt.md` (HTML tool gates omitted below):

| Lines | Rule |
|---|---|
| 8, 15 | “Use todo tool extensively.” / “call the `ask` tool with a recommended option instead of ending your turn with a free-text question.” |
| 21–23 | “Commit as you go.” / “Prefer swarm coordination to manual branching or worktrees.” / “You can't interact with interactive commands. Use non-interactive instead.” |
| 24 | “Edit files with `edit`, `replace`, `apply_patch`, or `write`, not sed, perl, or Python scripts in bash.” |
| 28–30 | “For code search and outlines use `agentgrep` (regex, glob, and paths_only are supported).” / “For file contents use `read` with `start_line` and `limit`, rather than cat or sed.” / “Use `bash` for shell work when these tools do not fit.” |
| 31–32 | “When available, use `codemode` for five or more tool calls, dependent chains, loops over results, or summarizing large intermediate outputs.” / “Use `batch` for a few independent calls whose full results are needed.” |
| 33 | “Use `discover` for its actions, respect consent, and prefer window-scoped background access.” |

**Inferred additional stock steering.** `crates/jcode-base/src/prompt.rs:46-50` says “Where the runner is named `exec`, send raw source” and “Call `swarm` directly for short coordination. Use `batch` for 1-10 independent calls whose results you want verbatim. Use `bash` for shell work, not to fan out tools.” It also directs MCP discovery to `listTools('mcp__')` and `types(name)`, and paging to `read_result`. `crates/jcode-base/src/prompt/swarm_prompt.md:1-7` says “By default, skip standalone review, audit, critique, verification, and research-only scouting.” and “Assign work in todo lanes.” Its default trimmed text is 437 B (~109, **measured source**), inside the 839 B tool description rather than the system block (`crates/jcode-app-core/src/tool/swarm/communicate.rs:612-653`). `tool/compose/codemode.rs:387-406` reiterates choosing the runner for dependent/large calls and not running it in parallel with other tools. `crates/jcode-base/src/prompt/profiles/orchestrator.md:1-4` adds “Delegate edits, builds, tests, and broad code search.” `profiles/scout.md:4` and `profiles/reviewer.md:4` each say “Shell commands must be read-only.” A project or skill can add independent rules. This audit quotes the harness rules, not every command in the installed skill bodies.

## 6. Overlap and distinct value

**Inferred from interfaces and dispatch code.** Paths below are relative to `crates/jcode-app-core/src/tool/`.

| Overlap | Why both exist |
|---|---|
| `batch` / `codemode` / `bash` | `batch` is a bounded list of independent tool calls with individual verbatim results; `codemode`/`exec` is a JS/TS orchestrator for dependent calls, loops, projection and compact output; `bash` runs actual OS commands, builders and PTY-independent background processes. `compose/batch.rs:23-137`, `compose/codemode.rs:383-436`, `bash/bash.rs:1013-1105`. |
| `edit` / `apply_patch` / `write` | `edit` applies exact replacements atomically to one file; `apply_patch` accepts multi-file patch syntax and presents a plan; `write` replaces a whole file or creates it with explicit content. They are complementary even if many simple edits can be expressed any of the three ways. `fs/edit.rs:168-213`, `fs/apply_patch.rs:94-130`, `fs/apply_patch/plan.rs:49-109`, `fs/write.rs:36-73`. |
| `agentgrep` / `read` / shell `rg` and `cat` | `agentgrep` finds and ranks paths and regions, with outline/trace options; `read` returns an exact line range, image, PDF or session image; `bash` can run arbitrary filters and pipelines but has generic output handling. `search/agentgrep.rs:252-323`, `fs/read.rs:311-349`, `bash/bash.rs:1013-1028`. |
| `ask` / `applet` / `panel` / `user_response` | `ask` is a durable owner question/form with submission, skip and approval handling; `applet` is a stateful in-chat Desktop widget that can also wait for interaction; `panel` controls side-panel content rather than a blocking owner decision; `user_response` writes completed Markdown. `ui/ask.rs:117-178`, `ui/applet.rs:319-345`, `ui/panel.rs:41-60`, `ui/user_response.rs:31-48`. |
| `session_search` / `conversation_search` / `memory` | `session_search` handles historical session search and session operations with richer filters; `conversation_search` is a narrower conversation lookup; `memory` manages separate long-term knowledge rather than history alone. `search/session_search/tool_impl.rs:13-136`, `search/conversation_search.rs:57-89`, `assist/memory.rs:152-205`. |
| `websearch` / `webfetch` / `browser` / `macos_computer_use` / `desktop` | Discover URLs, fetch a known URL, drive a browser, drive OS accessibility/UI, or control Jcode's own sessions and windows, respectively. These are increasingly specific or stateful surfaces, not synonymous web tools. `web/websearch.rs:60-105`, `web/webfetch.rs:47-71`, `browser/browser.rs:237-277`, `ui/desktop.rs:24-52`, registry platform gate `registry/builtin.rs:84-99`. |
| `todo` / `swarm` / `bg` / `rollout_wait` | Plans and goal evidence, agent lifecycle and coordination, shell-job lifecycle, and a rollout-specific transaction wait. `todo/todo.rs:1083-1101`, `swarm/communicate.rs:635-691`, `jobs/bg.rs:718-754`, `jobs/rollout_wait.rs:35-72`. |
| `mcp` / `load_tools` / Code Mode tool discovery | `mcp` brokers search, call and connection management; `load_tools` requests provider-native exposure of built-in definitions; Code Mode discovery feeds nested calls inside its VM. `mcp/mcp.rs:599-697`, `registry/load_tools.rs:43-79,128-162`, `compose/codemode.rs:387-407`. |

## 7. Smallest joint extension and first experiments

**Inferred design, no implementation.** Use the two existing selectors before adding a new model-family dispatcher. Put persona, skills visibility and broad allow/exclude set in `ResolvedAgentProfile` (`crates/jcode-base/src/agent_profile.rs:124-134`); put model-specific prompt text in `ModelPrompt` (`crates/jcode-base/src/model_prompt.rs:10-21`). Owners can already set an orchestrator root and scout/sonic lanes, and apply model/family text overrides independently. The missing knob is *tools for a family within a tier*, without duplicating whole profiles. Smallest joint shape is a resolved session value such as `HarnessProfile { profile_name, model_prompt, tool_allow, tool_exclude, include_skills, key }`. Resolve it from explicit session role/profile and `(provider, model)` once before first request; keep reasoning effort independent unless there is an explicit policy reason. No model-ID inference for whether a session owns a task.

**Inferred call sites.** Feed the same result into policy registration (`crates/jcode-app-core/src/agent/session/profile.rs:9-58`), gating/composition (`agent/context/prompting.rs:252-310`) and the eager/deferred tool snapshot (`agent/tools/tool_surface.rs:287-350,466-508`), before `prepare_stream_request` (`agent/turn/streaming_mpsc/request.rs:86-113`). Keep model switches keyed across both snapshots and refresh only when effective shape changes, preserving a frozen prefix otherwise. Prefer normalized canonical names and a grant intersection: a profile may hide or narrow, not expand a spawn/SDK authority ceiling or regain gated tools through `batch`, `exec`, or MCP. Retain provider-specific serializers and aliases after logical filtering. Avoid changing prompt or tool sets within every turn just because effort changes.

**Largest fixed costs and cheapest removals.**

1. **Measured:** deepseek full tools 46.5 KB; `todo` and `swarm` alone are 11.7 KB on that wire. **Guess:** first test lean *worker* coordination schemas or hide owner-only actions when ineligible, not both tools wholesale. Risk: incomplete lane reports, broken budgeting or nested delegation; preserve an explicit full form for coordinators.
2. **Measured:** current owner-linked skill catalog 17.3 KB, project plus global instructions 13.0 KB. **Guess:** use existing `skills=false` scout/sonic profiles first, or offer a short indexed catalog with `skill_manage` eager for broad roots. Do not unilaterally drop repository instructions. Risk: poorer discovery, missing agent conventions, and fallback to shell for skill loading.
3. **Measured:** pre-existing `scout` profile drops 24.6 KB of tool array versus a default DeepSeek worker; 25.7 KB off its first request. A `task` worker drops only 6.1 KB of tools. **Guess:** try explicit worker profiles before per-family rewrites. Risk: narrower workers cannot use excluded capabilities; root escalation needs to remain possible.
4. **Measured:** `macos_computer_use` + `desktop` is 5.6 KB (DeepSeek wire), and `rollout_wait` adds 554 B. **Guess:** scope them to UI/release lanes as `task` already does, or take them out of default non-UI profiles. Risk: UI-dependent work stalls if the user cannot opt back in. Deleting all three file-edit variants would save only 1.3 KB and discard useful shapes; not the first target.
5. **Measured:** OpenAI native deferral saved 14.2 KB in a same-route first request. **Inferred:** that changes both context and extra tool-call requirements, and static prefix savings are not the same as billed savings. **Guess:** do a human-run A/B using identical tasks and route, then compare first/cached input tokens, local preparation, wall time, tool-call count and successful completion. Test discovery-heavy and UI cases separately. No claim this fixture proves better answers or faster production inference.
