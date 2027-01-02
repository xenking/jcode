use crate::workspace_git::FileRules;
use anyhow::{Context, Result, ensure};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use std::{
    fs::{self, File, Permissions},
    io::{ErrorKind, Read},
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const OUTPUT_LIMIT: usize = 1024 * 1024;

pub(super) struct Git<'a> {
    admin: tempfile::TempDir,
    root: &'a File,
    rules: FileRules,
    deadline: Instant,
}

impl<'a> Git<'a> {
    pub(super) fn new(root: &'a File, head: &str, git: &File) -> Result<Self> {
        let admin = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        fs::create_dir(admin.path().join("refs"))?;
        fs::write(admin.path().join("HEAD"), format!("{head}\n"))?;
        fs::create_dir(admin.path().join("info"))?;
        for name in ["exclude", "attributes"] {
            if let Some(patterns) = super::paths::info_file(git, name)? {
                fs::write(admin.path().join("info").join(name), patterns)?;
            }
        }
        if head.len() == 64 {
            fs::write(
                admin.path().join("config"),
                "[core]\nrepositoryformatversion = 1\n[extensions]\nobjectformat = sha256\n",
            )?;
        }
        Ok(Self {
            admin,
            rules: FileRules::read()?,
            root,
            deadline: Instant::now() + Duration::from_secs(5),
        })
    }

    /// Never follow repository includes outside the grant or ignore a
    /// checkout-specific attributes file when writing new index bytes.
    pub(super) fn check_stage_config(git: &File) -> Result<()> {
        let (config, _) = super::super::access::bounded_file(
            git,
            std::path::Path::new("config"),
            OUTPUT_LIMIT as u64,
        )?;
        let output = Command::new("/usr/bin/git")
            .current_dir("/")
            .env_clear()
            .stdin(config)
            .args([
                "config",
                "--file",
                "-",
                "--no-includes",
                "--name-only",
                "--get-regexp",
                r"^(core\.attributesfile|extensions\.worktreeconfig|include(if\..*)?\.path)$",
            ])
            .output()?;
        ensure!(
            output.status.code() == Some(1) && output.stderr.is_empty(),
            "Custom Git attributes or includes. Stage this file with Git in your terminal."
        );
        Ok(())
    }

    pub(super) fn run(&self, args: &[&str]) -> Result<String> {
        ensure!(Instant::now() < self.deadline, "Git timed out");
        let mut cmd = Command::new("/usr/bin/git");
        jcode_sys::command_in_directory(&mut cmd, self.root.try_clone()?);
        self.rules.apply(&mut cmd)?;
        let mut child = cmd
            .env_clear()
            .env("GIT_DIR", self.admin.path())
            .envs([
                ("PATH", "/usr/bin:/bin"),
                ("LC_ALL", "C"),
                ("GIT_WORK_TREE", "."),
                ("GIT_INDEX_FILE", ".git/index"),
                ("GIT_OBJECT_DIRECTORY", ".git/objects"),
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_ATTR_NOSYSTEM", "1"),
                ("GIT_TERMINAL_PROMPT", "0"),
                ("GIT_OPTIONAL_LOCKS", "0"),
                ("GIT_NO_REPLACE_OBJECTS", "1"),
                ("GIT_NO_LAZY_FETCH", "1"),
                ("GIT_ALLOW_PROTOCOL", ""),
            ])
            .args([
                "--no-pager",
                "--literal-pathspecs",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.bigFileThreshold=8m",
                "-c",
                "protocol.allow=never",
                "-c",
                "submodule.recurse=false",
            ])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let result = (|| {
            let mut out = child.stdout.take().context("Git output unavailable")?;
            fcntl_setfl(&out, fcntl_getfl(&out)? | OFlags::NONBLOCK)?;
            let mut bytes = Vec::new();
            let mut buf = [0u8; 16384];
            loop {
                ensure!(Instant::now() < self.deadline, "Git timed out");
                match out.read(&mut buf) {
                    Ok(0) => {
                        if let Some(status) = child.try_wait()? {
                            ensure!(
                                status.success()
                                    || (status.code() == Some(1)
                                        && args.contains(&"--no-index")
                                        && !bytes.is_empty()),
                                "Git failed"
                            );
                            return String::from_utf8(bytes)
                                .context("Git returned non-UTF8 output");
                        }
                    }
                    Ok(n) => {
                        ensure!(bytes.len() + n <= OUTPUT_LIMIT, "Git output too large");
                        bytes.extend_from_slice(&buf[..n]);
                        continue;
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                    Err(error) => return Err(error.into()),
                }
                thread::sleep(Duration::from_millis(3));
            }
        })();
        if result.is_err() && child.try_wait()?.is_none() {
            let stopped = child.kill();
            child.wait()?;
            stopped?;
        }
        result
    }
}
