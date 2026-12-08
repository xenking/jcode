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
- **Owner decision:** pending.
