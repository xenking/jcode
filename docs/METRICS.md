# Provider attempt metrics

A turn can include several provider requests. A retry is a new attempt, not a continuation of the old attempt's clock. These are observations at Jcode's provider-stream boundary, not provider-side clocks.

| Field | Definition |
| --- | --- |
| `sent_at` | UTC timestamp when Jcode dispatches the request. For an in-stream retry, the time Jcode receives `RetryRollback`. |
| `first_event_ms` | Monotonic offset to the first model event, including a usage or tool event. Locally generated connection, routing, and status notifications do not count. |
| `first_text_ms` | Offset to the first nonempty text delta. This is TTFT. |
| `first_reasoning_ms` | Offset to the first nonempty reasoning delta or reasoning summary. Not TTFT. |
| `active_stream_ms` | From the first model event until message end or stream exit, subtracting time spent executing inline Jcode tools. Tools executed after a provider response do not enter the clock. |
| `total_ms` | Offset to stream exit. Includes the initial wait and in-stream tool work. Excludes the agent's network-recovery wait between dispatches. |
| `cancel_accepted_ms` | Offset when the active-turn registry accepted Cancel during this attempt. Finish Now and reload are not Cancel. |
| `cancel_completed_ms` | Offset when the cancelled attempt stopped receiving provider events. This does not measure later transcript or tool cleanup. |

Output rate is provider-reported output tokens for **this attempt** divided by `active_stream_ms` converted to seconds. No rate is reported for zero tokens or zero measured active time. Waiting for the first event does not enter the denominator. Jcode cannot time the execution of hosted tools that the provider does not expose as distinct intervals.

The daemon attaches the computed rate to existing token-usage updates. The TUI footer, Runtime info widget, and swarm status use that rate rather than timing event receipt or redraws. Runtime also shows the last available completed attempt's first-event, text, reasoning, active, and total times. Timing stays absent on legacy wire events. The direct TUI uses the same clock when talking to a provider without a daemon.

Session JSON stores `attempt_timings` next to `request_elapsed_ms` in assistant usage. Retries that produced no separate assistant message are carried forward on the next saved assistant message in that turn. If a turn ends without a saved assistant message, there is no message to attach those timings to. Old sessions are unchanged on round-trip, and `request_elapsed_ms` is retained for compatibility. Do not treat it as active streaming time.

A provider-internal retry is visible here only if the adapter reports it. An adapter that emits `RetryRollback` before its own backoff includes that backoff in the next attempt's wait. Individual HTTP retries hidden inside an adapter are not represented as separate attempts.
