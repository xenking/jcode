use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use jcode_session_types::SpawnGrant;

use super::{HashMap, RwLock, SwarmMember};

pub(super) async fn check(
    path: Option<&str>,
    requester: &str,
    swarm: &str,
    grant: Option<&SpawnGrant>,
    members: &RwLock<HashMap<String, SwarmMember>>,
) -> Result<()> {
    let Some(grant) = grant else { return Ok(()) };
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
