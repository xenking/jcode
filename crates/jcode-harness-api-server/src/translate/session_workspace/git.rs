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

fn controls(grant: &Grant, git: &File) -> Result<Option<Controls>> {
    let mode = jcode_env::var_os("JCODE_HARNESS_GIT_MODE");
    let index = match mode.as_ref().and_then(|mode| mode.to_str()) {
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
    pub(super) fn open(grant: Grant) -> Result<Self> {
        let git = grant.git_dir().context("Git directory unavailable")?;
        let controls = match controls(&grant, &git) {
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

    pub(super) fn allows(&self, attached: &str, index: bool) -> bool {
        self.controls
            .as_ref()
            .is_some_and(|mode| !index || mode.index)
            && self.check(attached).is_ok()
            && self.grant.checkout(index).is_ok()
    }

    fn check(&self, attached: &str) -> Result<()> {
        self.grant.authorize(attached)?;
        same_directory(&self.git, self.grant.git_dir()?)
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

    fn current(&self, attached: &str) -> Result<(Option<String>, String)> {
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
        Ok((branch.map(str::to_owned), head))
    }

    pub(super) fn snapshot(&self, attached: &str) -> Result<ApiEvent> {
        let (branch, head) = self.current(attached)?;
        Ok(ApiEvent::SessionGitHead {
            session_id: attached.into(),
            branch,
            head,
        })
    }

    pub(super) fn execute(&self, attached: &str, action: &Action) -> Result<Outcome> {
        let mode = self.controls.as_ref().context("Git controls not enabled")?;
        ensure!(
            !action.mutates_index() || mode.index,
            "Index access not granted"
        );
        let root = self.grant.checkout(action.mutates_index())?;
        let basis = self.current(attached)?;
        let (branch, head) = basis.clone();
        paths::checkout(&root, &self.git, &mode.objects)?;
        let git = Git::new(&root, &head, paths::excludes(&self.git)?)?;
        let changes = status(&git, &root)?;
        let result = match action {
            Action::Status => Outcome::Status {
                branch,
                head,
                changes,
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
                paths::checkout(&root, &self.git, &mode.objects)?;
                ensure!(
                    self.current(attached)? == basis && self.allows(attached, true),
                    "Attachment changed"
                );
                paths::changed(&root, path, xy)?;
                if staged {
                    git.run(&["restore", "--staged", "--", path])?;
                } else {
                    git.run(&["update-index", "--add", "--remove", "--", path])?;
                }
                let changes = status(&git, &root)?;
                Outcome::Status {
                    branch,
                    head,
                    changes,
                }
            }
        };
        ensure!(
            self.current(attached)? == basis && result.matches_action(action),
            "Checkout changed"
        );
        Ok(result)
    }
}

fn status(git: &Git<'_>, root: &File) -> Result<Vec<Change>> {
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
    let mut private_parents = std::collections::HashSet::<&str>::new();
    for (n, row) in listing.split_terminator('\0').enumerate() {
        ensure!(n < 4096, "Too many changes");
        let status = row.get(..2).context("Missing status")?;
        let path = row.get(3..).context("Missing file")?;
        ensure!(
            row.as_bytes()[2] == b' '
                && valid_session_git_status(status)
                && valid_session_git_path(path),
            "Unsupported change"
        );
        if paths::private(path) {
            private_parents.extend(path.match_indices('/').map(|(end, _)| &path[..end]));
            continue;
        }
        paths::changed(root, path, status)?;
        changes.push(Change {
            path: path.into(),
            status: status.into(),
        });
    }
    changes.retain(|change| !private_parents.contains(change.path.as_str()));
    Ok(changes)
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
