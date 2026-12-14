# Development reference

## Contract checks

Run the checks for the contracts your change affects before publishing.

| Contract | Enforcement |
| --- | --- |
| Swarm registry locks follow the canonical order and never span unrelated awaits | `python3 scripts/check_lock_order.py` (zero-violation budget) |
| Test helpers isolate persistent homes and machine hooks together, never in production builds | `python3 scripts/check_test_isolation.py` (Cargo feature graph) |
| Header, status and info-widget measurements use display cells and shared truncation | `python3 scripts/check_tui_chrome.py` (zero scalar-width budget) |
| Quota bar glyphs have one owner, distinct from task-progress glyphs | `python3 scripts/check_usage_bar_owner.py` (no copied builders) |
| Every runtime slot and compatible endpoint participates in cached and forced catalog refresh | `python3 scripts/check_catalog_fanout.py` (derived slot census and shared consumer) |
| An idle Desktop-like client stays within daemon connection, state rewrite, log, and CPU budgets | `python3 scripts/check_idle_load.py <built-jcode>` (isolated 60-second runtime check, also run in Linux CI) |
| Tracked files and file names describe features in general terms and never name private harnesses or repos | `python3 scripts/check_private_refs.py` (zero-hit budget, allowlist only for serde aliases) |

## Install paths

- `~/.local/bin/jcode` is the launcher symlink used from `PATH`. Put `~/.local/bin` **before** `~/.cargo/bin`.
- `~/.jcode/builds/current/jcode` is the active local/source-build channel. Self-dev builds and `scripts/install_release.sh` point the launcher here.
- `~/.jcode/builds/stable/jcode` is the stable release channel. `scripts/install.sh` installs it and points the launcher here.
- `~/.jcode/builds/versions/<version>/jcode` stores immutable binaries.
- `~/.jcode/builds/canary/jcode` serves canary/testing flows, not the primary self-dev install path.
- On Windows, the launcher is `%LOCALAPPDATA%\jcode\bin\jcode.exe`, the stable binary is `%LOCALAPPDATA%\jcode\builds\stable\jcode.exe`, and immutable binaries live at `%LOCALAPPDATA%\jcode\builds\versions\<version>\jcode.exe`. `scripts/install.ps1` installs the stable channel.

## Isolated runtime verification

A build alone does not prove behavior. `jcode run` and interactive sessions use the long-lived daemon at `~/.jcode/builds/shared-server/jcode`, a symlink into `~/.jcode/builds/versions/<version>/`. Tests against the shared daemon measure the old code until it is restarted with the new target (for example, via `jcode self-dev --build` when allowed). Use the fork's `/selfdev` rollout workflow for installing verified fork changes, not a shared-daemon reload as a substitute for verification.

Test with the built binary on a unique socket without disturbing the shared daemon or the caller's session. For synthetic prompts and streaming/CPU/power benchmarks, use a dedicated `JCODE_HOME` and `JCODE_TEST_SESSION=1` for both server and clients. A private socket alone does not isolate session history. On Unix also give both the same private `TMPDIR`, because background task status and output go to `$TMPDIR/jcode-bg-tasks`, not `JCODE_HOME`.

```bash
cargo build --profile selfdev
(
  root=$(mktemp -d) || exit 1
  export JCODE_HOME="$root/home" TMPDIR="$root/tmp" JCODE_TEST_SESSION=1
  mkdir -m 700 "$JCODE_HOME" "$TMPDIR" || exit 1
  printf 'Isolated run directory: %s\n' "$root"
  ./target/selfdev/jcode run --no-update --socket "$root/server.sock" '<prompt>'
)
```

Remove the printed directory only after the isolated daemon and its background tasks have stopped and you no longer need their output.

- `crate::logging::info` writes to a log file, not stderr, so it does not appear under `--trace`. Use `eprintln!` for throwaway diagnostics and remove them before committing.
- Confirm which binary you are inspecting. Resolve `builds/shared-server/jcode` with `readlink -f` before inspecting it with `strings`.

## Self-dev build fallback and UI verification

If a coordinated build is unavailable, use `scripts/dev_cargo.sh build --profile selfdev -p jcode --bin jcode` or the same arguments with `cargo build`. Prefer a configured remote build path when appropriate. Avoid release-LTO or signoff builds unless required. Use `selfdev reload` after the fallback build only when authorized and consistent with the project's rollout workflow.

For UI changes, capture a baseline with `selfdev screenshot`, then use `selfdev before-after`. Crop tightly or use synthetic state. Inspect the PNG with `read` for quality and privacy. Use `attach_to_discord: true` to save public before/after images to `changelog/discord/selfdev-<slug>.png` for the next prerelease. Use `debug_socket` for interactive testing.
