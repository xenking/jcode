# Local build admission

`selfdev build` (`scripts/dev_cargo.sh`), local `justrust` builds, macOS rollout
build preparation, and Desktop's local `package-macos.sh` share a per-user
disk budget. They check before Cargo writes artifacts, justrust seeds a slot,
or packaging fetches Sparkle. Rollout also guards creation and checkout of its
build worktrees.

A lease reserves estimated additional bytes. It does not allocate disk blocks
or enforce a quota. Use the same `HOME` for these entry points. The ledger at
`~/.local/state/jcode/build-admission` is independent of `JCODE_HOME`, `TMPDIR`,
and worktree ownership. APFS volumes in one container share a budget. Other
local filesystems are identified by device. Cargo metadata resolves target and
intermediate build directories. Packaging also includes output and Sparkle
staging. The check includes temp and cache storage on other filesystems.

| Work | Estimated peak additional space | Free space to preserve |
| --- | ---: | ---: |
| Development Cargo | 16 GiB | 24 GiB |
| Release Cargo | 24 GiB | 24 GiB |
| Desktop packaging | 24 GiB per architecture | 24 GiB |
| Rollout worktree checkout | 2 GiB | 24 GiB |
| Separate temp/cache filesystem | 2 GiB | 1 GiB |

These are operating estimates, not enforced quotas. A December 3, 2026 build
cycle moved available space by 9 GiB in 15 minutes. The 16 GiB development
claim leaves margin for that observation. Three concurrent development builds
need 72 GiB free at admission. On a shared pool
the largest claim for one build covers that build's combined output. Claims
from separate builds are added. The calculation conservatively includes the
full claims of builds that have already written files. A normal capacity
refusal returns exit code 75 and reports the requesting owner, paths, free
space, required floor and competing leases. It does not wait for a build to
finish or kill a process. Only the short ledger transaction waits up to two
seconds. A missing storage probe or invalid ledger also refuses the build.

A file descriptor keeps each lease live across `exec` and through child
processes that inherit it. A nested package build validates and reuses its
parent's lease. A later admission attempt discards closed leases automatically.
Do not remove the ledger, its lock, or active lease files while builds run.

To adjust the estimates for a host, put a JSON object with integer byte values
at `~/.local/state/jcode/build-admission/policy.json`. Recognized keys are
`floor`, `dev`, `release`, `desktop`, `checkout`, `aux_floor` and `aux`; omitted
keys keep their defaults. Create the containing directory with mode `0700` if
it does not already exist. `JCODE_BUILD_MIN_FREE_GIB` raises the floor for a
single invocation, including on separate auxiliary filesystems.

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

On a shortfall, admission examines only numeric managed justrust slots under
the requested build directories on the short filesystem. It requires valid
slot metadata, the native slot lock, unlocked Cargo profiles, no open files,
and at least 30 minutes since any write in the slot. It leaves other output,
source and worktrees alone. A busy slot stays even if the build is refused.
The login `justrust-gc` sets cache-policy variables. The standalone
`rust-disk-gc --guard` is not used: its `slots --clean` does not enforce this
idle floor and its broader sweeps do not all hold the build's locks.

To preview the requested budget and eligible slots without deleting or
starting a build:

```bash
python3 scripts/build-admission.py --dry-run --owner inspect --path /path/to/target
```

The preview returns 75 on a shortfall. Reclaim sizes are allocated bytes before
reflink sharing, not promised savings. Admission retries once using actual
free space. `JCODE_BUILD_RECLAIM=''` disables reclamation, and an explicit
`JCODE_BUILD_RECLAIM=/path/to/collector` opts into a separately managed collector.

Run the small offline macOS acceptance test from a Jcode checkout with the
matching Desktop source checkout:

```bash
python3 scripts/test_build_admission.py ../jcode-desktop/scripts/package-macos.sh
```

It compiles only fixture crates, replaces Apple packaging tools with fixture
commands, and kills only its own wrapper. The checked-in Rust rollout adapter
requires a new CLI build before it is active in an already installed CLI.
