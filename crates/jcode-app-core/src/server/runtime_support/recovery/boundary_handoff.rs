use super::SwarmMember;
use super::reload_recovery::{self, ReloadRecoveryRole};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

#[derive(Default, Deserialize)]
pub(super) struct TargetCapabilities {
    #[serde(default)]
    pub(super) boundary_reload_v1: bool,
    #[serde(default)]
    pub(super) blocking_card_handoff_v1: bool,
}

pub(super) async fn target_capabilities(path: &std::path::Path) -> TargetCapabilities {
    let Ok(output) = tokio::process::Command::new(path)
        .args(["version", "--json"])
        .kill_on_drop(true)
        .output()
        .await
    else {
        return TargetCapabilities::default();
    };
    if !output.status.success() {
        return TargetCapabilities::default();
    }
    match serde_json::from_slice(&output.stdout) {
        Ok(capabilities) => capabilities,
        Err(error) => {
            crate::logging::warn(&format!("Cannot read reload target capabilities: {error}"));
            TargetCapabilities::default()
        }
    }
}

#[derive(Serialize, Deserialize)]
struct ParkedTurn {
    session_id: String,
    headless: bool,
    unstarted: Vec<String>,
}

fn path(reload_id: &str) -> Result<PathBuf> {
    ensure!(
        !reload_id.is_empty()
            && reload_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
        "invalid reload ID"
    );
    Ok(crate::storage::jcode_dir()?
        .join("boundary-handoff")
        .join(format!("{reload_id}.json")))
}

pub(super) struct Handoff(PathBuf);

impl Drop for Handoff {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.0) {
            crate::logging::warn(&format!(
                "Cannot remove uncommitted boundary manifest: {error}"
            ));
        }
    }
}

pub(super) fn stage(
    reload_id: &str,
    parked: BTreeMap<String, Vec<String>>,
    members: &HashMap<String, SwarmMember>,
) -> Result<Option<Handoff>> {
    if parked.is_empty() {
        return Ok(None);
    }
    let turns: Vec<_> = parked
        .into_iter()
        .map(|(session_id, unstarted)| ParkedTurn {
            headless: members
                .get(&session_id)
                .is_some_and(|member| member.is_headless),
            session_id,
            unstarted,
        })
        .collect();
    let path = path(reload_id)?;
    crate::storage::write_json_secret(&path, &turns)?;
    super::reload_trace::record_value(
        reload_id,
        "boundary_handoff_saved",
        serde_json::json!({ "turns": turns }),
    );
    Ok(Some(Handoff(path)))
}

pub(super) fn recover() -> Result<()> {
    let identity =
        jcode_build_support::runtime_generation::serving_identity(jcode_build_meta::git_hash())?;
    let Some(reload_id) = identity.reload_id.as_deref() else {
        return Ok(());
    };
    crate::tool::interactive::restore_open_cards(reload_id)?;
    let path = path(reload_id)?;
    let Some(turns) = crate::rollout_journal::load_json::<Vec<ParkedTurn>>(&path)? else {
        return Ok(());
    };
    for turn in turns {
        let role = if turn.headless {
            ReloadRecoveryRole::Headless
        } else {
            ReloadRecoveryRole::InterruptedPeer
        };
        reload_recovery::persist_boundary_intent(
            reload_id,
            &turn.session_id,
            role,
            turn.unstarted,
        )?;
    }
    std::fs::remove_file(path)?;
    Ok(())
}
