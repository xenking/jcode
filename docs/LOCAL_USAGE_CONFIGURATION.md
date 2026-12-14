# Local usage statistics

Jcode keeps a name-only journal in `$JCODE_HOME/usage/events.jsonl` (normally
`~/.jcode/usage/events.jsonl`). It never sends this journal over the network.
Each row contains the event kind, registered name, UTC timestamp and surface
(`tui`, `desktop_bridge` or `headless`). Arguments, prompts, paths and session
IDs are not stored. Unrecognized slash input handled as a command in the TUI
shares one `<unknown>` bucket. Slash aliases are counted as entered.

Recording defaults to on. To stop recording, add this to `config.toml`:

```toml
[usage_stats]
enabled = false
```

Disabling recording does not erase existing rows. Processes with
`JCODE_TEST_SESSION` enabled never append rows.

```sh
jcode usage-stats
jcode usage-stats --json --since 2026-12-01
```

The report reads only from this machine and works without a daemon. A date is
midnight UTC, and an RFC 3339 timestamp is also accepted. Counts and timestamps
cover the selected interval. Registered slash commands and skills discovered
from the current directory and global skill locations stay in the report with
a count of zero when unused. Entries recorded in the selected interval stay
visible even if the name is no longer installed. Tool rows show observed
invocations. For token costs or account quotas, use `jcode stats` or
`jcode usage` instead.
