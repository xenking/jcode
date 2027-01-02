//! The real machine behind `jcode rollout`: git, cargo, the package script,
//! `~/.jcode/builds`, the daemon socket and `/Applications/Jcode.app`.

use super::rollout::{Deployed, Host, Layout, Pair, Repo, Shaders, version_label_of};
use super::rollout_owner::{Admission, Lease, Request};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

mod disk;
mod operator;
mod reviewed;
mod toolchain;

const TARGET: &str = "aarch64-apple-darwin";
/// Variable `scripts/package-macos.sh` reads for extra Desktop cargo features.
const DESKTOP_FEATURES_ENV: &str = "DESKTOP_CARGO_FEATURES";

/// Prepare a selected pair, submit its durable intent, or inspect its journal.
pub(crate) fn run_cli(args: super::args::RolloutArgs) -> Result<()> {
    if args.cancel {
        return operator::cancel_rollout();
    }
    if args.status {
        println!(
            "{}",
            serde_json::to_string_pretty(&operator::rollout_status()?)?
        );
        return Ok(());
    }
    if args.check_update {
        return tokio::task::block_in_place(|| MacHost::new()?.preview());
    }
    if args.apply_reviewed
        && ![&args.jcode_ref, &args.desktop_ref]
            .into_iter()
            .all(|sha| reviewed::full_sha(sha))
    {
        anyhow::bail!("reviewed rollout requires two full commit SHAs");
    }
    let options = super::rollout::RolloutOptions {
        dry_run: args.dry_run,
        prepare_only: args.prepare_only,
        reviewed: args.apply_reviewed,
        now: args.now,
        drain_timeout: Duration::from_secs(args.drain_timeout),
        jcode_ref: args.jcode_ref,
        desktop_ref: args.desktop_ref,
        desktop: !args.no_desktop,
        skip_acceptance_smoke: args.skip_acceptance_smoke,
    };
    let mut host = MacHost::new()?;
    tokio::task::block_in_place(|| {
        if options.dry_run {
            host.ensure_rollout_daemon()?;
        } else {
            host.terminal_at_start = crate::server::rollout::read_journal()?
                .filter(|journal| journal.phase.terminal())
                .map(|journal| journal.id);
        }
        if options.reviewed {
            let super::rollout::Outcome::Submitted(id) =
                super::rollout::run(&mut host, &options, &mut std::io::stderr())?
            else {
                bail!("reviewed update did not submit a new rollout");
            };
            println!("{}", serde_json::json!({"id": id}));
        } else {
            super::rollout::run(&mut host, &options, &mut std::io::stdout())?;
        }
        Ok::<_, anyhow::Error>(())
    })?;
    Ok(())
}

fn require_transport_aware_daemon(reply: Result<serde_json::Value>) -> Result<()> {
    if matches!(reply, Ok(serde_json::Value::Bool(true))) {
        return Ok(());
    }
    bail!(
        "the running daemon cannot protect active provider connections during rollout; use --prepare-only to build without restarting it, then migrate at a planned cold start"
    )
}

#[cfg(test)]
#[test]
fn a_legacy_or_unreachable_daemon_never_authorizes_cache_safe_cutover() {
    for reply in [
        Ok(serde_json::Value::Null),
        Ok(false.into()),
        Err(anyhow::anyhow!("offline")),
    ] {
        assert!(require_transport_aware_daemon(reply).is_err());
    }
    assert!(require_transport_aware_daemon(Ok(true.into())).is_ok());
}

fn control_socket(socket: &Path) -> Result<PathBuf> {
    let filename = socket
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid daemon socket")?;
    Ok(socket.with_file_name(filename.replace(".sock", "-debug.sock")))
}

pub struct MacHost {
    layout: Layout,
    developer_dir: PathBuf,
    jcode_home: PathBuf,
    /// The initiating session, used for durable reload recovery attribution.
    own_session: Option<String>,
    daemon_socket: PathBuf,
    terminal_at_start: Option<String>,
    preparation: Option<Lease>,
}

impl MacHost {
    pub fn new() -> Result<Self> {
        let home = jcode_env::home_dir().context("no home directory")?;
        let jcode_home = std::path::absolute(crate::storage::jcode_dir()?)?;
        let projects = jcode_env::var_os("JCODE_ROLLOUT_PROJECTS")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("Projects/github.com/xenking"));
        let worktrees = jcode_home.join("wt/rollout");
        let jcode_worktree = worktrees.join("jcode");
        let desktop_worktree = worktrees.join("jcode-desktop");
        let (cli_target_dir, desktop_target_dir) = match jcode_env::var_os("CARGO_TARGET_DIR") {
            Some(path) if !path.is_empty() => {
                let path = std::path::absolute(path)?;
                (path.clone(), path)
            }
            _ => (
                disk::checkout_target_dir(&jcode_home, &jcode_worktree)?,
                disk::checkout_target_dir(&jcode_home, &desktop_worktree)?,
            ),
        };
        let toolchain = toolchain::Toolchain::detect();
        let runtime_dir = rollout_runtime_dir()?;
        let daemon_socket = jcode_env::var_os("JCODE_SOCKET")
            .map(PathBuf::from)
            .unwrap_or_else(|| runtime_dir.join("jcode.sock"));
        Ok(Self {
            layout: Layout {
                shaders: toolchain.shaders,
                jcode_repo: projects.join("jcode"),
                desktop_repo: projects.join("jcode-desktop"),
                jcode_worktree,
                dist_dir: desktop_worktree.join("dist/macos"),
                desktop_worktree,
                cli_target_dir,
                desktop_target_dir,
                app: crate::server::rollout::app_path(),
                builds: crate::build::builds_dir()?,
                acceptance_dir: jcode_home.join("rollout-acceptance"),
            },
            developer_dir: toolchain.developer_dir,
            jcode_home,
            own_session: jcode_env::var_os("JCODE_SESSION_ID")
                .map(|value| {
                    value
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("JCODE_SESSION_ID is not UTF-8"))
                })
                .transpose()?,
            daemon_socket,
            terminal_at_start: None,
            preparation: None,
        })
    }

    fn repo(&self, repo: Repo) -> &Path {
        match repo {
            Repo::Jcode => &self.layout.jcode_repo,
            Repo::Desktop => &self.layout.desktop_repo,
        }
    }

    fn worktree(&self, repo: Repo) -> &Path {
        match repo {
            Repo::Jcode => &self.layout.jcode_worktree,
            Repo::Desktop => &self.layout.desktop_worktree,
        }
    }

    fn built_binary(&self) -> PathBuf {
        self.layout
            .cli_target_dir
            .join(TARGET)
            .join("release")
            .join("jcode")
    }

    /// Detached checkout of `sha` in the rollout worktree, created on demand.
    /// Only an unstaged, generated Cargo.lock change may be discarded.
    fn checkout(&self, repo: Repo, sha: &str) -> Result<()> {
        let worktree = self.worktree(repo);
        if !worktree.exists() {
            self.run_admitted(
                self.checkout_command(repo, self.repo(repo))
                    .args(["worktree", "add", "--detach"])
                    .arg(worktree)
                    .arg(sha),
            )?;
            return Ok(());
        }
        let dirty =
            output(git(worktree).args(["status", "--porcelain", "-z", "--untracked-files=all"]))?;
        if dirty == " M Cargo.lock\0" {
            self.run_admitted(self.checkout_command(repo, worktree).args([
                "checkout",
                "--",
                "Cargo.lock",
            ]))?;
        } else if !dirty.is_empty() {
            bail!(
                "{} has uncommitted changes; refusing to build it",
                worktree.display()
            );
        }
        self.run_admitted(
            self.checkout_command(repo, worktree)
                .args(["checkout", "--detach", "--quiet", sha]),
        )
    }

    fn checkout_command(&self, repo: Repo, dir: &Path) -> Command {
        let mut command = disk::admit("rollout-checkout", "checkout");
        command
            .arg("--path")
            .arg(self.worktree(repo))
            .arg("--path")
            .arg(self.repo(repo))
            .args(["--", "git", "-C"])
            .arg(dir);
        command
    }

    fn run_admitted(&self, command: &mut Command) -> Result<()> {
        if let Some(preparation) = &self.preparation {
            preparation.inherit(command);
        }
        // stdout carries the `--apply-reviewed` JSON receipt, so build output goes to stderr.
        let status = command
            .stdin(Stdio::null())
            .stdout(std::io::stderr())
            .status()
            .context("could not start rollout build admission (requires python3)")?;
        if !status.success() {
            bail!("rollout build admission or its child exited with {status}");
        }
        Ok(())
    }

    fn commit(&self, repo: Repo, revision: &str) -> Result<String> {
        let dir = self.repo(repo);
        let sha = output(git(dir).args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{revision}^{{commit}}"),
        ]))
        .with_context(|| format!("cannot resolve {revision} in {}", dir.display()))?;
        Ok(sha.trim().to_string())
    }

    fn is_ancestor(&self, repo: Repo, ancestor: &str, descendant: &str) -> bool {
        ancestor == descendant
            || git(self.repo(repo))
                .args(["merge-base", "--is-ancestor", ancestor, descendant])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
    }

    fn matches_commit(&self, repo: Repo, reported: &str, expected: &str) -> bool {
        reported.len() >= 7
            && reported.bytes().all(|byte| byte.is_ascii_hexdigit())
            && expected.starts_with(reported)
            && self
                .commit(repo, reported)
                .is_ok_and(|actual| actual == expected)
    }

    fn cli_build_command(&self, pair: &Pair) -> Command {
        let mut command = disk::admit("rollout-cli", "release");
        command
            .args(["--cargo", "--", "cargo"])
            .current_dir(&self.layout.jcode_worktree)
            .env("CARGO_TARGET_DIR", &self.layout.cli_target_dir)
            .env("DEVELOPER_DIR", &self.developer_dir);
        // build-meta watches this input. Pinning it also refreshes git date,
        // tag and changelog when the detached checkout advances.
        command.env("JCODE_BUILD_GIT_HASH", &pair.cli).args([
            "build",
            "--release",
            "--target",
            TARGET,
            "--bin",
            "jcode",
        ]);
        command
    }

    /// The Desktop package script for the checked out pair. Without a Metal
    /// toolchain it builds with runtime shaders, which a script older than
    /// that option would silently ignore and then fail on `metal`.
    fn desktop_package_command(&self, pair: &Pair) -> Result<Command> {
        let worktree = &self.layout.desktop_worktree;
        let script = worktree.join("scripts/package-macos.sh");
        let features = match self.layout.shaders {
            Shaders::Precompiled => None,
            Shaders::Runtime => {
                let supported = std::fs::read_to_string(&script)
                    .is_ok_and(|text| text.contains(DESKTOP_FEATURES_ENV));
                if !supported {
                    bail!(
                        "this Mac has no Metal toolchain and {} cannot build Desktop with runtime shaders; roll out a newer Desktop commit or install Xcode",
                        script.display()
                    );
                }
                Some(Shaders::RUNTIME_FEATURE)
            }
        };
        let mut command = disk::admit("rollout-desktop", "desktop");
        command
            .arg("--path")
            .arg(&self.layout.dist_dir)
            .arg("--path")
            .arg(
                jcode_env::var_os("SPARKLE_ROOT")
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.layout.dist_dir.join("sparkle")),
            )
            .arg("--workspace")
            .arg(worktree.join("Cargo.toml"))
            .arg("--workspace")
            .arg(self.layout.jcode_worktree.join("Cargo.toml"))
            .arg("--")
            .arg(&script)
            .current_dir(worktree)
            .env("JCODE_BUILD_ADMISSION_PYTHON", disk::ADMISSION)
            .env("JCODE_REPO", &self.layout.jcode_worktree)
            .env("OUT_DIR", &self.layout.dist_dir)
            .env("PACKAGE_TARGETS", TARGET)
            .env("CARGO_TARGET_DIR", &self.layout.desktop_target_dir)
            .env("DEVELOPER_DIR", &self.developer_dir)
            // Same pin as the CLI build: without it build-meta reuses a cached build-script result that still
            // carries the previous commit's hash, and the packaged binary reports it (upstream 1jehuang/jcode#2343).
            .env("JCODE_BUILD_GIT_HASH", &pair.cli);
        match features {
            Some(features) => command.env(DESKTOP_FEATURES_ENV, features),
            // The plan promised precompiled shaders. A stray variable must not change that.
            None => command.env_remove(DESKTOP_FEATURES_ENV),
        };
        Ok(command)
    }

    fn control_socket(&self) -> Result<PathBuf> {
        control_socket(&self.daemon_socket)
    }

    fn daemon(&self) -> Option<(u32, Option<String>)> {
        let identity = daemon_identity(&self.daemon_socket)?;
        let label = Some(identity.git_hash.chars().take(9).collect());
        Some((identity.pid, label))
    }

    fn bootstrap_help(&self) -> String {
        let quote =
            |path: &Path| format!("'{}'", path.display().to_string().replace('\'', "'\\''"));
        let binary = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("jcode"));
        let script = self.jcode_home.join("rollout/bootstrap-legacy-rollout.py");
        format!(
            "daemon does not support the durable rollout protocol; no rollout mutations were made. \
             A legacy daemon needs one manual bootstrap from a separate terminal, after active turns finish.\n\
             1. git -C {} fetch origin\n\
             2. mkdir -p {}\n\
             3. git -C {} show {}:scripts/bootstrap-legacy-rollout.py > {}\n\
             4. python3 {} --binary {} # review only\n\
             5. python3 {} --binary {} --apply\n\
             The helper stages the immutable binary, atomically selects current/shared-server, \
             asks the legacy CLI to reload, verifies the new serving hash and peer PID, then asks \
             the new daemon to swap Desktop with its retained backup. It never runs automatically.\n\
             See docs/rollout-daemon-transaction.md#legacy-bootstrap",
            quote(&self.layout.jcode_repo),
            quote(script.parent().unwrap_or(&self.jcode_home)),
            quote(&self.layout.jcode_repo),
            jcode_build_meta::git_hash(),
            quote(&script),
            quote(&script),
            quote(&binary),
            quote(&script),
            quote(&binary),
        )
    }

    fn ensure_rollout_daemon(&self) -> Result<()> {
        daemon_control(&self.control_socket()?, "server:rollout_status")
            .with_context(|| self.bootstrap_help())?;
        Ok(())
    }
}

impl Host for MacHost {
    fn layout(&self) -> &Layout {
        &self.layout
    }

    fn arch(&self) -> String {
        output(Command::new("uname").arg("-m"))
            .map(|arch| arch.trim().to_string())
            .unwrap_or_else(|error| {
                crate::logging::warn(&format!("Cannot detect rollout architecture: {error:#}"));
                "unknown".into()
            })
    }

    fn free_gb(&self) -> Result<u64> {
        let target = self
            .layout
            .cli_target_dir
            .ancestors()
            .find(|path| path.exists());
        let home_free = disk::free_gib(&self.jcode_home)?;
        Ok(match target {
            Some(target) if target != self.jcode_home => home_free.min(disk::free_gib(target)?),
            _ => home_free,
        })
    }

    fn reclaim_disk(&mut self, minimum_gib: u64) -> Result<()> {
        disk::reclaim(minimum_gib, &self.jcode_home, &self.layout.cli_target_dir)
    }

    fn resolve(&mut self, repo: Repo, refname: &str, fetch: bool) -> Result<String> {
        if matches!(refname.len(), 40 | 64)
            && refname.bytes().all(|byte| byte.is_ascii_hexdigit())
            && let Ok(sha) = self.commit(repo, refname)
        {
            return Ok(sha);
        }
        let dir = self.repo(repo).to_path_buf();
        if fetch {
            run(git(&dir).args(["fetch", "--quiet", "origin"]))?;
        }
        self.commit(repo, refname)
    }

    fn admit(
        &mut self,
        pair: &Pair,
        options: &super::rollout::RolloutOptions,
    ) -> Result<Option<String>> {
        let request = Request {
            pair,
            include_desktop: options.desktop,
            session: self.own_session.as_deref(),
            app: &self.layout.app,
            socket: &self.daemon_socket,
            terminal_at_start: self.terminal_at_start.as_deref(),
            timeout: options.drain_timeout,
        };
        match request.admit(
            |repo, from, to| self.is_ancestor(repo, from, to),
            |owner, message| {
                if let (Some(from), Some(to)) =
                    (self.own_session.as_deref(), owner.session.as_deref())
                    && from != to
                    && owner.socket == self.daemon_socket
                    && let Err(error) = notify_session(&self.daemon_socket, from, to, message)
                {
                    eprintln!("Could not notify rollout owner {to}: {error:#}");
                }
            },
        )? {
            Admission::Join(_) if options.reviewed => {
                bail!(
                    "another rollout owns the installation; check for updates again when it finishes"
                );
            }
            Admission::Join(id) => Ok(Some(id)),
            Admission::Prepare(lease) => {
                self.ensure_rollout_daemon()?;
                if daemon_control(&self.control_socket()?, "server:rollout_preparation_v1")
                    .context("daemon lacks rollout preparation ownership; update it before running rollout")? != true
                {
                    bail!("daemon lacks rollout preparation ownership; update it before running rollout");
                }
                if !options.prepare_only {
                    require_transport_aware_daemon(daemon_control(
                        &self.control_socket()?,
                        "server:rollout_preserves_hot_transport_v1",
                    ))?;
                }
                if options.reviewed {
                    if self.own_session.is_some() {
                        bail!("a reviewed rollout must start outside an agent turn");
                    }
                    let capability = if options.now {
                        "server:rollout_reviewed_now_v1"
                    } else {
                        "server:rollout_reviewed_v1"
                    };
                    if daemon_control(&self.control_socket()?, capability)
                        .context("the running daemon does not support reviewed updates")?
                        != true
                    {
                        bail!("the running daemon does not support reviewed updates");
                    }
                    self.require_reviewed_update(pair)?;
                }
                if let Err(error) = crate::server::rollout::sweep_before_rollout(&self.layout.app) {
                    eprintln!("Could not prune stale rollout bundles: {error:#}");
                }
                self.preparation = Some(lease);
                Ok(None)
            }
        }
    }

    fn commits_between(&self, repo: Repo, from: &str, to: &str) -> Option<usize> {
        // Informational only: unknown history is displayed as unknown, never
        // treated as a zero-commit rollout or as proof of deployment identity.
        output(git(self.repo(repo)).args(["rev-list", "--count", &format!("{from}..{to}")]))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn release_preparation(&mut self) {
        self.preparation = None;
    }

    fn deployed(&self) -> Deployed {
        let daemon = self.daemon();
        let desktop = output(
            Command::new(self.layout.app.join("Contents/MacOS/jcode-desktop")).arg("--version"),
        )
        .ok()
        .and_then(|text| super::rollout::parse_desktop_version(&text));
        let desktop_cli = output(
            Command::new(self.layout.app.join("Contents/MacOS/jcode")).args(["version", "--json"]),
        )
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|json| json["git_hash"].as_str().map(str::to_string));
        let channel_label = |channel: &str| {
            let binary = std::fs::canonicalize(
                self.layout
                    .builds
                    .join(channel)
                    .join(crate::build::binary_name()),
            )
            .ok()?;
            let builds = std::fs::canonicalize(&self.layout.builds).ok()?;
            version_label_of(&binary, &builds)
        };
        Deployed {
            cli_current: channel_label("current"),
            cli_shared: channel_label("shared-server"),
            daemon_label: daemon.as_ref().and_then(|(_, label)| label.clone()),
            daemon_pid: daemon.map(|(pid, _)| pid),
            desktop_version: desktop.as_ref().map(|(version, _)| version.clone()),
            desktop_sha: desktop.map(|(_, sha)| sha),
            desktop_cli,
        }
    }

    fn busy_sessions(&self) -> Result<Vec<String>> {
        let snapshot = daemon_control(&self.control_socket()?, "server:turn_activity")
            .with_context(|| self.bootstrap_help())?;
        serde_json::from_value(snapshot["drain_sessions"].clone())
            .context("daemon did not expose canonical turn activity")
    }

    fn workers(&self) -> Result<Vec<(String, String)>> {
        live_workers(&self.daemon_socket, self.own_session.as_deref())
    }

    fn built_cli(&self, pair: &Pair) -> Option<PathBuf> {
        let binary = self.built_binary();
        let json = output(Command::new(&binary).args(["version", "--json"])).ok()?;
        let hash = serde_json::from_str::<serde_json::Value>(&json).ok()?["git_hash"]
            .as_str()?
            .to_string();
        self.matches_commit(Repo::Jcode, &hash, &pair.cli)
            .then_some(binary)
    }

    fn build_cli(&mut self, pair: &Pair) -> Result<PathBuf> {
        self.checkout(Repo::Jcode, &pair.cli)?;
        self.run_admitted(&mut self.cli_build_command(pair))?;
        self.built_cli(pair).with_context(|| {
            format!(
                "{} does not report {}",
                self.built_binary().display(),
                pair.label()
            )
        })
    }

    fn packaged_app(&self, pair: &Pair) -> Option<PathBuf> {
        // Incomplete/malformed package caches require packaging again, never
        // authorization to deploy an unverified bundle.
        let app = self.layout.dist_dir.join("Jcode.app");
        let desktop =
            output(Command::new(app.join("Contents/MacOS/jcode-desktop")).arg("--version"))
                .ok()
                .and_then(|text| super::rollout::parse_desktop_version(&text))?;
        let cli =
            output(Command::new(app.join("Contents/MacOS/jcode")).args(["version", "--json"]))
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())?["git_hash"]
                .as_str()?
                .to_string();
        (self.matches_commit(Repo::Desktop, &desktop.1, &pair.desktop)
            && self.matches_commit(Repo::Jcode, &cli, &pair.cli))
        .then_some(app)
    }

    fn package_desktop(&mut self, pair: &Pair) -> Result<PathBuf> {
        self.checkout(Repo::Jcode, &pair.cli)?;
        self.checkout(Repo::Desktop, &pair.desktop)?;
        let worktree = self.layout.desktop_worktree.clone();
        let mut command = self.desktop_package_command(pair)?;
        let packaged = self.run_admitted(&mut command);
        // Cargo may rewrite the tracked lockfile even when packaging fails.
        // Restore only an unstaged lockfile change, never other modifications.
        let status =
            output(git(&worktree).args(["status", "--porcelain", "-z", "--", "Cargo.lock"]))?;
        if status == " M Cargo.lock\0" {
            self.run_admitted(self.checkout_command(Repo::Desktop, &worktree).args([
                "checkout",
                "--",
                "Cargo.lock",
            ]))?;
        } else if !status.is_empty() {
            bail!(
                "{} has unexpected Cargo.lock changes after packaging",
                worktree.display()
            );
        }
        packaged?;
        self.packaged_app(pair).with_context(|| {
            format!(
                "{} is not desktop {} + jcode {} after packaging",
                self.layout.dist_dir.join("Jcode.app").display(),
                pair.desktop_short(),
                pair.label()
            )
        })
    }

    fn submit(
        &mut self,
        pair: &Pair,
        binary: &Path,
        bundle: Option<&Path>,
        options: &super::rollout::RolloutOptions,
    ) -> Result<String> {
        let preparation = self
            .preparation
            .as_ref()
            .context("rollout has no preparation lease")?;
        if self.built_cli(pair).as_deref() != Some(binary)
            || (options.desktop && self.packaged_app(pair).as_deref() != bundle)
            || options.desktop != bundle.is_some()
        {
            bail!(
                "refusing to stage: artifacts do not match pinned CLI {} and Desktop {}",
                pair.cli,
                pair.desktop
            );
        }
        let intent = crate::server::rollout::Intent {
            cli: pair.label().to_string(),
            cli_sha: Some(pair.cli.clone()),
            preparation_id: Some(preparation.id.clone()),
            desktop: pair.desktop.clone(),
            binary: binary.to_path_buf(),
            bundle: bundle.map(Path::to_path_buf),
            app: self.layout.app.clone(),
            now: options.now,
            reviewed: options.reviewed,
            drain_timeout_secs: options.drain_timeout.as_secs(),
            triggering_session: self.own_session.clone(),
        };
        let socket = self.control_socket()?;
        for attempt in 0..5 {
            match submit_intent(&socket, &intent) {
                Err(error)
                    if attempt < 4
                        && error
                            .to_string()
                            .contains("another rollout admission is active") =>
                {
                    std::thread::sleep(Duration::from_millis(35));
                }
                result => return result,
            }
        }
        unreachable!()
    }
}

#[cfg(unix)]
fn submit_intent(socket: &Path, intent: &crate::server::rollout::Intent) -> Result<String> {
    let command = format!("server:rollout_submit:{}", serde_json::to_string(intent)?);
    let journal: crate::server::rollout::Journal =
        serde_json::from_value(daemon_control(socket, &command)?)?;
    Ok(journal.id)
}

#[cfg(unix)]
fn daemon_control(socket: &Path, command: &str) -> Result<serde_json::Value> {
    use std::io::{BufRead, BufReader, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(socket).with_context(|| {
        format!(
            "daemon-owned rollout requires a running compatible daemon at {}",
            socket.display()
        )
    })?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    writeln!(
        stream,
        "{}",
        serde_json::json!({"type": "debug_command", "id": 1, "command": command})
    )?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let event: serde_json::Value = serde_json::from_str(&line)?;
    if event["type"] != "debug_response" || event["ok"] != true {
        bail!(
            "rollout intent rejected: {}",
            event["output"]
                .as_str()
                .or_else(|| event["message"].as_str())
                .unwrap_or("invalid response")
        );
    }
    serde_json::from_str(
        event["output"]
            .as_str()
            .context("missing daemon control response")?,
    )
    .context("invalid daemon control JSON")
}

#[cfg(not(unix))]
fn submit_intent(_socket: &Path, _intent: &crate::server::rollout::Intent) -> Result<String> {
    bail!("daemon-owned rollout requires Unix")
}

#[cfg(not(unix))]
fn daemon_control(_socket: &Path, _command: &str) -> Result<serde_json::Value> {
    bail!("daemon control requires Unix")
}

fn daemon_identity(socket: &Path) -> Option<crate::protocol::DaemonIdentity> {
    // Status may be requested without a running daemon. Absence here is not
    // used for mutation: ensure_rollout_daemon must succeed before submission.
    crate::build::runtime_generation::probe_socket_identity(socket, Duration::from_secs(2))
        .inspect_err(|error| {
            crate::logging::debug(&format!(
                "Cannot inspect rollout daemon {}: {error:#}",
                socket.display()
            ))
        })
        .ok()
}

fn live_workers(socket: &Path, own: Option<&str>) -> Result<Vec<(String, String)>> {
    // The lightweight protocol works even when debug control is disabled.
    let roots = daemon_members(socket, "comm_list_sessions", "")?;
    let mut workers = Vec::new();
    for root in &roots {
        record_worker(root, own, &mut workers)?;
        let id = root["session_id"]
            .as_str()
            .context("daemon returned root without session_id")?;
        match daemon_members(socket, "comm_list", id) {
            Ok(members) => {
                for member in &members {
                    record_worker(member, own, &mut workers)?;
                }
            }
            Err(error) if error.to_string().contains("Not in a swarm") => {}
            Err(error) => return Err(error),
        }
    }
    workers.sort();
    workers.dedup_by(|a, b| a.0 == b.0);
    Ok(workers)
}

fn record_worker(
    member: &serde_json::Value,
    own: Option<&str>,
    workers: &mut Vec<(String, String)>,
) -> Result<()> {
    if member["is_headless"].as_bool() != Some(true) {
        return Ok(());
    }
    let id = member["session_id"]
        .as_str()
        .context("daemon returned worker without session_id")?;
    let status = member["status"]
        .as_str()
        .context("daemon returned worker without status")?;
    if Some(id) != own {
        workers.push((id.to_string(), status.to_string()));
    }
    Ok(())
}

#[cfg(unix)]
fn daemon_members(socket: &Path, command: &str, session: &str) -> Result<Vec<serde_json::Value>> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("cannot query live sessions at {}", socket.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let request = serde_json::json!({"type": command, "id": 1, "session_id": session});
    writeln!(stream, "{request}")?;
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            bail!("daemon disconnected before answering {command}");
        }
        let event: serde_json::Value = serde_json::from_str(&line)?;
        match event["type"].as_str() {
            Some("ack") => {}
            Some("comm_members") => {
                return event["members"]
                    .as_array()
                    .cloned()
                    .context("daemon returned invalid members");
            }
            Some("error") => bail!(
                "daemon {command}: {}",
                event["message"].as_str().unwrap_or("unknown error")
            ),
            _ => bail!("unexpected daemon response to {command}"),
        }
    }
}

fn notify_session(socket: &Path, from: &str, to: &str, message: &str) -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let request = serde_json::json!({
        "type": "comm_message", "id": 1, "from_session": from, "to_session": to,
        "delivery": "notify", "wake": false, "require_target": true,
        "tldr": "Rollout coordination", "message": message,
    });
    writeln!(stream, "{request}")?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let event: serde_json::Value = serde_json::from_str(&line)?;
    if event["type"] != "ack" {
        bail!(
            "{}",
            event["message"]
                .as_str()
                .unwrap_or("notification was not acknowledged")
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn daemon_members(
    _socket: &Path,
    _command: &str,
    _session: &str,
) -> Result<Vec<serde_json::Value>> {
    bail!("rollout requires Unix sockets")
}

fn rollout_runtime_dir() -> Result<PathBuf> {
    if let Some(dir) = jcode_env::var_os("JCODE_RUNTIME_DIR") {
        return Ok(PathBuf::from(dir));
    }
    user_runtime_dir()
}

fn user_runtime_dir() -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        jcode_sys::user_temp_dir().context("cannot determine macOS user runtime directory")
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(crate::storage::runtime_dir())
    }
}

fn git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir);
    command
}

/// Run to completion with output streamed to the terminal.
fn run(command: &mut Command) -> Result<()> {
    let status = command
        .stdin(Stdio::null())
        .status()
        .with_context(|| format!("failed to start {command:?}"))?;
    if !status.success() {
        bail!("{command:?} exited with {status}");
    }
    Ok(())
}

fn output(command: &mut Command) -> Result<String> {
    let result = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("failed to start {command:?}"))
        .inspect_err(|error| crate::logging::debug(&format!("Rollout probe failed: {error:#}")))?;
    if !result.status.success() {
        crate::logging::debug(&format!(
            "Rollout probe {command:?} exited with {}",
            result.status
        ));
        bail!("{command:?} exited with {}", result.status);
    }
    Ok(String::from_utf8_lossy(&result.stdout).into_owned())
}

#[cfg(all(test, target_os = "macos"))]
mod tests;
