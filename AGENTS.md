# jcode (xenking fork)

- Jcode Desktop lives in sibling `../jcode-desktop`; deliver desktop features through SDK/harness API rather than TUI unless explicitly asked.
- Verify with `justrust check`, `justrust test`, and `justrust clippy` on affected crates (on macOS set `DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer`).
- Parallel agents use separate `git worktree`s under `~/.jcode/wt/<name>-<repo>` off origin; keep Cargo artifacts isolated per checkout (`python3 scripts/check_worktree_targets.py --check`).
- Before pushing: run `python3 scripts/check_fork_removals.py jcode . HEAD`, `python3 scripts/check_fork_ledger.py`, `python3 scripts/check_agent_prose_invariants.py`, and `deslop-please --allow .deslop-please.allow`.
- `.githooks/pre-push` requires a runtime verification receipt to push runtime code to `master` (or Desktop `main`). Use `/selfdev` for fork rollout.
- Hosted changes must be deployed via rolling update with health check before draining the old generation; never interrupt in-flight turns.
- Provider model catalogs must discover new IDs dynamically (cached prefetch + explicit refresh bypassing fresh caches + last-good fallback on failure).
- Synthetic prompts/benchmarks require dedicated `JCODE_HOME`, `JCODE_TEST_SESSION=1`, private `--socket`, and shared private `TMPDIR`.
- Local secret files stay mode `0600`; never print or commit their values.
- Use user's configured Git identity (never fabricate an agent identity); never push to `upstream`.
- No narrative comments, banners, or commented-out code; keep license, SAFETY, tool directives, public API docs, and external-constraint links.
- Keep `AGENTS.md` under 3600 bytes (enforced by `scripts/check_agent_prose_invariants.py`).
