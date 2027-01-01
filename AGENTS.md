# jcode (xenking fork)

- Verify: `DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer justrust test -p <crate>`.
- Before pushing: `python3 scripts/check_fork_removals.py jcode . HEAD && python3 scripts/check_fork_ledger.py && python3 scripts/check_agent_prose_invariants.py`.
- Parallel agents use `git worktree` under `~/.jcode/wt/<name>-<repo>`; never push to `upstream`.
- Keep local secret files `0600`. Use `/selfdev` for rollout; hosted changes use rolling updates.
