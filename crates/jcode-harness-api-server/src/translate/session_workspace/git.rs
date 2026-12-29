use super::{
    ApiEvent,
    access::{Grant, same_directory, subdir, text},
};
use anyhow::{Context, Result, ensure};
use jcode_harness_api::{valid_session_branch, valid_session_head};
use std::{fs::File, path::Path};

pub(super) struct Checkout {
    grant: Grant,
    git: File,
}

fn line(dir: &File, name: &str) -> Result<String> {
    let mut value = text(dir, Path::new(name), 512)?;
    if value.ends_with('\n') {
        value.pop();
    }
    Ok(value)
}

impl Checkout {
    pub(super) fn open(grant: Grant) -> Result<Self> {
        let git = subdir(grant.root(), Path::new(".git")).context("Git directory unavailable")?;
        Ok(Self { grant, git })
    }

    fn check(&self, attached: &str) -> Result<()> {
        self.grant.authorize(attached)?;
        same_directory(&self.git, subdir(self.grant.root(), Path::new(".git"))?)
    }

    fn local_branch(&self, name: &str) -> Result<String> {
        ensure!(valid_session_branch(name), "invalid Git branch");
        let refs = subdir(&self.git, Path::new("refs"))?;
        let mut dir = subdir(&refs, Path::new("heads"))?;
        let mut parts = name.split('/').peekable();
        loop {
            let part = parts.next().context("missing branch component")?;
            if parts.peek().is_none() {
                return line(&dir, part);
            }
            dir = subdir(&dir, Path::new(part))?;
        }
    }

    pub(super) fn snapshot(&self, attached: &str) -> Result<ApiEvent> {
        self.check(attached)?;
        let raw = line(&self.git, "HEAD")?;
        let branch = raw.strip_prefix("ref: refs/heads/");
        let head = match branch {
            Some(name) => self.local_branch(name)?,
            None => raw.clone(),
        };
        ensure!(valid_session_head(branch, &head), "invalid Git head");
        ensure!(line(&self.git, "HEAD")? == raw, "Git head changed");
        self.check(attached)?;
        Ok(ApiEvent::SessionGitHead {
            session_id: attached.into(),
            branch: branch.map(str::to_owned),
            head,
        })
    }
}
