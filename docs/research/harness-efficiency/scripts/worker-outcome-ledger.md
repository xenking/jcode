# Worker outcome ledger

One outcome describes the first terminal transition of a spawned worker session. A follow-up turn in the same session is not another spawn. Spawn captures the worker session, coordinator session, initial model, effort, profile, isolation, and UTC time. A terminal transition adds UTC end time, `completed`, `failed`, `stopped`, `timed_out`, or `budget_exhausted`, and an optional `PASS`, `ISSUES`, or `BLOCKED` at the start of its final report. An exhausted runtime limit is `timed_out`; timing out while waiting for a worker does not end that worker. A crash is `failed`.

- `worker_runs`: immutable spawn metadata, then write-once terminal state and verdict, with counters for admitted registry calls and returned registry errors. Pending rows are open spawns, not completed tasks. A fresh daemon on the same socket closes unfinished rows from the previous process as failed; an in-place exec reload can continue them.
- `request_context`: one row at each admitted agent-to-provider attempt boundary, with request ID, session ID, UTC time, role (`root` or `worker`), optional profile, and a flag for attempts later confirmed unsent. The ID joins reported tokens and pricing in the existing `requests` and `request_stats` tables. Requests without usage still count as attempts. This is a harness round trip, not an HTTP packet count; provider-internal retries without an exposed attempt boundary are not visible.
- `session_first_prefix`: the first tracked attempt in a session, its system prompt bytes (static plus dynamic UTF-8 segments), serialized eager tool-definition bytes and eager/deferred definition counts. The byte count excludes provider framing and deferred tool definitions. Historical sessions with prior ledger usage are not backfilled or relabeled as having a first request.
- `worker_outcomes`: one read row for each terminal run, with provider attempts, registry tool calls/errors, total input (including cached input), cached input, output, and priced spend where available. Partial reported usage counts. The usage join is limited to attempt starts between spawn and terminal timestamps. Pricing is the existing request ledger's metered amount or API-equivalent estimate, kept separate. No replacement price is assigned where none exists.

SQLite work for the added telemetry goes to one ordered background writer. Headless startup awaits its spawn row before starting the turn. Existing ledger tables are unchanged. The report groups by spawned model and profile and takes completion rate over terminal runs in the window. It shows averages for completed workers and overall tokens/round trips spent per completion (which also include unsuccessful workers).

No transcript text or tool arguments are stored here. Pre-registry tool rejections, failures returned as ordinary tool output, SDK-owned operations, and provider-internal calls are outside these counters. A provider response without usage contributes a round trip, not an invented token count. Crash recovery records the time the replacement daemon discovers the orphan, not the unknown crash instant. An abrupt exit can lose queued events; a durable open spawn remains recoverable on the same socket.

## Verification

Build `justrust build --no-default-features --bin jcode --target-dir "$PWD/target" --locked`, then run `python3 docs/research/harness-efficiency/scripts/check_worker_outcomes.py target/debug/jcode`. The probe creates its own `HOME`, `JCODE_HOME`, `TMPDIR`, and daemon socket, enables `JCODE_TEST_SESSION=1`, and sends real swarm tool calls against loopback SSE. It reads SQLite directly and checks the reporting CLI against those rows.

Measured on December 8, 2026 UTC. Both workers used the same coordinator, `session_goat_1796743786919_ac935926046702a3`, with model `gpt-6.1-sol`, effort `low`, profile `task`, and `read-only` isolation.

| Worker session | Spawn → end UTC | State | Verdict | Requests | Tool calls / errors | Input / cached / output | Tariff µUSD |
| --- | --- | --- | --- | ---: | ---: | ---: | ---: |
| `session_dolphin_1796743787224_724523c840e0c822` | 15:29:47.361978 → 15:29:47.752890 | completed | PASS | 2 | 1 / 1 | 34 / 14 / 10 | 142 |
| `session_octopus_1796743787485_7a806e96074bdf37` | 15:29:47.490776 → 15:29:48.824349 | stopped | null | 2 | 0 / 0 | 34 / 14 / 10 | 142 |

First-prefix rows (system bytes, tool-definition bytes, eager tools, deferred tools): root `(2932, 33746, 22, 11)`; each worker `(3489, 27698, 19, 11)`. The report gave 44 tokens and 2 round trips per completed worker, 50% completion, and 88 tokens and 4 round trips per completion when unsuccessful work is included. The tariff was calculated for fake usage and was not billed.
