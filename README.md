# jcode (xenking fork)

Personal fork of [jcode](https://github.com/1jehuang/jcode), a Rust coding
agent with a TUI, a daemon and agent swarms. It follows upstream and keeps
only what I use.

## What this fork changes

- **Codemode**: one JS/TS program drives many tool calls. See `docs/CODEMODE.md`.
- **Native `ask`**: owner decisions as cards, not chat questions.
- **MCP**: protocol version header and the stateless 2026-07-28 transport.
- **Dictation**: Soniox realtime backend.
- **Privacy**: no telemetry delivery.
- **Updates**: self-update and `jcode rollout` install from this fork.

Full list: `docs/FORK_LEDGER.md`.

## Install

    curl -fsSL https://raw.githubusercontent.com/xenking/jcode/master/scripts/install.sh | bash

Desktop app: [xenking/jcode-desktop](https://github.com/xenking/jcode-desktop).

## License

MIT. Copyright (c) 2025 Jeremy Huang. Fork changes copyright (c) xenking.
