# Crate decoupling

The goal is no module cycles. Rebuild time can guide the order of work, but it does not justify a split that keeps a cycle or adds a second owner for the same behavior.

## Choose a dependency to remove

1. Start with a cycle in the [allowlist](../.deslop-please.allow). Run `deslop-please` without that entry to see the reported dependency path.
2. Trace both directions. Keep the state and its write operations with one owner. Pass a small value or a narrow interface to the caller that needs it.
3. Migrate the callers before deleting the old entry point. Keep compatibility re-exports only when an external caller needs them and they do not recreate the cycle.
4. Rerun the dependency check and the tests for the affected crates. Remove the resolved allowlist entry.

See [base layering](plans/JCODE_BASE_LAYERING.md) and [TUI app layering](plans/TUI_APP_LAYERING.md) for ownership guidelines.

## Compare proposed crate boundaries

Use `python3 scripts/crate_partition_report.py --help` to model a proposed split with `--split`, a dependency removal with `--cut`, or a split into top-level modules with `--singletons`. Add `--json` for dependency edges and their source locations.

The model scans explicit imports and qualified paths. It does not expand macros, resolve names, or evaluate features and test targets separately. Its LOC-weighted rebuild share compares dependency shapes. It does not measure build time. Validate a real split with a build and tests.
