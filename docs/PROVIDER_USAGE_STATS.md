# Provider usage stats

One request row contains a request ID, session ID, UTC time, provider, served model, route, fresh input, output, cache reads and writes, and optional cost in USD micros. The daemon records the last usage snapshot for each reported upstream attempt, including a retry that reported usage before being abandoned. It keeps older cache-miss diagnostics and extends the existing SQLite ledger without changing the table used by older writers.

Cache hit rate is cache reads divided by fresh input plus cache reads, excluding writes. `input_tokens`, `cache_read_tokens`, and `cache_write_tokens` are disjoint for new rows. Older ledger rows count known prompt and output tokens, but do not disclose the write split or cost. Coverage counts distinguish that history from reported zeroes and distinguish API-equivalent estimates from metered amounts.

```sh
jcode stats --summary --days 7
jcode stats --json --session SESSION_ID --by-session
```

The CLI needs an active daemon and API bridge. `/stats` in the TUI and Desktop queries the connected runtime. SDK callers can query `JcodeClient::usage_stats` without attaching a session, passing UTC millisecond bounds (inclusive lower, exclusive upper). Replies always include totals and a provider/model breakdown. Session breakdowns are opt-in. The old `jcode usage --requests` cache-miss report remains available.

This ledger covers reported agent provider attempts. It does not infer spend from transcript text or count attempts with no usage report as zero-token calls. Auxiliary provider calls that bypass the agent turn recorder are not included.
