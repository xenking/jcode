use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use jcode_session_types::SpawnGrant;

use super::{HashMap, RwLock, Session, SessionAgents, SwarmMember};

pub(super) async fn resolve(
    requested_working_dir: Option<String>,
    req_session_id: &str,
    sessions: &SessionAgents,
    swarm_members: &RwLock<HashMap<String, SwarmMember>>,
) -> anyhow::Result<Option<String>> {
    if requested_working_dir
        .as_deref()
        .is_some_and(|dir| !dir.trim().is_empty())
    {
        return Ok(requested_working_dir);
    }

    if let Some(agent_dir) = {
        let agent_sessions = sessions.snapshot().await;
        agent_sessions.get(req_session_id).and_then(|agent| {
            // A tool-issued spawn may hold the agent lock. Use membership or
            // the saved session when the live agent is busy.
            match agent.try_lock() {
                Ok(agent) => agent.working_dir().map(str::to_owned),
                Err(_) => None,
            }
        })
    } && !agent_dir.trim().is_empty()
    {
        return Ok(Some(agent_dir));
    }

    let member_dir = swarm_members
        .read()
        .await
        .get(req_session_id)
        .and_then(|member| member.working_dir.as_ref())
        .map(|dir| dir.display().to_string())
        .filter(|dir| !dir.trim().is_empty());
    if member_dir.is_some() {
        return Ok(member_dir);
    }
    Ok(Session::load_startup_stub(req_session_id)?
        .working_dir()
        .filter(|dir| !dir.trim().is_empty())
        .map(str::to_owned))
}

pub(super) async fn create_worktree(path: Option<&str>, label: Option<&str>) -> Result<String> {
    let source = path.map_or_else(std::env::current_dir, |path| Ok(PathBuf::from(path)))?;
    let common_dir = git(
        &source,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await
    .with_context(|| {
        format!(
            "worktree isolation requires a Git repository: {}",
            source.display()
        )
    })?;
    let common_dir = Path::new(&common_dir);
    let repo = if common_dir.file_name().is_some_and(|name| name == ".git") {
        common_dir.parent().and_then(Path::file_name)
    } else {
        common_dir.file_stem()
    };
    let repo = repo.map(std::ffi::OsStr::to_string_lossy);
    let repo = worktree_name(repo.as_deref(), "repo");
    let label = worktree_name(label, "worker");
    let name = format!("{label}-{}", uuid::Uuid::new_v4().simple());
    let branch = format!("wt/{name}");
    let base = default_remote_branch(&source).await?;
    let worktrees = crate::storage::jcode_dir()?.join("wt");
    let target = worktrees.join(format!("{name}-{repo}"));
    let target_str = target.to_str().context("worktree path is not UTF-8")?;
    tokio::fs::create_dir_all(&worktrees).await?;
    git(
        &source,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "worktree",
            "add",
            "--no-track",
            "-b",
            &branch,
            target_str,
            &base,
        ],
    )
    .await
    .with_context(|| format!("could not create worktree {} from {base}", target.display()))?;
    Ok(target_str.to_owned())
}

fn worktree_name(value: Option<&str>, fallback: &str) -> String {
    let name: String = value
        .unwrap_or(fallback)
        .chars()
        .take(40)
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let name = name.trim_matches('-');
    if name.is_empty() {
        fallback.into()
    } else {
        name.into()
    }
}

async fn default_remote_branch(source: &Path) -> Result<String> {
    if let Ok(reference) = git(
        source,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    )
    .await
    {
        return Ok(reference);
    }
    let advertised = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        git(source, &["ls-remote", "--symref", "origin", "HEAD"]),
    )
    .await
    .context("timed out resolving the default branch of origin")?
    .context("cannot resolve the default branch of origin")?;
    let branch = advertised
        .lines()
        .find_map(|line| {
            line.strip_prefix("ref: refs/heads/")?
                .strip_suffix("\tHEAD")
        })
        .context("origin does not advertise a default branch")?;
    Ok(format!("refs/remotes/origin/{branch}"))
}

async fn git(source: &Path, args: &[&str]) -> Result<String> {
    let output = tokio::process::Command::new("git")
        .current_dir(source)
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true)
        .args(args)
        .output()
        .await
        .context("could not run git")?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// Preserve the old nested checkout rule for clients that omit isolation.
pub(super) async fn check(
    path: Option<&str>,
    requester: &str,
    swarm: &str,
    grant: Option<&SpawnGrant>,
    members: &RwLock<HashMap<String, SwarmMember>>,
) -> Result<()> {
    let Some(grant) = grant else { return Ok(()) };
    let spawner_is_root = members.read().await.get(requester).is_none_or(|member| {
        member.report_back_to_session_id.is_none() && member.runtime.spawn_grant.is_none()
    });
    if spawner_is_root {
        return Ok(());
    }
    let requested = path
        .map_or_else(std::env::current_dir, |path| Path::new(path).canonicalize())
        .context("cannot resolve spawn working directory")?;
    let Some(requested) = checkout(&requested)? else {
        return Ok(());
    };
    let occupants: Vec<_> = members
        .read()
        .await
        .values()
        .filter(|m| {
            m.swarm_id.as_deref() == Some(swarm) && crate::server::member_consumes_swarm_capacity(m)
        })
        .filter_map(|m| Some((m.session_id.clone(), m.working_dir.clone()?)))
        .collect();
    for (owner, path) in occupants {
        if owner == requester && read_only(grant) {
            continue;
        }
        ensure!(
            checkout(&path)?.as_ref() != Some(&requested),
            "worktree {} is already held by {owner}; give the worker its own checkout",
            requested.display()
        );
    }
    Ok(())
}

fn checkout(path: &Path) -> Result<Option<PathBuf>> {
    let path = match path.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot inspect {}", path.display()));
        }
    };
    Ok(path
        .ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
        .map(Path::to_path_buf))
}

fn read_only(grant: &SpawnGrant) -> bool {
    grant.profile.as_deref() == Some("scout")
        && grant.tools.as_ref().is_some_and(|tools| {
            tools.iter().all(|tool| {
                matches!(
                    tool.as_str(),
                    "read" | "agentgrep" | "grep" | "glob" | "find"
                )
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn worktree_isolation_refuses_a_non_git_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let error = create_worktree(dir.path().to_str(), None)
            .await
            .expect_err("non-Git directories cannot host a worktree");
        assert!(
            error
                .to_string()
                .contains("worktree isolation requires a Git repository")
        );
        Ok(())
    }

    fn member(id: &str, dir: &Path, parent: Option<&str>) -> SwarmMember {
        let now = std::time::Instant::now();
        SwarmMember {
            session_id: id.into(),
            event_tx: tokio::sync::mpsc::unbounded_channel().0,
            event_txs: HashMap::new(),
            working_dir: Some(dir.to_path_buf()),
            swarm_id: Some("swarm".into()),
            swarm_enabled: true,
            status: "running".into(),
            detail: None,
            friendly_name: None,
            report_back_to_session_id: parent.map(str::to_owned),
            latest_completion_report: None,
            role: "agent".into(),
            joined_at: now,
            last_status_change: now,
            is_headless: true,
            output_tail: None,
            todo_progress: None,
            todo_items: Vec::new(),
            runtime: crate::protocol::SwarmMemberRuntime::default(),
            task_label: None,
        }
    }

    #[tokio::test]
    async fn spawn_grant_shared_checkout_is_refused_below_the_root_only() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".git")).unwrap();
        let dir = repo.path().to_str().unwrap();
        let members = RwLock::new(HashMap::from([
            ("root".to_owned(), member("root", repo.path(), None)),
            ("lead".to_owned(), member("lead", repo.path(), Some("root"))),
        ]));
        let grant = SpawnGrant::default();

        check(Some(dir), "root", "swarm", Some(&grant), &members)
            .await
            .expect("a root's workers may share its checkout, as lane dispatch does");
        let refused = check(Some(dir), "lead", "swarm", Some(&grant), &members)
            .await
            .expect_err("an orchestrator must give its worker another checkout");
        assert!(
            refused
                .to_string()
                .contains("give the worker its own checkout")
        );
    }

    #[test]
    fn spawn_grant_worktree_identity_resolves_subdirectories_and_linked_worktrees() {
        let root = tempfile::tempdir().unwrap();
        let primary = root.path().join("primary");
        let linked = root.path().join("linked");
        std::fs::create_dir_all(primary.join(".git")).unwrap();
        std::fs::create_dir_all(primary.join("src")).unwrap();
        std::fs::create_dir_all(linked.join("src")).unwrap();
        std::fs::write(
            linked.join(".git"),
            "gitdir: ../primary/.git/worktrees/linked\n",
        )
        .unwrap();
        assert_eq!(
            checkout(&primary.join("src")).unwrap(),
            Some(primary.canonicalize().unwrap())
        );
        assert_eq!(
            checkout(&linked.join("src")).unwrap(),
            Some(linked.canonicalize().unwrap())
        );
        assert_ne!(checkout(&primary).unwrap(), checkout(&linked).unwrap());
    }
}
