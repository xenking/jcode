use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
};

use anyhow::{Context, Result, bail, ensure};
use jcode_federation_types::{GitOid, blob::CommitRange};

pub(super) struct Repository {
    cwd: PathBuf,
    objects: PathBuf,
    format: String,
}

impl Repository {
    pub(super) fn open(cwd: &Path) -> Result<Self> {
        let mut git = command(cwd);
        let discovery = git
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "objects",
            ])
            .output()
            .context("could not start Git")?;
        let objects =
            PathBuf::from(output_text(discovery).context("session is not in a Git repository")?);
        ensure!(
            objects.is_absolute(),
            "Git returned a relative object directory"
        );
        match fs::symlink_metadata(objects.join("info/alternates")) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            other => {
                other
                    .map(|_| ())
                    .context("could not inspect Git object store")?;
                bail!("Git repositories with an alternates file cannot transfer commits");
            }
        }
        let query = |args: &[&str]| output_text(command(cwd).args(args).output()?);
        ensure!(
            query(&["rev-parse", "--is-shallow-repository"])? == "false",
            "shallow Git repositories cannot transfer commits"
        );
        let partial = command(cwd)
            .args([
                "config",
                "--get-regexp",
                r"^(extensions\.partialclone|remote\..*\.promisor)$",
            ])
            .stdout(Stdio::null())
            .status()?;
        match partial.code() {
            Some(1) => {}
            Some(0) => bail!("partial Git repositories cannot transfer commits"),
            _ => bail!("could not inspect Git configuration for partial clones"),
        }
        Ok(Self {
            cwd: cwd.to_owned(),
            objects,
            format: query(&["rev-parse", "--show-object-format"])?,
        })
    }

    pub(super) fn command(&self) -> Command {
        command(&self.cwd)
    }

    pub(super) fn closure_command(&self) -> Command {
        let mut git = self.command();
        git.args([
            "-c",
            "core.commitGraph=false",
            "-c",
            "pack.useBitmaps=false",
        ]);
        git
    }

    pub(super) fn objects(&self) -> &Path {
        &self.objects
    }

    pub(super) fn check_ref_path(&self, review: &str) -> Result<()> {
        let worktrees = output_text(
            self.command()
                .args(["worktree", "list", "--porcelain", "-z"])
                .output()?,
        )?;
        ensure!(
            !worktrees
                .split('\0')
                .any(|item| item.strip_prefix("branch ") == Some(review)),
            "review ref {review} is already the HEAD of a worktree"
        );
        let common = output_text(
            self.command()
                .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
                .output()?,
        )?;
        let mut path = PathBuf::from(common);
        for part in review.split('/') {
            path.push(part);
            match fs::symlink_metadata(&path) {
                Ok(entry) => ensure!(
                    !entry.is_symlink(),
                    "review ref path contains a symbolic link"
                ),
                Err(error) if error.kind() == ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub(super) fn resolve(&self, revision: &str) -> Result<GitOid> {
        let expression = format!("{revision}^{{commit}}");
        let output = self
            .command()
            .args(["rev-parse", "--verify", "--end-of-options", &expression])
            .output()?;
        Ok(output_text(output)
            .with_context(|| format!("not a Git commit: {revision}"))?
            .parse()?)
    }

    pub(super) fn check_format(&self, range: CommitRange) -> Result<()> {
        ensure!(
            range.head.format() == self.format
                && range.base.is_none_or(|base| base.format() == self.format),
            "commit range does not match the repository's {} object format",
            self.format
        );
        Ok(())
    }

    pub(super) fn check_base(&self, range: CommitRange) -> Result<()> {
        self.check_format(range)?;
        if let Some(base) = range.base {
            let kind = self
                .command()
                .args(["cat-file", "-t", &base.to_string()])
                .output()?;
            ensure!(
                kind.status.success() && kind.stdout == b"commit\n",
                "receiver is missing base commit {base}"
            );
        }
        Ok(())
    }
}

pub(super) fn check_range(git: impl Fn() -> Command, range: CommitRange) -> Result<()> {
    check_range_with(git, range, |mut command| Ok(command.output()?))
}

pub(super) fn check_range_until(
    git: impl Fn() -> Command,
    range: CommitRange,
    expired: &dyn Fn() -> bool,
) -> Result<()> {
    check_range_with(git, range, |command| run_until(command, true, expired))
}

fn check_range_with(
    git: impl Fn() -> Command,
    range: CommitRange,
    mut run: impl FnMut(Command) -> Result<Output>,
) -> Result<()> {
    let head = range.head.to_string();
    let mut kind_command = git();
    kind_command.args(["cat-file", "-t", &head]);
    let kind = run(kind_command)?;
    ensure!(
        kind.status.success() && kind.stdout == b"commit\n",
        "commit range head {head} is missing or is not a commit"
    );
    if let Some(base) = range.base {
        let mut ancestor_command = git();
        ancestor_command.args(["merge-base", "--is-ancestor", &base.to_string(), &head]);
        let result = run(ancestor_command)?;
        ensure!(
            result.status.success(),
            "base {base} is not an ancestor of head {head}"
        );
    }
    Ok(())
}

fn command(cwd: &Path) -> Command {
    let mut git = Command::new("git");
    for (key, _) in jcode_env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            git.env_remove(key);
        }
    }
    git.current_dir(cwd)
        .args([
            "--no-replace-objects",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "gc.auto=0",
            "-c",
            "advice.graftFileDeprecated=false",
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_GRAFT_FILE", "/dev/null")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null());
    git
}

pub(super) fn output_text(output: Output) -> Result<String> {
    ensure!(
        output.status.success(),
        "Git exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?
        .trim_end_matches('\n')
        .to_owned())
}

pub(super) fn stop_child(child: &mut Child) {
    if let Err(error) = child.kill()
        && error.kind() != ErrorKind::InvalidInput
    {
        crate::logging::warn(&format!("could not stop federation Git child: {error}"));
    }
    if let Err(error) = child.wait() {
        crate::logging::warn(&format!("could not reap federation Git child: {error}"));
    }
}

/// Run a Git command, killing and reaping it if `expired` turns true.
pub(super) fn output_until(command: Command, expired: &dyn Fn() -> bool) -> Result<Output> {
    run_until(command, true, expired)
}

/// Run a Git command with discarded stdout, killing it if `expired` turns true.
pub(super) fn status_until(command: Command, expired: &dyn Fn() -> bool) -> Result<Output> {
    run_until(command, false, expired)
}

fn run_until(
    mut command: Command,
    capture_stdout: bool,
    expired: &dyn Fn() -> bool,
) -> Result<Output> {
    use std::io::Read;
    if expired() {
        bail!("Git verification exceeded the attachment deadline");
    }
    command.stderr(Stdio::piped());
    if capture_stdout {
        command.stdout(Stdio::piped());
    } else {
        command.stdout(Stdio::null());
    }
    let mut child = command.spawn().context("could not start Git")?;
    let stdout_reader = if capture_stdout {
        let Some(mut stdout) = child.stdout.take() else {
            stop_child(&mut child);
            bail!("Git did not expose piped stdout");
        };
        Some(std::thread::spawn(move || {
            let mut buffer = Vec::new();
            if stdout.read_to_end(&mut buffer).is_err() {
                buffer.clear();
            }
            buffer
        }))
    } else {
        None
    };
    let Some(mut stderr) = child.stderr.take() else {
        stop_child(&mut child);
        std::mem::drop(stdout_reader.map(std::thread::JoinHandle::join));
        bail!("Git did not expose piped stderr");
    };
    let stderr_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        if stderr.read_to_end(&mut buffer).is_err() {
            buffer.clear();
        }
        buffer
    });
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = match stdout_reader {
                    Some(reader) => reader
                        .join()
                        .map_err(|_| anyhow::anyhow!("Git stdout reader failed"))?,
                    None => Vec::new(),
                };
                let stderr = stderr_reader
                    .join()
                    .map_err(|_| anyhow::anyhow!("Git stderr reader failed"))?;
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            Ok(None) => {}
            Err(error) => {
                stop_child(&mut child);
                std::mem::drop(stdout_reader.map(std::thread::JoinHandle::join));
                std::mem::drop(stderr_reader.join());
                return Err(error.into());
            }
        }
        if expired() {
            stop_child(&mut child);
            std::mem::drop(stdout_reader.map(std::thread::JoinHandle::join));
            std::mem::drop(stderr_reader.join());
            bail!("Git verification exceeded the attachment deadline");
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}
