mod command;
mod paths;

use super::{
    ApiEvent,
    access::{Grant, same_directory, subdir, text},
};
use anyhow::{Context, Result, ensure};
use command::Git;
use jcode_harness_api::{
    SESSION_GIT_HEAD, SESSION_GIT_INDEX, SESSION_GIT_VIEW, SessionGitAction as Action,
    SessionGitChange as Change, SessionGitResult as Outcome, valid_session_branch,
    valid_session_git_path, valid_session_git_status, valid_session_head,
};
use std::{fs::File, path::Path};

pub(super) struct Checkout {
    grant: Grant,
    git: File,
    controls: Option<Controls>,
}

struct Controls {
    objects: File,
    index: bool,
}

fn controls(grant: &Grant, git: &File, mode: Option<&str>) -> Result<Option<Controls>> {
    let index = match mode {
        Some("view") => false,
        Some("index") => true,
        _ => return Ok(None),
    };
    let objects = subdir(git, Path::new("objects"))?;
    paths::checkout(&grant.checkout(false)?, git, &objects)?;
    Ok(Some(Controls {
        objects,
        index: index && grant.checkout(true).is_ok(),
    }))
}

fn line(dir: &File, name: &str) -> Result<String> {
    let mut value = text(dir, Path::new(name), 512)?;
    if value.ends_with('\n') {
        value.pop();
    }
    Ok(value)
}

impl Checkout {
    pub(super) fn open(grant: Grant, mode: Option<&str>) -> Result<Self> {
        let git = grant.git_dir().context("Git directory unavailable")?;
        let controls = match controls(&grant, &git, mode) {
            Ok(controls) => controls,
            Err(_) => {
                diag!("Git commands disabled for unsupported checkout");
                None
            }
        };
        Ok(Self {
            grant,
            git,
            controls,
        })
    }

    pub(super) fn capabilities(&self, caps: &mut Vec<String>) {
        caps.push(SESSION_GIT_HEAD.into());
        if let Some(controls) = &self.controls {
            caps.push(SESSION_GIT_VIEW.into());
            if controls.index && self.grant.checkout(true).is_ok() {
                caps.push(SESSION_GIT_INDEX.into());
            }
        }
    }

    pub(super) fn authorized_root(&self, attached: &str, index: bool) -> Result<File> {
        ensure!(
            self.grant.matches(attached)
                && self
                    .controls
                    .as_ref()
                    .is_some_and(|mode| !index || mode.index),
            "Git not granted"
        );
        let root = self.grant.checkout(index)?;
        same_directory(&self.git, self.grant.git_dir()?)?;
        Ok(root)
    }

    fn local_branch(&self, name: &str) -> Result<String> {
        ensure!(valid_session_branch(name), "invalid Git branch");
        match self.loose_branch(name) {
            Err(err)
                if err.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::NOENT) =>
            {
                let packed = text(&self.git, Path::new("packed-refs"), 4 * 1024 * 1024)?;
                let target = format!("refs/heads/{name}");
                let mut entries = packed.lines().filter_map(|line| {
                    let (oid, key) = line.split_once(' ')?;
                    (key == target).then_some(oid)
                });
                let head = entries.next().context("Branch not found")?;
                ensure!(entries.next().is_none(), "Ambiguous ref");
                Ok(head.into())
            }
            result => result,
        }
    }

    fn loose_branch(&self, name: &str) -> Result<String> {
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

    fn current(&self) -> Result<(Option<String>, String)> {
        same_directory(&self.git, self.grant.git_dir()?)?;
        let raw = line(&self.git, "HEAD")?;
        let branch = raw.strip_prefix("ref: refs/heads/");
        let head = match branch {
            Some(name) => self.local_branch(name)?,
            None => raw.clone(),
        };
        ensure!(valid_session_head(branch, &head), "invalid Git head");
        ensure!(line(&self.git, "HEAD")? == raw, "Git head changed");
        Ok((branch.map(str::to_owned), head))
    }

    pub(super) fn snapshot(&self, attached: &str) -> Result<ApiEvent> {
        self.grant.authorize(attached)?;
        let (branch, head) = self.current()?;
        self.grant.authorize(attached)?;
        same_directory(&self.git, self.grant.git_dir()?)?;
        Ok(ApiEvent::SessionGitHead {
            session_id: attached.into(),
            branch,
            head,
        })
    }

    pub(super) fn execute(&self, root: &File, attached: &str, action: &Action) -> Result<Outcome> {
        let mode = self.controls.as_ref().context("Git controls not enabled")?;
        let basis = self.current()?;
        let (branch, head) = basis.clone();
        paths::checkout(root, &self.git, &mode.objects)?;
        let staging = matches!(action, Action::Stage { status, .. } if !status.ends_with('D'));
        let git = Git::new(root, &head, &self.git, staging)?;
        let (changes, omitted) = status(&git, root)?;
        let result = match action {
            Action::Status => Outcome::Status {
                branch,
                head,
                changes,
                omitted,
            },
            Action::Diff {
                path,
                staged,
                expected_head,
            } => {
                ensure!(&head == expected_head, "HEAD changed");
                let patch = diff(&git, &changes, path, *staged)?;
                ensure!(!patch.contains("PRIVATE KEY-----"), "Private content");
                Outcome::Diff { patch, head }
            }
            Action::Stage {
                path,
                status: xy,
                expected_head,
            }
            | Action::Unstage {
                path,
                status: xy,
                expected_head,
            } => {
                let staged = matches!(action, Action::Unstage { .. });
                ensure!(
                    &head == expected_head
                        && changes
                            .iter()
                            .any(|c| c.path == *path && c.status == *xy && on_side(xy, staged)),
                    "Change is stale"
                );
                paths::checkout(root, &self.git, &mode.objects)?;
                self.authorized_root(attached, true)?;
                ensure!(self.current()? == basis, "Attachment changed");
                paths::changed(root, path, xy)?;
                if staged {
                    git.run(&["restore", "--staged", "--", path])?;
                } else if xy.ends_with('D') {
                    // Never read file bytes on deletion, even if the path
                    // reappears while Git acquires its index lock.
                    git.run(&["update-index", "--force-remove", "--", path])?;
                } else {
                    let attributes = git.run(&["check-attr", "-z", "filter", "--", path])?;
                    crate::workspace_git::require_unfiltered(path, &attributes)?;
                    git.run(&["update-index", "--add", "--remove", "--", path])?;
                }
                let (changes, omitted) = status(&git, root)?;
                Outcome::Status {
                    branch,
                    head,
                    changes,
                    omitted,
                }
            }
        };
        self.grant.authorize(attached)?;
        ensure!(
            self.current()? == basis && result.matches_action(action),
            "Checkout changed"
        );
        Ok(result)
    }
}

fn status(git: &Git<'_>, root: &File) -> Result<(Vec<Change>, usize)> {
    let listing = git.run(&[
        "status",
        "--porcelain=v1",
        "-z",
        "--no-renames",
        "--untracked-files=all",
        "--ignore-submodules=all",
        "--",
    ])?;
    ensure!(
        listing.is_empty() || listing.ends_with('\0'),
        "Incomplete status"
    );
    let mut changes = Vec::new();
    let mut omitted = 0;
    let mut private_parents = std::collections::HashSet::<&str>::new();
    for (n, row) in listing.split_terminator('\0').enumerate() {
        ensure!(n < 4096, "Too many changes");
        let status = row.get(..2).context("Missing status")?;
        let path = row.get(3..).context("Missing file")?;
        ensure!(row.as_bytes()[2] == b' ', "Malformed status");
        let private = paths::private(path);
        if private
            || !valid_session_git_status(status)
            || !valid_session_git_path(path)
            || paths::changed(root, path, status).is_err()
        {
            // A file replaced by a directory must not stage its excluded descendants.
            private_parents.extend(path.match_indices('/').map(|(end, _)| &path[..end]));
            omitted += usize::from(!private);
            continue;
        }
        changes.push(Change {
            path: path.into(),
            status: status.into(),
        });
    }
    changes.retain(|change| !private_parents.contains(change.path.as_str()));
    Ok((changes, omitted))
}

fn on_side(status: &str, staged: bool) -> bool {
    if staged {
        !status.starts_with([' ', '?'])
    } else {
        !status.ends_with(' ')
    }
}

fn diff(git: &Git<'_>, changes: &[Change], path: &str, staged: bool) -> Result<String> {
    let mut args = vec![
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--ignore-submodules=all",
    ];
    if staged {
        args.push("--cached");
    }
    if path.is_empty() {
        args.push("--");
        let begin = args.len();
        args.extend(
            changes
                .iter()
                .filter(|c| c.status != "??" && on_side(&c.status, staged))
                .map(|c| c.path.as_str()),
        );
        if args.len() == begin {
            return Ok(String::new());
        }
    } else {
        let change = changes
            .iter()
            .find(|c| c.path == path && on_side(&c.status, staged))
            .context("No change on that side")?;
        if change.status == "??" {
            let file = format!("./{path}");
            args.extend(["--no-index", "--", "/dev/null", &file]);
            return git.run(&args);
        }
        args.extend(["--", path]);
    }
    git.run(&args)
}

#[cfg(test)]
mod tests {
    #[test]
    fn source_directories_do_not_hide_normal_auth_code_or_unhide_private_files() {
        for visible in [
            "src/auth/login.ts",
            "lib/accounts/session.kt",
            "src/tokenizer.rs",
        ] {
            assert!(!super::paths::private(visible), "{visible}");
        }
        for hidden in [
            "src/auth/credentials.ts",
            "src/auth/.env",
            ".ssh/src/key.ts",
            "auth/login.ts",
            "lib/token.json",
            "src/tokens.rs",
        ] {
            assert!(super::paths::private(hidden), "{hidden}");
        }
    }
}
