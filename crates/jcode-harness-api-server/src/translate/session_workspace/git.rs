use super::{
    ApiEvent,
    access::{Grant, same_directory, subdir, text},
};
use jcode_harness_api::{valid_session_branch, valid_session_head};
use std::{fs::File, path::Path};

pub(super) struct Checkout {
    grant: Grant,
    git: File,
}

fn line(dir: &File, name: &str) -> Option<String> {
    let mut value = text(dir, Path::new(name), 512)?;
    if value.ends_with('\n') {
        value.pop();
    }
    Some(value)
}

impl Checkout {
    pub(super) fn open(grant: Grant) -> Option<Self> {
        let git = subdir(grant.root(), Path::new(".git"))?;
        Some(Self { grant, git })
    }

    fn check(&self, attached: &str) -> Option<()> {
        self.grant.permits(attached).then_some(())?;
        same_directory(&self.git, subdir(self.grant.root(), Path::new(".git"))?)
    }

    fn local_branch(&self, name: &str) -> Option<String> {
        valid_session_branch(name).then_some(())?;
        let refs = subdir(&self.git, Path::new("refs"))?;
        let mut dir = subdir(&refs, Path::new("heads"))?;
        let mut parts = name.split('/').peekable();
        loop {
            let part = parts.next()?;
            if parts.peek().is_none() {
                return line(&dir, part);
            }
            dir = subdir(&dir, Path::new(part))?;
        }
    }

    pub(super) fn snapshot(&self, attached: &str) -> Option<ApiEvent> {
        self.check(attached)?;
        let raw = line(&self.git, "HEAD")?;
        let branch = raw.strip_prefix("ref: refs/heads/");
        let head = match branch {
            Some(name) => self.local_branch(name)?,
            None => raw.clone(),
        };
        if !valid_session_head(branch, &head) || line(&self.git, "HEAD")? != raw {
            return None;
        }
        self.check(attached)?;
        Some(ApiEvent::SessionGitHead {
            session_id: attached.into(),
            branch: branch.map(str::to_owned),
            head,
        })
    }
}
