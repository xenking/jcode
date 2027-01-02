# Harness efficiency research, 2026-12-08

Goal: decide whether the jcode harness is efficient today, whether prompts and tool sets should adapt per model tier and family, and how to improve the harness in owner-gated iterations.

Source SHA: `a1ad56731f03190654e9c5a62f6d173d82442b57`. Usage window: 2026-11-08 to 2026-12-08 UTC. The request ledger only covers 2026-11-26 onward (12 days).

This is a historical baseline. The accompanying log and reports are archived in Git history. The runnable measurement tools remain in `scripts/`.

## Verdict

The harness is cache-efficient and context-heavy. The talks point at the zero-turn prompt. The owner's data points somewhere else.

- **The fixed prefix is not the main cost.** Measured first request is 25.1k tokens at the median. That is about 12% of input. Prefix caching works: 98.73% of input tokens are cache reads.
- **Context size times round trips is the cost.** Measured median request carries 189k input tokens, p90 372k. 47% of requests exceed 200k and hold 72% of all input tokens. Input to output is 481 to 1.
- **Workers are where it happens.** Workers make 83% of requests. A worker runs 124 tool calls at the median and 342 at p90, so its context grows for its whole life.
- **One tool call per round trip.** Measured 1.008 direct tool calls per response. OpenAI requests send `parallel_tool_calls: false` (`crates/jcode-provider-openai-runtime/src/response_request.rs:214`).
- **Role adaptation exists and is not used.** A worker spawned without a profile gets the main session's 32 tools and prompt. The `scout` profile sends 11. The pstack jcode mapping does not mention `profile`, and the five workers of this research ran without one.
- **Families already behave differently under one prompt.** See the table below.

No finding says the harness is broken. No finding says it is efficient either, because task outcomes are not recorded. Tokens per solved task cannot be computed today.

## Evidence

| Number | Value | Kind | Source |
|---|---|---|---|
| Input tokens, 12 days | 26.41B, 98.73% cache read | measured | usage-measurement.md |
| Uncached input, 12 days | 335.8M | measured | usage-measurement.md |
| Input per request p50 / p90 / p99 | 189k / 372k / 681k | measured, ledger, n=125,056 | this file |
| First request p50 / p90 | 25.1k / 33.6k tokens | measured, n=1,721 | usage-measurement.md |
| System plus tools, owner context | 33.2 KB plus 46.5 KB | measured wire bytes | jcode-harness-audit.md |
| Skill catalog in system prompt | 17.3 KB | measured wire bytes | jcode-harness-audit.md |
| `todo` plus `swarm` schemas | 11.7 KB of a 46.5 KB tool array | measured wire bytes | jcode-harness-audit.md |
| Default worker vs `scout` first request | 61.9 KB vs 36.3 KB | measured wire bytes | jcode-harness-audit.md |
| Tool result text, 30 days | 831 MB, 67% from bash, exec, read, batch | measured | usage-measurement.md |
| Request wall time p50 / p90 | 7.45 s / 16.48 s | measured subset | usage-measurement.md |
| Worker outcomes retained | 5 of 1,228 | measured | usage-measurement.md |

What limits these numbers. Token estimates in the audit are bytes divided by four. Model attribution for transcript rows is inferred for about half the messages. Task mix differs by model, so no row ranks models. Cache reads are cheaper than fresh input, and the ledger holds a dollar value for only 0.84% of requests.

### Tool use by family under the same prompt

Share of direct tool calls, 30 days. Measured from `measure_sessions.py` output.

| Model and role | Calls | bash | agentgrep | exec | batch | edit errors | apply_patch errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| claude-opus-5-5 worker | 16,000 | 69.1% | 0.1% | 0.5% | 0.5% | 3.7% of 1,275 | 0.0% of 80 |
| claude-sonnet-5-5 worker | 13,788 | 75.2% | 0.2% | 0.5% | 0.1% | 8.4% of 727 | 0.0% of 33 |
| deepseek-v4.1-flash worker | 30,223 | 68.3% | 0.3% | 0.1% | 0.2% | 6.1% of 1,025 | 2.5% of 2,184 |
| gpt-6.1-terra worker | 39,403 | 32.0% | 6.4% | 1.4% | 5.6% | 2.7% of 2,601 | 0.2% of 2,332 |
| gpt-6.2-sol worker | 95,893 | 38.9% | 2.8% | 11.0% | 4.3% | 4.2% of 3,686 | 1.1% of 6,024 |
| gpt-6.1-sol worker | 5,498 | 17.8% | 7.8% | 13.7% | 15.5% | 3.4% of 350 | 0.0% of 190 |

Reading. The prompt says to use `agentgrep`, `read`, `codemode` and `batch`. OpenAI models follow it. Claude and DeepSeek models stay in bash and almost never call `agentgrep`, `exec` or `batch`. For those two families the rules and the schemas behind them are paid for and not used. `apply_patch` fails less often than `edit` in every family, with a selection caveat: models choose which edits go to which tool.

### Tools with high error rates

Measured flagged errors, 30 days: `user_response` 88% of 86, `desktop_selfdev` 62% of 80, `desktop` 46% of 61, `websearch` 43% of 21, `schedule` 22% of 32, `skill_manage` 15% of 434, `ask` 8.5% of 272, `swarm` 6.5% of 14,560, `todo` 4.6% of 11,351. Each failed call costs one more round trip at the full context size.

Causes, measured on a smaller sample (live journals only, error text with digits masked):

- `user_response`: 24 of 24 errors read `no Desktop client attached with user_response support`. The tool is offered in sessions that cannot serve it.
- `swarm`: 60 of 100 errors read `message needs a target: pass to_session ... or channel`. The schema text says the default target is the coordinator.
- `swarm`: 8 of 100 read `invalid type: null, expected struct SpawnLimits`.
- `todo`: 14 of 57 read `added todo needs phase, or an after todo with membership`.
- `desktop`: 3 of 3 read `invalid desktop action`.

### Parallel tool calls by family

Measured on the same journal sample, assistant messages that call tools: OpenAI 0 of 15,908 carry more than one call, Claude 225 of 3,165 (7.1%), DeepSeek 203 of 3,885 (5.2%). The OpenAI zero matches the request flag in the source.

## What outside evidence says

Full sources are in literature.md (46 sources opened) and industry-harnesses.md (12 harnesses, pinned commits).

- For a fixed model, the harness moves cost far more than success rate. HarnessTax (arXiv:2612.05657) reports cost gaps up to 5.09x with success within a few points, and Pi with four tools on the cost-success frontier.
- Role-specific prompts and tool scopes are common practice: Claude Code, Gemini CLI, Factory Droid.
- Model-specific treatment is common practice too. Codex keeps instructions in a per-model catalog, so "one prompt for all models" is false for Codex. OpenCode, Cursor, Amp and Gemini CLI vary the prompt by model. OpenCode, Cursor, Factory and Cline route GPT models to patch edits.
- Nobody published a controlled Claude by OpenAI by DeepSeek matrix for one harness. Per-model prompts are a hypothesis to test here, not a result to copy.
- Context files have a price. An AGENTS.md study (arXiv:2602.11988) measured over 20% higher inference cost on average with no general gain in task success.
- Rewriting history to shrink context can cost more under prefix caching (arXiv:2611.22238). Capping a tool result when it is inserted does not break the prefix.
- Small task sets detect large cost gaps only. A 3-point success gap needs about 969 paired tasks (arXiv:2411.00640).
- Automatic evolution has measured limits. Self-evolved skills rarely beat a short human-written one, can learn dataset shortcuts and break on another model (arXiv:2611.29290). In harness optimization the held-out score fell below the best validation score in 115 of 162 searches (arXiv:2608.06301). The evidence supports the owner's choice of a human gate as risk control, not as a proven win.
- A small labeled pilot can pick a route. In arXiv:2611.29290 a 20-task pilot chose a model that beat always using the stronger one on both performance and cost.

## Position

- **Tool sets per role: yes.** The mechanism exists (`ResolvedAgentProfile`). Make it the default path.
- **Prompt and tools per family: small tested deltas only.** The mechanism exists (`[[agents.model_prompts]]`). The missing knob is tool selection per family inside a tier.
- **Bash-only rewrite: no.** OpenAI models here put 11% to 15% of calls through `exec` and `batch`. Removing them would cut against observed use.
- **Automatic self-evolution: no.** Keep the owner gate. Automate the measurement, not the decision.

## Status after wave 2, 2026-12-08

Details, checks and limits for each row are in `log.md`.

| Quick win | Status | Evidence |
|---|---|---|
| 1. Record outcomes | Shipped | New ledger tables. `measure_sessions.py` prints tokens and round trips per completed worker |
| 2. Profile on every spawn | Shipped as mapping and config | pstack jcode mapping has a Profiles table. `research` profile added. Profiles now keep `read_result` |
| 3. Tool failures | Shipped for `swarm`, `todo`, `user_response` and four auxiliary tools | Fixed parsers accept 931 of 1,016 sampled `swarm` errors and 208 of 564 `todo` errors |
| 4. Skills catalog | Shipped | 16,721 to 6,053 wire bytes, 6,144-byte budget, all 109 names kept |
| 5. Parallel tool calls on OpenAI | Shipped, effect unproven | Flag on, result order fixed, grouping rule in the prompt. One live run still showed one call per response |
| 6. Cap `exec` and `batch` results | Already in place since 2026-12-04 | Previews improved instead. The cap is unchanged |
| 7. Lean family delta | Shipped, quality unmeasured | Built-in family table under user rules |
| 8. Shorter worker lives | Guidance only | One line in the pstack mapping. No mechanism |

## Practices taken from other harnesses and papers

Applied:

- **Role-scoped tools and prompts** (Claude Code, Gemini CLI, Factory Droid). Profiles are the documented path for every spawn.
- **Small model-family deltas over one shared core** (Codex, OpenCode, Cursor, Amp, Gemini CLI). One built-in table, user rules win, no per-brand prompt fork.
- **Edit format by family** (OpenCode, Cursor, Factory Droid, Cline). OpenAI models are told to prefer `apply_patch` for multi-hunk edits. No tool is removed.
- **Do not advertise what a session cannot use** (literature on tool menus). `user_response` is hidden without a capable client. The catalog lists only skills the model may load.
- **Shape a tool result when it is inserted, never rewrite history later** (arXiv:2611.22238). Previews are built before the result enters the transcript.
- **Context text has a price** (arXiv:2602.11988). The system prompt and catalog were cut. `AGENTS.md` files are the owner's and were left byte for byte.
- **Measure on your own tasks and keep negative results** (literature, Q7). Outcome records and `log.md`.
- **A human accepts each change** (arXiv:2611.29290, arXiv:2608.06301). The iteration protocol below.

Not applied, with the reason:

- **A bash-only tool set** (Pi). OpenAI models here send 11% to 15% of calls through `exec` and `batch`.
- **Shorter tool definitions across the board.** Tried and reverted for 20 tools. It saved about 2.4 KB of a 46 KB array and removed wording that tests pin on purpose. Descriptions are already under an 83-byte cap.
- **A cost router or cascade.** Models stay assigned per role in `pstack-models.md`. There is no outcome data yet to tune a router on.
- **Fewer subagents.** HarnessTax reports subagents in Codex tripling cost on Terminal-Bench 2.0 with no gain in success. Workers make 83% of requests here. This needs the new outcome records before any change.
- **A replay benchmark of past tasks.** Not built. It is step 4 of the protocol.

## Quick wins

This is the baseline list from the first pass.
Ordered by expected effect per unit of work. Effects are guesses until measured.

1. **Record outcomes.** Persist each worker's terminal state, cost equivalent per request, and prefix size by component. Without this no later step can be judged.
2. **Pass a profile on every spawn.** Set it in the pstack jcode mapping and the swarm prompt: `scout` for read-only work, `sonic` for mechanical edits, `task` for implementation. Config and docs only. Measured on the production path: 23,417 tokens without a profile against 17,163 with `scout`, one sample per arm (`log.md`, entry 1). That is 27% of a first request and about 3% of a median request.
3. **Fix the diagnosed tool failures.** Hide `user_response` when no capable Desktop client is attached. Make `swarm` `message` default to the coordinator as its schema says, or change the schema. Accept a null `limits` on spawn.
4. **Trim the skill catalog.** 17.3 KB rides in every main and `task` session. `skill_manage` ran 434 times in 30 days.
5. **Test `parallel_tool_calls: true` on OpenAI for read-only tools.** Find out first why it is off.
6. **Cap `exec` and `batch` results at insertion.** p90 is 25 KB and 21 KB.
7. **Test a lean family delta for Claude and DeepSeek.** Drop the `agentgrep`, `codemode` and `batch` steering they ignore, or drop the tools for those families.
8. **Shorten worker lives.** Smaller briefs and a fresh worker per unit. This is the largest lever and needs design, since requests over 200k hold 72% of input.

## Iteration protocol

1. Run `scripts/measure_sessions.py` and save the JSON as the baseline.
2. Pick one hypothesis from the list. Write the decision and the result that would change it before running.
3. Change it through config where possible (`agent_profile`, `model_prompts`), not code.
4. Replay a fixed set of 10 to 20 past tasks on both arms, same model and route. Record success, tokens per solved task, round trips and wall time.
5. The owner accepts or rejects. Record the result in the change under review, including negative results.
6. Rerun the script after a week of normal use and compare.

## What was checked

| Claim | Check | Result |
|---|---|---|
| Usage numbers are reproducible | Reran the committed script with the pinned end time | All 26 top-level counts and 267,885 tool calls identical |
| Request size distribution | Recomputed from the request ledger with a separate query | p50 189k, p90 372k, n=125,056 |
| One tool call per response is not a storage artifact | Counted `tool_use` blocks per assistant message in a session known to use parallel calls | Messages with 2, 3 and 5 calls are stored as such |
| OpenAI parallel calls are off | Read the request builder at the pushed commit, then counted multi-call messages in live journals | `("parallel_tool_calls", Value::Bool(false))` at line 214. 0 of 15,908 OpenAI messages carry two calls |
| Tool failures have a concrete cause | Grouped error text of flagged results in live journals | `user_response` 24 of 24 one cause, `swarm` 60 of 100 one cause |
| Profiles shrink the prefix in production | Two real workers, with and without `scout` | 17,163 against 23,417 prompt tokens |
| The pstack mapping omits profiles | Searched `~/.jcode/pstack/docs/harness/jcode.md` | No mention of `profile` |
| Cited papers exist and say this | Fetched eight arXiv pages, read four abstracts and one PDF passage | Titles match. Two README sentences were corrected to the abstract wording |

Not checked: the other 38 literature sources beyond the worker's own pass, the pinned commits in industry-harnesses.md, and any effect on task success.

## Files

- `log.md`: the iteration log. Entry 0 is this baseline.
- `init-prompt-audit.md`: section-by-section inventory of the first request, before and after wave 2.
- `scripts/capture_init_prompt.py`, `scripts/measure_init_prompt.py`: loopback capture of first requests and the before/after comparison.
- `scripts/worker-outcome-ledger.md`: the outcome record shapes.
- `jcode-harness-audit.md`: prompt assembly, tool inventory, profiles, extension point. Measured on wire payloads.
- `usage-measurement.md`: 30-day census of sessions and the request ledger.
- `scripts/measure_sessions.py`: the rerunnable measurement.
- `prior-discussions.md`: earlier decisions, measurements and open questions.
- `literature.md`: primary sources, measured results, and the proposed jcode evaluation protocol.
- `industry-harnesses.md`: how 12 harnesses handle models, prompts and tools.

## Gaps

- No before and after comparison exists yet. This research sets the baseline and does not show the harness got better.
- No task outcome data, so no tokens per solved task.
- Dollar cost recorded for 0.84% of requests.
- Zero-turn overhead of other harnesses was not counted.
- The reason `parallel_tool_calls` is off was not traced.
- The 2026-11-25 routing audit behind `pstack-models.md` was not recovered.
