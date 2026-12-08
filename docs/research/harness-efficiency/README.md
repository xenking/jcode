# Harness efficiency research, 2026-12-08

Goal: decide whether the jcode harness is efficient today, whether prompts and tool sets should adapt per model tier and family, and how to improve the harness in owner-gated iterations.

Source SHA: `a1ad56731f03190654e9c5a62f6d173d82442b57`. Usage window: 2026-11-08 to 2026-12-08 UTC. The request ledger only covers 2026-11-26 onward (12 days).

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

Measured flagged errors, 30 days: `user_response` 88% of 86, `desktop_selfdev` 62% of 80, `desktop` 46% of 61, `websearch` 43% of 21, `schedule` 22% of 32, `skill_manage` 15% of 434, `ask` 8.5% of 272, `swarm` 6.5% of 14,560, `todo` 4.6% of 11,351. The causes are not diagnosed. Each failed call costs one more round trip at the full context size.

## What outside evidence says

Full sources are in literature.md (46 sources opened) and industry-harnesses.md (12 harnesses, pinned commits).

- For a fixed model, the harness moves cost far more than success rate. HarnessTax (arXiv:2612.05657) reports cost gaps up to 5.09x with success within a few points, and Pi with four tools on the cost-success frontier.
- Role-specific prompts and tool scopes are common practice: Claude Code, oh-my-pi, Gemini CLI, Factory Droid.
- Model-specific treatment is common practice too. Codex keeps instructions in a per-model catalog, so "one prompt for all models" is false for Codex. OpenCode, Cursor, Amp and Gemini CLI vary the prompt by model. OpenCode, Cursor, Factory and Cline route GPT models to patch edits.
- Nobody published a controlled Claude by OpenAI by DeepSeek matrix for one harness. Per-model prompts are a hypothesis to test here, not a result to copy.
- Context files have a price. An AGENTS.md study (arXiv:2602.11988) measured about 20% higher cost with no solve-rate gain.
- Rewriting history to shrink context can cost more under prefix caching (arXiv:2611.22238). Capping a tool result when it is inserted does not break the prefix.
- Small task sets detect large cost gaps only. A 3-point success gap needs about 969 paired tasks (arXiv:2411.00640).
- Automatic harness evolution overfits its eval and still needs a human seed (arXiv:2611.29290, arXiv:2608.06301). The evidence supports the owner's choice of a human gate as risk control, not as a proven win.

## Position

- **Tool sets per role: yes.** The mechanism exists (`ResolvedAgentProfile`). Make it the default path.
- **Prompt and tools per family: small tested deltas only.** The mechanism exists (`[[agents.model_prompts]]`). The missing knob is tool selection per family inside a tier.
- **Bash-only rewrite: no.** OpenAI models here put 11% to 15% of calls through `exec` and `batch`. Removing them would cut against observed use.
- **Automatic self-evolution: no.** Keep the owner gate. Automate the measurement, not the decision.

## Quick wins

Ordered by expected effect per unit of work. Effects are guesses until measured.

1. **Record outcomes.** Persist each worker's terminal state, cost equivalent per request, and prefix size by component. Without this no later step can be judged.
2. **Pass a profile on every spawn.** Set it in the pstack jcode mapping and the swarm prompt: `scout` for read-only work, `sonic` for mechanical edits, `task` for implementation. Config and docs only.
3. **Diagnose the failing tools.** Start with `user_response`, `desktop`, `websearch`, `skill_manage`.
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
5. The owner accepts or rejects. Append the result to `log.md` in this folder, negative results included.
6. Rerun the script after a week of normal use and compare.

## Files

- `jcode-harness-audit.md`: prompt assembly, tool inventory, profiles, extension point. Measured on wire payloads.
- `usage-measurement.md`: 30-day census of sessions and the request ledger.
- `scripts/measure_sessions.py`: the rerunnable measurement.
- `prior-discussions.md`: earlier decisions, measurements and open questions.
- `literature.md`: primary sources, in Russian.
- `industry-harnesses.md`: how 12 harnesses handle models, prompts and tools.

## Gaps

- No task outcome data, so no tokens per solved task.
- Dollar cost recorded for 0.84% of requests.
- Zero-turn overhead of other harnesses was not counted.
- The reason `parallel_tool_calls` is off was not traced.
- The 2026-11-25 routing audit behind `pstack-models.md` was not recovered.
