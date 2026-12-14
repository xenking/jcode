# Upstream endpoints in the CLI fork

The CLI workspace builds `agentgrep` and `mermaid-rs-renderer` from xenking GitHub
forks. `Cargo.lock` changes their source IDs, not their versions or resolved
commits. No other CLI source for either dependency was found in vendor
manifests, Cargo patches or config, workflows, Nix files, or packaging scripts.

`check_fork_removals.py` rejects upstream Git sources in any tracked Cargo
manifest or lockfile in either fork, not just the root workspace. It checks the
candidate commit, even under `--skip-checks`. If upstream moves a known pin, sync
exits 4 before starting the merge and names both the selector and resolved SHA
when available. Bring that commit into the xenking dependency fork, update the
fork manifest and lockfile in the sync worktree, validate them with
`cargo metadata --locked`, commit, and rerun sync with `--continue`. Same-pin
upstream edits are merged without restoring the upstream dependency source.

## Remaining references

This table distinguishes the regular CLI path from standalone binaries,
opt-in commands, tooling, and host-side processes. It is a static source audit,
not a network capture. The normal updater and installers already default to
`xenking/jcode`. Enabling hosted integrations or overriding settings may still
contact the endpoint explicitly configured by the operator.

| Reference | What it does | Does the fork binary contact it? | Follow-up |
| --- | --- | --- | --- |
| `crates/jcode-base/src/browser.rs`, `browser_update.rs` | Fetches `1jehuang/firefox-agent-bridge` release metadata and bridge assets. The Firefox and Safari IDs containing `1jehuang` identify the existing extensions, not network destinations. | Yes, on browser setup and when bridge update checks are due. | Publish and verify fork-owned bridge assets before switching; keep existing IDs until an extension migration is ready. |
| `crates/jcode-app-core/src/tool/devtools/selfdev/logs.rs` | Reads public release history and comparisons from `api.github.com/repos/1jehuang/jcode`. | Yes, when `selfdev logs` reads public history. | Use the configured fork release source, or skip remote history when the fork does not publish that channel. |
| `crates/jcode-base/src/mcp/oauth.rs` | Sends an upstream `client_uri` as MCP OAuth dynamic registration metadata. | No request to that URL by Jcode. The authorization server receives it and may dereference it. | Change the advertised URI to the fork and update the registration fixture. |
| `src/cli/cloud_managed.rs` | Embedded host-preparation shell script defaults `JCODE_CLOUD_RELEASE_REPO` to `1jehuang/jcode` for Linux runtime downloads. | The spawned remote host script can contact it during unmanaged cloud bootstrap or upgrade. No contact on ordinary local startup. | Configure `JCODE_CLOUD_RELEASE_REPO` for a host with a compatible fork artifact, or make the fork default explicit and fail without a suitable release. Validate the cloud install path before switching. |
| `crates/jcode-build-support/src/linux_prerelease.sh`, `scripts/monitor_selfdev_release.py`, `.github/workflows/selfdev-linux.yml` | Optional self-dev Linux prerelease dispatch checks the upstream master tip, may dispatch upstream `selfdev-snapshot.yml`, and monitors the upstream release. The workflow's upstream-only branch is intentional. | The embedded shell can query upstream only when `jcode.linuxPrerelease=true` and local `master` is eligible. The fork does not ship the snapshot workflow. | Keep the opt-in off on fork checkouts. Scope the hook to the upstream checkout or provide fork snapshot CI before enabling publication. |
| `crates/jcode-serverless/src/gateway/session_usage/stable_release.rs` | The gateway periodically reads upstream latest stable metadata to label usage. | The standalone gateway contacts GitHub. The normal CLI/TUI does not run that poller. | Make the gateway release source configurable if hosting the fork gateway. Validate independently of the CLI change. |
| `crates/jcode-serverless-tui/jcode-{onboarding,serverless}-dashboard.desktop` | Upstream Linux launchers open the dashboard against `runtime.jcode.sh` using upstream-user paths. The dashboard binary otherwise defaults to loopback. | Only when an operator installs and launches those shortcuts or explicitly supplies that gateway. | Use a fork-owned dashboard launcher with a configured gateway and local binary paths if needed. |
| `telemetry-worker/wrangler.toml`, `package.json`, `scripts/run-retention.mjs`, `src/worker.js` | Separate Worker deploy route and operator health tools use `telemetry.jcode.sh`; CORS recognizes `jcode.sh` and `www.jcode.sh`. | No. The fork's CLI telemetry facade is a no-op. | Leave upstream deployment config alone. Do not deploy it for the fork without new owned routes, data bindings, and a separate deployment decision. |
| `scripts/accept_live_local_message.mjs` | Explicit live acceptance fixture requires `api.jcode.sh/v1`. | Not a default. Running this test uses the configured live upstream endpoint with an existing daemon/account. | Keep as an upstream acceptance fixture or parameterize it for an independently provisioned backend. |
| `scripts/install_justrust_ci.sh`, `scripts/install_justrust_hosted_ci.sh`, `scripts/check_signing_helper_macos.sh` | CI downloads JustRust archives and checksums from `1jehuang/justrust`; upstream macOS validation records the original helper provenance. | No. CI/bootstrap tools only. This is still a build-time download, not a Cargo Git dependency. | The `xenking/justrust` repository exists but has no release assets available to these installers. Publish compatible, checksummed artifacts before switching CI and update the signer provenance separately. |
| `scripts/publish_{linux,macos}_release_direct.sh`, `scripts/native_handoff{,_preflight}.py`, `scripts/sign_native_handoff_macos.sh`, `scripts/preview_release.py` | Upstream-specific release staging, provenance and signing checks, and legacy preview publication. | No. Maintainer scripts only. | Keep upstream-gated tools away from fork credentials; use the fork's delivery flow. Do not silently retarget signing or publishing. |
| `scripts/post_discord_release.py`, `scripts/selfdev_release_highlights.py`, `scripts/verify_public_release.py` | Upstream release announcements, comparison links, and release verification. The verifier accepts `--repo`. | No. Maintenance scripts only. | Pass `--repo xenking/jcode` for fork verification. Retarget announcements only alongside a fork release policy. |
| `scripts/stale_server_upgrade_sandbox.sh` | Downloads an intentionally old upstream release for an upgrade reproduction. | No. Manual sandbox only. | Keep the historical input, or switch to an equivalent fork release when available. |
| `sdk/npm/*`, `sdk/typescript/*` | Published `@1jehuang/jcode-sdk` and optional npm native binaries, including example imports. | The Rust CLI does not fetch npm packages. Installing the SDK with its upstream optional binary packages may select an upstream executable. | Treat a fork SDK scope and native artifacts as a separate, coordinated npm migration. |
| `scripts/xk-upstream-{agent,sync}.sh` | Fetch-only upstream repos for source synchronization. | No compiled runtime default. The operator's sync job fetches them intentionally. | Keep. |

`scripts/update_packages.sh` used to download four upstream release archives and
write to the upstream Homebrew tap and AUR package. It now refuses before network
access because there is no configured fork-owned package publication. Generic
release notes, checksum, and badge scripts default to xenking and retain their
explicit repository overrides. Attribution in README and LICENSE, source
comments, changelog links, static badges, docs, and test strings are not binary
network destinations.
