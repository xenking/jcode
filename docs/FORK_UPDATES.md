# Fork updates (xenking/jcode)

This fork updates from itself, not from `1jehuang/jcode`.

## Public text and links

Run `python3 scripts/check_english_only.py` to check tracked text and paths, including forbidden home prefixes. Keep exceptions in `scripts/english_only_allow.json` scoped to exact lines and explain why they must remain. Keep language-specific tests, data tables, and unchanged upstream content only where needed. The checker uses a finite dictionary and does not inspect binary media.

Run `python3 scripts/check_markdown_links.py --upstream upstream/master` to check relative links in fork-only docs and skills. Pass paths explicitly to check any other Markdown files.

## Settings

| Config (`~/.jcode/config.toml`) | Env | Default |
|---|---|---|
| `[features] update_repo` | `JCODE_UPDATE_REPO` | `xenking/jcode` |
| `[features] update_branch` | `JCODE_UPDATE_BRANCH` | `master` |
| `[features] update_channel` | `JCODE_UPDATE_CHANNEL` | `stable` |
| (cloud bootstrap script) | `JCODE_CLOUD_RELEASE_REPO` | `1jehuang/jcode` |

`update_repo` drives: the release check (`/releases/latest`, preview list,
dev-build compare), the main-channel commit check, the source-build clone,
and the `jcode self-dev` / selfdev tool clone URL.

## Releases

Pushing a `vMAJOR.MINOR.PATCH` tag runs `.github/workflows/release.yml`, which
builds `jcode-macos-aarch64`, `jcode-linux-x86_64` and `jcode-windows-x86_64`
(unsigned), adds `SHA256SUMS`, and publishes the latest release. Asset names
match upstream, so `scripts/install.sh`, `scripts/install.ps1` and the stable
`jcode update` check work against the fork unchanged. Other platforms have no
asset: `install.sh` builds from source there, `install.ps1` needs `-BuildFromSource`.

Fork tags live next to mirrored upstream tags: pick the next free patch above
both (`git ls-remote --tags origin`). The binary takes its version from the tag
(`JCODE_BUILD_SEMVER`). Linux binaries are built on `ubuntu-22.04` and need
glibc 2.35 or newer.

## Source-build channel

```toml
[features]
update_channel = "main"
```

The main channel polls `GET /repos/xenking/jcode/commits/master`, and when the
commit differs from the running binary it clones/pulls the fork into the
source-build dir and runs `cargo build --release`.

For the daily-driver daemon, use `jcode self-dev --build` from the checkout.

## Cloud-managed hosts

The managed cloud bootstrap downloads published Linux x86_64 tarballs plus
`SHA256SUMS` and still defaults to `1jehuang/jcode`. Set
`JCODE_CLOUD_RELEASE_REPO=xenking/jcode` to use fork releases.

## Upstream sync

The `upstream` remote (1jehuang) is untouched. Sync with
`scripts/xk-upstream-agent.sh`, which runs each fork's published checks before
synchronizing jcode, Desktop, OpenRig and OpenBot. Each run gives the agent and
its scripts a private temporary directory and removes it when the run ends.
On macOS, run `bash scripts/xk-upstream-agent-launchd.sh install` to install
or refresh the 05:10 LaunchAgent without starting a run. The plist leaves
`ProcessType` unset because `Background` throttles child builds.
The launcher and its gate wrapper wait up to 15 minutes for active local
compilers before starting work (`XK_BUMP_BUILD_WAIT`, in seconds). If the wait
expires, they report the blocked gate without changing any test timeout. The
headless brief also requires long gates to run in the background or with a
timeout above the gate, because exit 124 from the agent tool cuts the command,
not the check, and must be continued rather than reported as a failure.
Use `--dry-run` to inspect the gap without pushing or deploying. Use `--no-ship`
to sync and push without any deployment, or `--no-rollout` to skip only the
paired CLI and Desktop rollout. The jcode and Desktop sync script runs the
`scripts/check_fork_removals.py` and `scripts/check_fork_ledger.py` guards before any push, even after a clean merge;
do not `git merge upstream/master` by hand.

See [Upstream endpoints in the CLI fork](FORK_UPSTREAM_ENDPOINTS.md) for the
Cargo source policy, how to resume after a pin bump, and non-Cargo endpoints.
