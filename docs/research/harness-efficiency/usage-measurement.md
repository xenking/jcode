# Jcode usage measurement, December 2026

**Goal.** Quantify the owner's real request and tool workload before changing the prompt or tool surface by role or model family. This is a census of retained local records, not a controlled comparison and not a billing statement.

## Window, sources, and units

- **Measured.** The half-open window is **2026-11-08 12:13:50.581 UTC to 2026-12-08 12:13:50.581 UTC**. In the session's UTC+11 zone that is November 8 to December 8 at 23:13:50.581. Source semantics checked at `a1ad56731f03190654e9c5a62f6d173d82442b57`.
- **Measured.** The schema probe examined 24 recent snapshots, 20 recent journals, three each of the tool surface and KV cache sidecars, and SQLite table definitions. The measurement itself did not sample: it inventoried 1,821 snapshots and 1,075 journals and streamed their contents. There were 1,742 distinct sessions with an in-window assistant message (514 main, 1,228 worker), 266,128 such messages and 267,885 direct tool calls. Auxiliary files and backups are not additional sessions. Main includes coordinators and non-swarm sessions. An ID can appear under several models after switching; role and overall totals are deduplicated.
- **Measured.** `request-usage-v1.sqlite3`: `requests` has attempt ID, session ID, timestamp, provider, model, API method, cached and uncached input, output and cache-miss metadata. `request_stats` optionally adds cache writes and metered/API-equivalent cost. One row in `requests` is one usage-reported attempt, including partial failures if usage arrived. `unknown_attempts` has 47 more attempts without confirmed usage, not included in tokens or request-rate denominators. The first retained request is **November 26, 2026 19:48:51.769 UTC**. Reported-at time filters the ledger; the earlier 18 days do not have ledger rows. The database is opened `mode=ro` and a single SQLite read transaction pins the ledger snapshot.
- **Measured.** `session_*.json` has creation/update time, latest model, `is_swarm_worker`, `is_debug`, lifecycle status and message array. Messages have IDs, timestamps, roles, structured `tool_use` and `tool_result` blocks, optional `is_error`, and sometimes `token_usage` with prompt/output/cache counters, `request_elapsed_ms` and `attempt_timings`. Journals add `meta` and `append_messages` arrays. We replay the readable journal after its snapshot, deduplicate by message ID in each session, and omit 11,384 pre-creation assistant messages, chiefly inherited copies. `is_debug` is not a test flag here: production headless spawn sets it, so its 1,407 observed sessions are retained. Unknown-role ledger rows are not assigned a role from their model.
- **Inferred attribution.** To associate an assistant message with a model, find a unique candidate model in the same session within ±5 s of the last recorded attempt's estimated finish (otherwise the assistant timestamp), with identical prompt and output token counts. This accounts for 124,184 messages. For 2,052 more, use the only ledger model seen in that session; for 139,823 use the saved model when there is no ledger evidence; 69 ambiguous messages from multi-model ledger sessions remain unknown. Historical routing, model switching and retained fragments can misattribute tool behavior and timings. Ledger model counts do not depend on this inference.
- **Measured.** `state/swarm` contains the latest membership status and optional `terminal_since_unix_ms`, not a run history. `stopped-sessions` holds revocable admission markers, not task outcomes or trustworthy runtime timestamps. `model-usage-v1.sqlite3` counts turns, not attempts or tokens. `state/session-telemetry` and quota caches describe latest context/budget, not a request time series. `logs/api-timing.log` times API-bridge round trips, not model generation. `.kv-cache` stores hashes and the most recent baseline, not prompt component token counts. `.tool-surface` stores the last saved tool definitions, not first-request wire bytes.

Run from the repository root with Python 3.10+ (stdlib only):

```bash
python3 -B docs/research/harness-efficiency/scripts/measure_sessions.py \
  --home "$HOME/.jcode" --end 2026-12-08T12:13:50.581+00:00 \
  > "$JCODE_SCRATCH_DIR/harness-usage-measurement.json"
```

`--days` defaults to 30, `--end` to now. The JSON contains aggregates only, including every observed model × role × public tool cell and the denominators for each percentile. Public tool names are allowlisted; privately configured names are grouped as `external/unknown`. The scan streams snapshots by message and journals by line and keeps only one session's join state plus numeric aggregates. The end date is pinned, but live retention, compaction and sidecar rewrites can change a subsequent result. The final measured run took 42.8 s at 442 MB peak RSS on this host. Synthetic checks covered chunk boundaries, heredocs, overlap, model and role attribution, matched errors, retry detection and no leakage of fixture text.

## Requests, tokens and cost

**Measured ledger.** 735 sessions, 125,056 usage-reported attempts, **26.412B input tokens**, 26.076B cached reads, **335.76M uncached input**, 54.877M output. Cached reads were **98.73% of input tokens**; 99.71% of attempts had a nonzero cache read. `input = cached_input + uncached_input`; cache writes are already part of uncached input when available, not an extra input total. Write counters exist on 1,046 rows (971,830 tokens), too sparse to estimate total writes. Per-session totals are input plus output in the window and include repeated cached input across requests. The only cost is **$70.87 API-equivalent on 1,046 attempts (0.84%)**; there are no metered dollars recorded in the window. No extrapolation to subscription spend or ROI.

**Measured retained transcript.** Across 30 days, 265,838 assistant messages contain explicit `prompt_tokens`: 51.951B input, 50.832B cache-read and 120.670M output, with per-session input+output p50/p90 10.95M/71.74M. Main p50/p90 was 0.25M/52.95M (514 sessions) and worker was 16.48M/74.52M (1,228). This is an independent, overlapping series of saved final usage, not extra requests or spend to add to the ledger. It omits unsaved/compacted responses, attempts that never produced an assistant record, and records without `prompt_tokens`. Comparison is sensitive to task mix, routing, cache policy and session length.

Ledger input, cache and output are in millions. `T/L sessions` is distinct transcript/ledger sessions in the model and role cell. A blank or `n/a` means no applicable rows; rounded `0.00` can be positive. Cost cells show API-equivalent dollars and row count; `n/a` does not mean free.

| Model / role | T/L sessions | Attempts | Input M | Cached M | Output M | Cache read | Tokens/session p50/p90 M | API-equivalent USD (n) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| All / main | 514 / 144 | 20,684 | 4,582.50 | 4,511.50 | 9.24 | 98.45% | 0.10 / 39.42 | 70.68 (1,009) |
| All / worker | 1,228 / 583 | 104,361 | 21,829.24 | 21,564.57 | 45.64 | 98.79% | 19.11 / 91.13 | 0.19 (37) |
| All / unknown | 0 / 8 | 11 | 0.16 | 0.07 | <0.01 | 44.99% | 0.01 / 0.09 | n/a |
| claude-fable-5-2 / main | 8 / 7 | 6,230 | 1,559.30 | 1,534.03 | 4.81 | 98.38% | 87.19 / 771.13 | 1.85 (9) |
| claude-haiku-4-5-20251001 / main | 2 / 2 | 3 | 0.06 | 0.03 | <0.01 | 46.75% | 0.03 / 0.03 | n/a |
| claude-haiku-5-5 / main | 27 / 22 | 221 | 19.84 | 19.19 | 0.13 | 96.71% | 0.03 / 0.43 | n/a |
| claude-haiku-5-5 / worker | 1 / 1 | 15 | 0.64 | 0.59 | <0.01 | 92.81% | 0.64 / 0.64 | n/a |
| claude-opus-5-5 / main | 198 / 17 | 1,337 | 212.73 | 208.36 | 0.73 | 97.95% | 4.21 / 39.42 | 18.42 (397) |
| claude-opus-5-5 / worker | 74 / 61 | 12,216 | 3,863.66 | 3,838.55 | 7.77 | 99.35% | 40.71 / 157.33 | n/a |
| claude-sonnet-5 / main | 3 / 1 | 5 | 0.17 | 0.13 | <0.01 | 79.44% | 0.17 / 0.17 | n/a |
| claude-sonnet-5-5 / main | 15 / 1 | 12 | 1.10 | 0.98 | 0.01 | 88.74% | 1.11 / 1.11 | n/a |
| claude-sonnet-5-5 / worker | 71 / 29 | 3,826 | 891.18 | 881.11 | 2.87 | 98.87% | 23.20 / 95.24 | n/a |
| deepseek-v4-pro / worker | 27 / 11 | 534 | 70.67 | 67.72 | 0.33 | 95.82% | 6.41 / 10.38 | n/a |
| deepseek-v4.1-flash / main | 41 / 3 | 950 | 210.10 | 204.05 | 0.46 | 97.12% | 0.46 / 209.73 | n/a |
| deepseek-v4.1-flash / worker | 159 / 127 | 21,276 | 5,255.26 | 5,185.01 | 12.83 | 98.66% | 18.00 / 121.82 | n/a |
| gpt-6-luna / main | 34 / 34 | 278 | 19.64 | 18.91 | 0.05 | 96.28% | 0.01 / 0.45 | n/a |
| gpt-6-luna / worker | 2 / 1 | 2 | 0.01 | 0.00 | <0.01 | 0.00% | 0.01 / 0.01 | n/a |
| gpt-6.1-terra / main | 87 / 10 | 6,956 | 1,644.30 | 1,626.13 | 1.86 | 98.90% | 3.62 / 46.62 | 2.31 (332) |
| gpt-6.1-terra / worker | 343 / 151 | 16,234 | 2,128.74 | 2,096.58 | 4.32 | 98.49% | 4.57 / 41.20 | 0.19 (37) |
| gpt-6.2-astra / main | 22 / 16 | 1,585 | 322.68 | 317.17 | 0.40 | 98.29% | 0.18 / 69.10 | 48.10 (271) |
| gpt-6.2-sol / main | 73 / 41 | 3,107 | 592.59 | 582.53 | 0.79 | 98.30% | 0.06 / 39.98 | n/a |
| gpt-6.2-sol / worker | 564 / 248 | 50,258 | 9,619.08 | 9,495.01 | 17.50 | 98.71% | 26.25 / 85.98 | n/a |

The JSON additionally lists 11 attempts with unknown role (Haiku 5.5: 3, Opus 5.5: 3, Luna: 5) and 54 transcript model/role memberships with no ledger row in those cells (GPT-6.1 Sol: 38; inferred unknown: 14; DeepSeek V4 Pro main: 2). Model membership can outnumber distinct sessions.

## Tool demand, bytes and failures

**Measured direct calls.** 267,871 of 267,885 calls have a matched text result (`tool_use.id` → `tool_result.tool_use_id`); 4,848 are flagged errors (1.81%). One result observation is the stored UTF-8 result text, counted once, including error text. Total **831,380,009 bytes** is a proxy for newly inserted textual context, not cumulative wire bytes or billed tokens. Truncation, result handles, image blocks, provider transformations, compaction and repeated replay can change the actual request payload. The table excludes nested `exec`/`batch` child calls unless separately persisted as model-visible tool calls.

| Tool | Calls | Call share | Matched results | Flagged errors | Result p50 B | Result p90 B | Result bytes |
|---|---:|---:|---:|---:|---:|---:|---:|
| bash | 129,679 | 48.41% | 129,671 | 1.39% | 751 | 5,338 | 267,372,380 |
| bg | 30,666 | 11.45% | 30,665 | 0.71% | 847 | 4,021 | 51,858,675 |
| read | 18,637 | 6.96% | 18,637 | 0.60% | 3,496 | 9,145 | 84,771,208 |
| exec | 15,224 | 5.68% | 15,224 | 0.87% | 2,794 | 25,249 | 128,368,741 |
| swarm | 14,560 | 5.44% | 14,557 | 6.49% | 578 | 1,564 | 15,859,929 |
| edit | 11,974 | 4.47% | 11,973 | 4.51% | 2,131 | 6,496 | 38,311,497 |
| apply_patch | 11,816 | 4.41% | 11,816 | 1.16% | 3,290 | 9,020 | 50,224,619 |
| todo | 11,351 | 4.24% | 11,350 | 4.59% | 1,926 | 7,324 | 60,112,500 |
| batch | 8,730 | 3.26% | 8,730 | 0.36% | 5,980 | 20,944 | 75,068,383 |
| agentgrep | 6,604 | 2.47% | 6,604 | 0.67% | 1,046 | 5,085 | 13,694,870 |
| write | 4,100 | 1.53% | 4,100 | 0.34% | 4,318 | 12,995 | 25,165,583 |
| read_result | 1,900 | 0.71% | 1,900 | 1.16% | 7,910 | 8,207 | 11,730,717 |
| macos_computer_use | 581 | 0.22% | 581 | 4.82% | 184 | 1,401 | 271,140 |
| skill_manage | 434 | 0.16% | 434 | 14.98% | 5,206 | 11,138 | 3,568,447 |
| session_search | 320 | 0.12% | 320 | 2.81% | 4,124 | 13,177 | 1,822,008 |
| ask | 272 | 0.10% | 272 | 8.46% | 188 | 629 | 86,403 |
| external/unknown | 228 | 0.09% | 228 | 3.95% | 144 | 7,300 | 427,583 |
| load_tools | 138 | 0.05% | 138 | 2.17% | 47 | 68 | 7,231 |
| mcp | 136 | 0.05% | 136 | 8.09% | 440 | 9,182 | 311,204 |
| user_response | 86 | 0.03% | 86 | 88.37% | 60 | 1,377 | 22,419 |
| desktop_selfdev | 80 | 0.03% | 80 | 62.50% | 84 | 350 | 40,123 |
| selfdev | 75 | 0.03% | 75 | 5.33% | 693 | 1,971 | 72,653 |
| desktop | 61 | 0.02% | 61 | 45.90% | 70 | 61,334 | 1,269,406 |
| rollout_wait | 59 | 0.02% | 59 | 6.78% | 202 | 558 | 16,311 |
| schedule | 32 | 0.01% | 32 | 21.88% | 809 | 1,419 | 67,741 |
| webfetch | 31 | 0.01% | 31 | 12.90% | 3,547 | 38,276 | 353,724 |
| memory | 23 | 0.01% | 23 | 0.00% | 7,225 | 50,723 | 377,968 |
| browser | 21 | 0.01% | 21 | 14.29% | 347 | 560 | 8,067 |
| websearch | 21 | 0.01% | 21 | 42.86% | 210 | 3,558 | 27,744 |
| jcode_docs | 17 | 0.01% | 17 | 0.00% | 3,736 | 12,069 | 82,760 |
| applet | 14 | 0.01% | 14 | 7.14% | 142 | 151 | 2,066 |
| conversation_search | 14 | 0.01% | 14 | 0.00% | 266 | 949 | 5,712 |
| gmail | 1 | <0.01% | 1 | 0.00% | 197 | 197 | 197 |

**Measured/inferred details.** `edit` had 540 errors on 11,973 matched results (4.51%): 130 `old_string` misses (1.09%) and 69 ambiguous matches (0.58%) identified by error markers. `apply_patch` had 137 errors on 11,816 results (1.16%); 126 (1.07%) matched stale context, failed hunk or conflicting EOF markers. The 126 are a lower bound on recognized patch rejects; the 137 includes policy, I/O and other errors. Legacy `multiedit`/`patch` roll into the current names. Separately, 3,685 `bash` results (2.84%) carry a nonzero shell exit suffix; Jcode need not flag these as tool errors (e.g. a search with no matches).

**Inferred lower bounds.** Six persisted calls have invalid object/name shape, and 331 other results match known argument-validation error markers (combined 0.126% of calls). These miss malformed calls discarded before persistence, model-native server tools, and input validation using unknown error text. Immediate retry means the same name and canonically sorted arguments, after a flagged failure/nonzero shell exit in the preceding assistant batch without an intervening human prompt. It found 13 (0.0049% of calls), not every recovery. Changed args, unattended retries and unpersisted failures are not detected. Tool errors are runtime flags, not necessarily failed tasks.

**Inferred parallelism.** 1.008 calls per saved assistant response with usage (p50/p90 both 1, n=265,876); main 1.002, workers 1.009. This is a batching proxy, not an estimate of parallel subprocesses; `exec`, `batch`, `bash` and swarm can fan out underneath one direct call. Bash p50/p90 **5/11** shell segments (129,679 calls; main 5/12, worker 5/10), mean 5.91. The approximation splits nonempty segments at unquoted `;`, `&&`, `||`, `|`, `&` and newline, ignoring simple quotes, escaped newlines, comments and common here-doc bodies. It does not resolve shell grammar, command substitutions, loop iterations, or scripts invoked by a segment.

**Measured registry candidates under 0.5% and observed as eager on at least one saved surface:** `applet`, `ask`, `browser`, `calendar`, `conversation_search`, `desktop`, `gmail`, `jcode_docs`, `macos_computer_use`, `maintainer_feedback`, `mcp`, `memory`, `panel`, `rollout_wait`, `schedule`, `selfdev`, `session_search`, `skill_manage`, `user_response`, `webfetch`, `websearch`. `calendar`, `maintainer_feedback` and `panel` had zero calls. `mcp_call`, `mcp_search`, `side_panel` had zero calls and no eager exposure in this sample. Eleven of these registry tools already defer when the route supports native deferred loading. `load_tools` is the conditional loader; `desktop_selfdev` is mode-specific. Latest surfaces are not the default of every session or the first request. Rare safety, approval, search and recovery tools should not become unreachable solely because their call share is small.

## Latency, first request and worker coverage

**Measured timing subset.** Final attempt wall time p50/p90 **7.45/16.48 s** (126,312 saved assistant responses with timing, 47.5% of those with usage). Explicit `attempt_timings` records 76,528 timed attempts, including prior attempts when preserved, at **7.30/15.72 s** p50/p90. First stream event p50/p90 3.02/6.17 s (76,246); it is not necessarily first visible text. Output tokens/active-stream-second p50/p90 53.4/166.5 (76,161); exclude zero-output/no-active-time records. Not user-observed end-to-end time: tool execution, queueing outside the attempt, retries not saved, prompt length, concurrency, effort, upstream route and stream format all confound this comparison.

| Model / role | Calls per saved response with usage | Final attempt p50/p90 s (n) | Active output tok/s p50 (n) |
|---|---:|---:|---:|
| All / main | 1.002 | 8.29 / 15.53 (22,132) | 52.8 (11,955) |
| All / worker | 1.009 | 7.26 / 16.80 (104,180) | 53.7 (64,206) |
| claude-fable-5-2 / main | 1.038 | 7.23 / 16.49 (6,232) | 125.8 (2,686) |
| claude-opus-5-5 / main | 0.996 | 4.35 / 11.35 (1,402) | 138.5 (1,282) |
| claude-opus-5-5 / worker | 1.048 | 5.32 / 13.04 (12,269) | 136.1 (7,418) |
| claude-sonnet-5-5 / worker | 1.061 | 5.18 / 12.54 (3,829) | 165.6 (2,759) |
| deepseek-v4-pro / worker | 1.073 | 7.33 / 22.13 (534) | 111.6 (286) |
| deepseek-v4.1-flash / worker | 1.094 | 5.33 / 15.79 (21,277) | 137.2 (17,357) |
| gpt-6.1-sol / worker | 0.993 | n/a | n/a |
| gpt-6.1-terra / main | 0.981 | 9.88 / 16.50 (7,484) | 51.3 (4,661) |
| gpt-6.1-terra / worker | 0.972 | 7.39 / 14.05 (16,279) | 52.4 (7,770) |
| gpt-6.2-astra / main | 1.005 | 10.16 / 16.41 (1,579) | 48.4 (1,536) |
| gpt-6.2-sol / main | 0.950 | 7.87 / 13.35 (3,958) | 49.4 (1,785) |
| gpt-6.2-sol / worker | 0.988 | 8.57 / 18.76 (49,973) | 49.3 (28,599) |

**Measured first-prompt load, unknown decomposition.** The first saved assistant's explicit prompt count, in in-window-created sessions with no detectable inherited history, is **25,070/33,568 tokens p50/p90** (n=1,721). Main is 23,638/31,766 (n=493); worker 25,772/33,900 (n=1,228). Readable latest tool surfaces have p50/p90 73/90 definitions and 80,856/101,268 compact JSON bytes (n=1,198). Only 43 sessions in the first-prompt sample store a system override; it is not necessarily the full effective prompt. Neither provider-specific fixed tokens (system+schemas) nor the conversation fraction is measured. The first saved response can follow invisible retries, and later tool surfaces can include deferred definitions and role/route changes. Do not divide the latest schema bytes by first-prompt tokens.

**Measured worker coverage.** Only **5 stopped, 0 completed and 0 failed** have a retained terminal timestamp out of 1,228 observed workers. This is evidence of insufficient outcome retention, not a 100% stop rate. Four stops were attributed to saved-model GPT-6.1 Terra and one to Opus 5.5. Median creation-to-terminal elapsed is 67 minutes (n=5), with idle time included; p90 is 21.2 days, driven by one Opus session. Registry is current state and old terminal records expire. Closed transcript status and absence of a stop are not a completion signal. For all workers, direct calls are 124/342 p50/p90 (n=1,228), ledger input+output 19.11M/91.13M (n=583), and summed observed final-request wall 20.6/62.6 minutes (n=587). The latter is incomplete provider time, not elapsed lifetime or a task-duration comparison. Worker outcomes and per-worker totals are grouped by saved model; a worker can use other models, whereas the request table attributes tokens to the actual ledger model.

| Saved worker model | Workers | Completed/failed/stopped recorded | Calls p50/p90 | Ledger tokens p50/p90 M (n) | Sum of observed final request s p50/p90 (n) |
|---|---:|---:|---:|---:|---:|
| Claude Haiku 5.5 | 1 | 0/0/0 | 12 / 12 | 0.6 / 0.6 (1) | 48 / 48 (1) |
| Claude Opus 5.5 | 64 | 0/0/1 | 157 / 365 | 34.3 / 156.8 (51) | 1,234 / 2,369 (52) |
| Claude Sonnet 5.5 | 70 | 0/0/0 | 153 / 377 | 23.2 / 102.1 (28) | 817 / 2,015 (28) |
| DeepSeek V4 Pro | 22 | 0/0/0 | 94 / 178 | 8.3 / 15.1 (6) | 784 / 1,433 (6) |
| DeepSeek V4.1 Flash | 136 | 0/0/0 | 197 / 384 | 26.5 / 126.7 (104) | 1,248 / 3,304 (104) |
| GPT-6 Luna | 2 | 0/0/0 | 30 / 60 | <0.1 / <0.1 (1) | 15 / 15 (1) |
| GPT-6.1 Sol | 33 | 0/0/0 | 135 / 298 | n/a | n/a |
| GPT-6.1 Terra | 340 | 0/0/4 | 68 / 296 | 4.9 / 56.0 (148) | 509 / 2,625 (151) |
| GPT-6.2 Sol | 560 | 0/0/0 | 134 / 344 | 28.7 / 95.3 (244) | 1,761 / 4,700 (244) |

## Five findings for the next iteration

1. **Measured: keep the stable prefix cheap to reuse.** 98.73% of ledger input is cache-read, but the remaining 1.27% still amounts to 335.76M input tokens in 12 days. Prototype stable, versioned surfaces by role rather than rebuilding them mid-session. Check warm and cold uncached input separately; API-equivalent coverage is too thin to claim a dollar saving.
2. **Measured: focus on worker loops and the critical path.** Workers account for 83.45% of reported attempts and 82.65% of input, yet the mixed-role direct-call p90 is one per response. Compare task-matched worker attempts-to-done and time-to-result, not raw model TPS. `bash` already packs five shell segments at the median; `exec` and `batch` may hide more work. Parallelizing bodies inside calls will not necessarily reduce the number of model round trips.
3. **Measured: four tools dominate injected text.** `bash`, `exec`, `read` and `batch` contribute 555.58 MB (66.83%) of matched result bytes. Prioritize edit-ready ranges, short summaries and result handles with retrieval as needed. A byte is not a token, and aggressive elision can trade bytes for follow-up requests or correctness. A/B against both text volume and task success.
4. **Inferred: try lean worker/scout defaults, but measure the actual payload first.** Worker first prompts are already 25.8k tokens at the median, even though the fixed fraction is unknown. Several rarely called tools remain eager on observed surfaces; some routes already defer them. Instrument size by effective system, schema and conversation component for the first attempt, then test a stable on-demand surface per tier. Keep `ask` and critical recovery routes reachable; do not remove a tool globally from its frequency alone.
5. **Measured and inferred: behavior differs more than the direct-call averages suggest.** For cohorts with at least 2,000 calls, rank tool histograms by total variation from the rest of the same role (0 identical, 1 disjoint). Main **GPT-6.1 Terra** is most different (0.355, 28% `bash` and 15% `swarm`). Workers **GPT-6.1 Sol** (0.325; 18% `bash`, 15% `batch`, 14% `exec`), **Claude Sonnet 5.5** (0.323; 75% `bash`), **Claude Opus 5.5** (0.291; 69% `bash`), and **DeepSeek V4.1 Flash** (0.281; 68% `bash`, 7% `apply_patch`) stand out. **GPT-6.2 Sol** is less divergent by calls (0.168) but alone produces 110.15 MB of worker `exec` results. These differences support testing tool guidance or disclosure by family within the same tier, not selecting a model solely from usage. The heaviest sessions assigned to stronger models, older saved-model attribution, tool availability, and missing terminal outcomes confound the result. Add durable outcomes and matched-task trials before rolling out per-family policies.
