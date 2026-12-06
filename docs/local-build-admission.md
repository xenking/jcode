# Local build admission

`selfdev build` (`scripts/dev_cargo.sh`), local `justrust` builds, macOS rollout
build preparation, and Desktop's local `package-macos.sh` share a per-user
disk and host budget. They check before Cargo writes artifacts, justrust seeds a slot,
or packaging fetches Sparkle. Rollout also guards creation and checkout of its
build worktrees.

A lease reserves estimated additional bytes. It does not allocate disk blocks
or enforce a quota. Use the same `HOME` for these entry points. The ledger at
`~/.local/state/jcode/build-admission` is independent of `JCODE_HOME`, `TMPDIR`,
and worktree ownership. APFS volumes in one container share a budget. Other
local filesystems are identified by device. Cargo metadata resolves target and
intermediate build directories. Packaging also includes output and Sparkle
staging. The check includes temp and cache storage on other filesystems.

| Local agent workload | Warm claim | Cold claim |
| --- | ---: | ---: |
| `check`, `clippy` | 2 GiB | 3 GiB |
| `test` | 3 GiB | 9 GiB |
| `build --profile selfdev` | 3 GiB | 11 GiB |
| Other development builds | 4 GiB | 16 GiB |
| Release builds | 24 GiB | 24 GiB |

The local agent floor is 12 GiB. The November 25, 2026 guard log went from
39 GiB to 1 GiB; the December 3 log recorded 7 GiB just before applications
reported ENOSPC. A normal active build cycle also moved free space by 9 GiB.
The 12 GiB floor budgets that swing plus 3 GiB for unreserved writers such as
swap and application state. This is a host policy, not a macOS requirement or
a promise to absorb uncontrolled drops like the November incident. In the
measurement window, this Mac had 14 GiB allocated to swap already.

The December 4, 2026 local calibration (December 3 UTC) sampled APFS free space
every 500 ms during Jcode builds in the shared target. The check targeted `jcode-build-support`,
the test compiled `jcode-app-core --lib --no-run`, and the selfdev wrapper built
the `jcode` binary. Fresh profiles inherited the matching Cargo profiles. Warm
samples touched the root source file to exercise a rebuild without changing
the Rust source bytes. Peak APFS drawdown includes other processes. Retained
profile bytes were measured separately with `du`; reflinked sizes are not
exclusive bytes.

| Workload | Empty profile peak (n=1) | First reflink seed peak (n=1) | Warm peak range, p95 |
| --- | ---: | ---: | ---: |
| Small check | 0.064 GiB | 0.003 GiB | 0–0.004 GiB, 0.004 GiB (n=4) |
| App-core test | 5.687 GiB | 1.854 GiB | 0.036–0.875 GiB, 0.875 GiB (n=4) |
| Selfdev build | 7.004 GiB | not slotted | 0.424–1.063 GiB, 1.063 GiB (n=6) |

In the standard selfdev profile, the first build from this worktree replaced
another worktree's binary. It drew 4.79 GiB despite existing artifacts. The
next rebuild in the same worktree drew 1.06 GiB and is included as warm.

The warm test and selfdev claims are about three times their measured p95;
the cold claims round up 1.5 times the single observed cold peaks. The check
claim keeps the existing 2 GiB temp/cache allowance for workloads bigger than
the sampled crate. Warm requires a completed Cargo fingerprint for each
selected target and, for builds and tests, its compiled artifact. A successful
managed run records the matching fingerprints for the Cargo arguments, worktree,
toolchain, manifests and build configuration. Artifacts from independent runs
do not establish that the combined request is warm. The first use after the
update is cold, as are unverified configurations, explicit features, unknown
targets, workspace-wide commands, and tests that would run doctests. For selfdev,
Cargo's exported dep-info must also name the current workspace. justrust falls
back to the shared profile if it cannot seed a warm slot and lacks a compatible
one. A native justrust toolchain selection the helper cannot verify is cold.

Rollout keeps its separate 24 GiB floor, and its original 2 GiB checkout,
16 GiB dev, 24 GiB release and 24 GiB per-architecture packaging claims. Both
paths keep a 2 GiB claim and 1 GiB floor on separate temp/cache filesystems.

Claims from concurrent builds add on the same filesystem. If removing live
claims would make a request fit, admission names the leases once and waits up
to 240 seconds. Local run history gave a p95 of 176 seconds for 92 selfdev builds
and 115 seconds for 686 app-core tests. `JCODE_BUILD_WAIT_SECONDS` overrides the
timeout (0 disables waiting). An actually short filesystem is reclaimed and
probed once, then refused instead of waiting. Refusals name free and required
space, build output and active owners. The ledger lock is not held during the
wait or the sweep.

Across all managed build entry points and worktrees using that ledger, at most
two heavy jobs may run at once. New builds also wait if the one-minute load
average exceeds 20 or available memory falls below 4 GiB. Linux uses
`MemAvailable`; macOS uses free plus speculative pages from `vm_stat`, a
conservative estimate that excludes inactive pages. The same timeout applies
to host checks, without disk reclamation. Checkout-only leases reserve disk
but do not count as heavy jobs.

A file descriptor keeps each lease live across `exec` and through child
processes that inherit it. A nested package build validates and reuses its
parent's lease. A later admission attempt discards closed leases automatically.
Do not remove the ledger, its lock, or active lease files while builds run.

To adjust the estimates for a host, put a JSON object with integer values
at `~/.local/state/jcode/build-admission/policy.json`. Recognized keys are
`floor`, `dev`, `release`, `desktop`, `checkout`, `aux_floor`, `aux`,
`agent_floor`, and the `_warm` and `_cold` claims for `check`, `test`, `selfdev`
and `build`. Disk values and `min_available_memory` are in bytes. Set
`max_load_1m` for the one-minute load threshold and `max_heavy_jobs` for the
positive job limit. A zero load or memory threshold disables that check.
Omitted keys keep their defaults. Create the containing directory
with mode `0700` if it does not already exist. `JCODE_BUILD_MIN_FREE_GIB`
raises the floor for a single invocation, including on separate auxiliary
filesystems.

Direct `justrust` uses `~/.local/libexec/jcode-build-admission.py` when installed
or the path given by `JUSTRUST_BUILD_ADMISSION`. Install it next to the updated
justrust client:

```bash
install -d "$HOME/.local/libexec"
install -m 0755 scripts/build-admission.py "$HOME/.local/libexec/jcode-build-admission.py"
```

The selfdev wrapper passes its own checkout's helper to the justrust proxy.
justrust invokes it only after routing falls through to the local build, and
before preparing a toolchain or seeding a slot. Cargo queries, remote compiles
and artifact downloads, direct stock Cargo, older standalone justrust installs,
and later rollout installation copies do not take a local compile lease.

## Inspect and reclaim build output

```bash
python3 scripts/build-admission.py --inventory
python3 scripts/build-admission.py --reclaim
# Only after reviewing the preview:
python3 scripts/build-admission.py --reclaim --apply
python3 scripts/build-admission.py --dry-run --owner inspect --agent --cargo -- cargo check -p jcode-build-support
```

The inventory lists worktree targets, legacy shared Cargo output, per-checkout
profiles under `$JCODE_HOME/shared-build/checkouts/<sha256>/target`, individual
justrust slots, verify scratch under `/tmp` and `$TMPDIR`, and directories under
`~/.jcode/scratch`. Sizes are allocated bytes and age is time since the newest
file change. Process ownership is a same-user `lsof` snapshot. If `gh` can list
open PRs for the origin, worktree rows also include matching branch PRs.
Copies, hardlinks across rows, APFS clones, and snapshots make these numbers
different from the space actual deletion can free. Use `df` for available space.

The same collector is used by build reservations and rollout preflight. It
stays on the short filesystem and stops when the required free space is reached.
A single collection pass precedes a fresh reservation check, including after
a lease wait expires. It considers only:

- Numeric justrust slots with known metadata, 30 minutes since any write, and
  no active slot lock, Cargo lock, or open files. Slot profiles may share
  storage with other slots or caches and are not capped by admission.
- Recognizable Cargo output in `~/.jcode/wt`, when `HEAD` is in `origin/HEAD`
  or the clean worktree and output have been idle for at least 24 hours.
  Cargo locks, reserved targets, live process references, source markers and
  questionable paths veto removal. The worktree itself is never removed.
- Cargo profiles (directories holding `.cargo-lock`) in per-checkout targets
  under `$JCODE_HOME/shared-build/checkouts`, idle for at least 24 hours, with
  the same vetoes. Only 64-hex namespaces qualify. A target requested by the
  current build is never collected.
- Private, owned verify scratch idle for at least 24 hours. Only recognized
  or explicitly marked directories qualify. For older fixture layouts that
  include a checkout, only disposable runtime output is considered, not the
  checkout. Unknown `/tmp` trees, shared debug output, and general scratch
  evidence are inventory-only.

Preview never runs a collector that can delete data. A build-budget preview
returns 75 on a shortfall. Set `JCODE_BUILD_RECLAIM=''` to disable automatic
reclaim, or set it to the path of an explicitly managed collector. The old
machine-local `rust-disk-gc --guard` is no longer invoked automatically.

Local admission warns on stderr below 80 GiB. On a managed build, the default
`JUSTRUST_DEPCACHE_MAX` is one quarter of the free space on the dependency
cache filesystem, clamped to 1–150 GiB. An explicit cap takes precedence.
The cap guides justrust's own cache pruning; admission does not delete cache
entries or enforce a quota on shared Cargo output.

Run the small offline macOS acceptance test from a Jcode checkout with the
matching Desktop source checkout:

```bash
python3 scripts/test_build_admission.py ../jcode-desktop/scripts/package-macos.sh
```

It compiles only fixture crates, replaces Apple packaging tools with fixture
commands, and kills only its own wrapper. The checked-in Rust rollout adapter
requires a new CLI build before it is active in an already installed CLI.
