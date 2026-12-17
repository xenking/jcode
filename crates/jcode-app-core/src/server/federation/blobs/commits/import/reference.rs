use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdout, Command, Stdio},
};

use anyhow::{Result, ensure};
use jcode_federation_types::GitOid;

use super::super::git::{Repository, output_text, stop_child};

pub(super) struct RefTransaction {
    child: Child,
    ack: BufReader<ChildStdout>,
}

impl RefTransaction {
    pub(super) fn prepare(
        repo: &Repository,
        mut git: Command,
        review: &str,
        head: GitOid,
    ) -> Result<Self> {
        repo.check_ref_path(review)?;
        let listed = output_text(
            repo.command()
                .args([
                    "for-each-ref",
                    "--format=%(refname)%09%(objectname)%09%(symref)",
                    review,
                ])
                .output()?,
        )?;
        let prefix = format!("{review}\t");
        let existing = listed.lines().find_map(|line| line.strip_prefix(&prefix));
        let update = if let Some(existing) = existing {
            ensure!(
                existing == format!("{head}\t"),
                "review ref {review} already exists at a different target"
            );
            format!("verify {review} {head}")
        } else {
            format!("create {review} {head}")
        };
        let mut child = git
            .args([
                "-c",
                "core.fsync=reference",
                "-c",
                "core.filesRefLockTimeout=100",
                "update-ref",
                "--stdin",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let Some(stdout) = child.stdout.take() else {
            stop_child(&mut child);
            anyhow::bail!("git update-ref did not expose piped stdout");
        };
        let ack = BufReader::new(stdout);
        let mut transaction = Self { child, ack };
        transaction.send("start\n", "start: ok\n")?;
        transaction.send(
            &format!("option no-deref\n{update}\nprepare\n"),
            "prepare: ok\n",
        )?;
        Ok(transaction)
    }

    pub(super) fn commit(mut self) -> Result<()> {
        self.send("commit\n", "commit: ok\n")?;
        drop(self.child.stdin.take());
        ensure!(
            self.child.wait()?.success(),
            "review ref transaction failed"
        );
        Ok(())
    }

    fn send(&mut self, command: &str, expected: &str) -> Result<()> {
        let Some(stdin) = self.child.stdin.as_mut() else {
            anyhow::bail!("git update-ref stdin is closed");
        };
        stdin.write_all(command.as_bytes())?;
        let mut line = String::new();
        self.ack.read_line(&mut line)?;
        ensure!(line == expected, "Git rejected the review ref transaction");
        Ok(())
    }
}

impl Drop for RefTransaction {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        // EOF aborts a prepared transaction and lets Git remove its ref lock.
        if let Err(error) = self.child.wait() {
            crate::logging::warn(&format!(
                "could not wait for review ref transaction: {error}"
            ));
            stop_child(&mut self.child);
        }
    }
}
