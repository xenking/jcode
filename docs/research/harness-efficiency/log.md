# Harness iteration log

One entry per hypothesis. Keep rejected and inconclusive results. Each entry states the decision, the method, the observed numbers and what limits them.

## 0. Baseline, 2026-12-08

- **Decision:** none. This is the reference point for later entries.
- **Method:** `scripts/measure_sessions.py --end 2026-12-08T12:13:50.581+00:00` over `~/.jcode`, source at `a1ad56731`. A second run from the committed script reproduced all 26 top-level counts and 267,885 direct tool calls. It took 44.6 s and 428 MB peak memory.
- **Observed:** 125,056 requests in the 12-day ledger. Input per request p50 189k, p90 372k. Cache read 98.73%. First request p50 25.1k tokens. 1.008 direct tool calls per response.
- **Limits:** no task outcomes, dollar cost on 0.84% of requests, model attribution inferred for about half of transcript messages.

## 1. Profile on spawn, production probe, 2026-12-08

- **Hypothesis:** a `scout` profile cuts a worker's fixed prefix on the real account, as the loopback audit predicts.
- **Method:** two workers spawned through the `swarm` tool on `openai:gpt-6.1-terra`, read-only isolation, same working directory, identical brief (read one file, reply PASS). One arm had no profile, the other `profile: scout`. One sample per arm. A sample is the provider-reported `prompt_tokens` of the first request in the session journal.
- **Observed:** no profile 23,417 tokens, `scout` 17,163 tokens. The gap is 6,254 tokens, 26.7% of the first request. Saved tool surface: 131 definitions and 134 KB without a profile (deferred MCP definitions included), 11 definitions and 22 KB with `scout`. Both workers completed the task.
- **Limits:** one sample per arm, one model, a trivial task. The prefix is deterministic for a fixed configuration, so the gap should repeat, but it was not repeated here. Against a 189k median request the gap is about 3% of input. This probe says nothing about success on real tasks with the narrower tool set.
- **Open:** `scout` still sends 17k tokens. The split between instructions, inherited mode text and tool schemas was not measured.
- **Owner decision:** accepted on 2026-12-08. Roles are written into the pstack jcode mapping. The default for a spawn without a profile stays the full tool set, because workers called `macos_computer_use` 123 times and `desktop_selfdev` 49 times in 30 days and `task` removes those tools.

## 2. Profiles could not open stored results, 2026-12-08

- **Found:** the `scout` probe of entry 1 was advertised 11 tools without `read_result`. Every session gets results over 16 KiB replaced by a handle, so `scout`, `reviewer`, `sonic` and `orchestrator` workers could not open them.
- **Change:** resolving any profile allowlist now adds `read_result`.
- **Check:** `every_allowlist_keeps_read_result` failed before the change and passes after. The config-defined `research` profile was probed through a real spawn: 13 tools including `read_result`, file written, PASS.

## 3. Parallel tool calls on OpenAI Responses, 2026-12-08

- **Why it was off:** upstream commit `ceda36a81` (2026-01-05) added `parallel_tool_calls: false` with no stated reason. A second `false` for WebSocket continuations came in `f38333cb4`, also unexplained. Upstream still sends `false`.
- **Change:** the first request and WebSocket continuations send `true`. A loopback fixture with two calls in one response showed a real defect on the base: both calls ran, but results were sent in completion order. Both turn loops now keep declaration order.
- **Check:** 7 tests in `request_only_recall_wire`, 405 in the three provider crates, one live run on gpt-6.1-sol through isolated OAuth.
- **Observed live:** the model returned 1, 1 and 0 calls across three requests for two independent reads. Both continuations were accepted. The flag alone did not reduce round trips.
- **Follow-up in the same wave:** the shared prompt now tells every family to emit independent calls in one response. Whether that changes behaviour is not measured.

## 4. Tool failures, 2026-12-08

- **Taxonomy, 30 days:** `swarm` 1,016 errors of 16,105 calls (6.3%), `todo` 564 of 12,023 (4.7%), `user_response` 76 of 86.
- **Top causes:** `swarm message` without a target 41.9% of swarm errors, `limits: null` 9.6%, unknown target 8.6%, `summary` used to aggregate 8.5%. `user_response` failed only for sessions with no Desktop client.
- **Change:** a worker's untargeted `message` goes to its parent. Null optional fields mean absent. `summary` accepts one target. `todo add` inherits phase and lane. `user_response` is hidden before the first request when no capable client is attached, and from the Code Mode catalog. Errors that stay name what to send instead.
- **Check:** 214 tests in the coordination slice and 34 in the client slice. Replaying sampled argument shapes, the fixed parsers accept 931 of 1,016 `swarm` errors and 208 of 564 `todo` errors. That is parser acceptance, not proof the original call would have succeeded.
- **Left as errors:** unknown targets and scope denials, unknown `todo` update fields such as `completion_evidence`, malformed `phases` replacements, external Desktop and search-provider failures.

## 5. First request trimmed, family deltas on by default, 2026-12-08

- **Change:** system prompt rewritten in short imperatives, repository link and duplicate build SHA removed, skills catalog capped at 6,144 bytes with all 109 model-invocable names kept. A built-in family table sits under user `[[agents.model_prompts]]` rules: OpenAI keeps the `agentgrep`, Code Mode and `batch` steering and prefers `apply_patch` for multi-hunk edits. Claude and DeepSeek drop that steering, which they follow under 1% of the time. Every family is told to emit independent tool calls in one response. No tool is removed from any family.
- **Tried and reverted:** shorter definitions for 20 tools. They saved about 2.4 KB of a 46 KB array and broke five tests that pin wording on purpose, such as the macOS restraint to act only on the requested task.
- **Measured wire bytes, first request, owner context linked, merged binary `3974430ef` against base:** raw body 80,379 to 66,160 on DeepSeek main, 79,761 to 65,571 on Claude main, 71,011 to 57,258 on OpenAI main. Static system text 32,679 to about 20,700. Skills catalog 16,721 to 6,053. One sample per route. Branch-level tables are in `init-prompt-audit.md`.
- **Limits:** answer quality under the shorter prompt was not measured. The saving is about 3,500 tokens against a 189k median request.
- **Seen once, not reproduced:** one capture run failed at daemon start with `Cannot change OpenAI credential mode while a request is in progress`. 40 further starts each on the base and merged binaries passed. The code path is unchanged by this wave.

## 6. Outcome records, 2026-12-08

- **Change:** the request ledger gains `worker_runs`, `worker_outcomes`, `request_context` and `session_first_prefix`. Existing tables and rows are untouched. `measure_sessions.py` prints tokens and round trips per completed worker and completion rate by model and profile, and still runs on a store without the new records.
- **Check:** 12 tests including migration and all five terminal states. An isolated run recorded one completed worker with a PASS verdict and one stopped worker.
- **Not recorded:** hidden provider retries, tokens without a usage report, the actual bill.
- **Found after rollout:** the first live workers had outcome rows with a terminal state and verdict but zero requests and tokens. Cause: `b68fb38f6` (2026-12-08) stopped ledgering debug sessions, and every swarm worker is flagged debug. The last worker row in the ledger is from 2026-12-08 06:04 UTC. Swarm workers are ledgered again. Requests made by workers between that time and the fix are not recoverable from the ledger, only from session journals.
- **Effect on the baseline:** small. Entry 0 covers 2026-11-26 to 2026-12-08 12:13 UTC, so its last six hours hold no worker rows. Workers were 83% of its rows.

## 7. Stored-result previews, 2026-12-08

- **Correction to the baseline:** the 16 KiB inline cap shipped on 2026-12-04 in `713539707`. The 30-day p90 of 25 KB for `exec` and 21 KB for `batch` mostly predates it. In the last 24 hours of the window no `bash`, `batch`, `exec` or `read` result exceeded the cap.
- **Measured:** 1,108 of 2,107 stored results were opened, costing 1,927 `read_result` calls.
- **Change:** the stored-result notice shows the head and the tail, a line count, and the exact `read_result` selector for the first omitted part. The cap and elision are unchanged.
- **Predicted, not observed:** 17% fewer preview bytes over 2,058 replayed artifacts. No visible change in follow-up calls.
- **Cache misses:** of 336M uncached input tokens in 12 days, harness-caused reasons (`prefix_changed`, `compaction`, `tools_changed`) account for about 11M. 234M carry no miss reason and are the normal appended suffix. Nothing was changed here.

## 8. Live recheck on the installed build, 2026-12-08

- **Installed:** CLI, Desktop and the shared daemon at `a761ca831`. Two acceptance smokes passed (7 flows each) before the two rollouts.
- **Method:** real workers spawned through `swarm` on `openai:gpt-6.1-terra`, same working directory and briefs as entry 1. One sample each.
- **Observed first request:** no profile 23,417 to 20,300 prompt tokens. `scout` 17,163 to 16,897.
- **Observed tool set:** `scout` now has 12 tools including `read_result`. `user_response` is absent from both workers. A worker's `swarm message` without a target succeeded.
- **Observed outcome row:** the `scout` probe recorded `completed`, verdict PASS, 9 provider requests, 8 tool calls, 1 tool error, 162,701 input tokens of which 146,816 cached, and a first prefix of 15,215 system bytes plus 21,033 tool-definition bytes.
- **Not improved:** the model sent one tool call per response in every request. It read the two files through one `batch` call, which costs one round trip either way.
- **New finding:** reading two files took 9 requests and 162,701 input tokens. Four of the eight tool calls were `todo`, and one failed with `duplicate todo name` against the seeded lane item. The coordination ritual, not the task, set the cost of this worker.

## Open after wave 2

- Worker ceremony: `todo` round trips on trivial tasks, and the duplicate-name error against the seeded lane item.
- Whether the grouping rule makes any model emit parallel calls. Count multi-call responses per family after a week.
- Answer quality under the shorter prompt and the family deltas.
- Four tests fail on the base commit too: two in `provider_catalog_tests`, `api_key_inference_uses_the_bare_provider_entry`, `same_account_zero_read_explains_what_was_ruled_out`.
- The replay set of past tasks from the iteration protocol.
