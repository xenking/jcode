use super::{Arc, HashMap, HashSet, RwLock, Session, SwarmMember, broadcast_swarm_status, grants};
use anyhow::{Context, Result, ensure};
use jcode_base::worker_budget;
use jcode_config_types::AgentsConfig;
use jcode_session_types::budget::BudgetRequest;
use jcode_session_types::{SpawnGrant, SpawnGrantEdit, SpawnLimits, SpawnRights};
use jcode_swarm_core::MAX_SWARM_DEPTH;

use crate::server::{member_consumes_swarm_capacity, swarm_ancestry::swarm_ancestors};

pub(in crate::server) async fn set(
    owner: &str,
    target: &str,
    mut edit: SpawnGrantEdit,
    members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    swarms: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
) -> Result<Option<BudgetRequest>> {
    let swarm_id = members
        .read()
        .await
        .get(owner)
        .and_then(|member| member.swarm_id.clone())
        .context("The attached session is not in a live swarm")?;
    let admission = super::spawn_admission_lock(&swarm_id);
    let _guard = admission
        .try_lock()
        .context("A worker is being admitted. Try again after it starts.")?;
    let resolved = {
        let members = members.read().await;
        let target_member = members
            .get(target)
            .filter(|member| member.swarm_id.as_deref() == Some(swarm_id.as_str()))
            .filter(|member| member_consumes_swarm_capacity(member))
            .context("The target is not a live member of this swarm")?;
        let ancestors = swarm_ancestors(&members, target);
        ensure!(
            owner == target || ancestors.iter().any(|ancestor| ancestor == owner),
            "You can only change the attached session or its descendants"
        );
        let config = &crate::config::config().agents;
        validate_rights(&mut edit.rights, ancestors.len(), config)?;
        let worker = if !ancestors.is_empty()
            || target_member.runtime.spawn_grant.is_some()
            || grants::was_spawned(target)
        {
            let session = Session::load_startup_stub(target)?;
            Some((
                session
                    .spawn_grant()
                    .map_or_else(SpawnLimits::default, |grant| grant.limits),
                session.created_at().timestamp(),
            ))
        } else {
            None
        };
        worker_budget::set_spawn_grant(target, edit, worker)?
    };
    broadcast_swarm_status(&swarm_id, members, swarms).await;
    Ok(resolved)
}

fn validate_rights(rights: &mut SpawnRights, ancestry: usize, config: &AgentsConfig) -> Result<()> {
    let configured = config
        .nesting
        .as_ref()
        .map_or(1, |nesting| nesting.max_depth);
    let depth = configured
        .min(MAX_SWARM_DEPTH)
        .saturating_sub(u8::try_from(ancestry).unwrap_or(u8::MAX));
    ensure!(
        rights.depth <= depth,
        "Depth cannot exceed {depth} for this session"
    );
    let slots = grants::global_slots(config);
    ensure!(
        usize::from(rights.max_agents) <= slots,
        "Agent cap cannot exceed {slots}"
    );
    for names in [&mut rights.models, &mut rights.profiles] {
        names.retain(|name| !name.trim().is_empty());
        names
            .iter_mut()
            .for_each(|name| *name = name.trim().to_owned());
        names.sort_unstable();
        names.dedup();
    }
    Ok(())
}

/// Live grant state of `sessions`, read on one ledger connection. Blocking:
/// call it before taking a lock that others wait on. A session that could not
/// be read is left out, and `snapshot` falls back to its stored grant.
pub(in crate::server) fn load_states(
    sessions: impl IntoIterator<Item = String>,
) -> HashMap<String, worker_budget::SpawnGrantState> {
    let sessions: Vec<String> = sessions.into_iter().collect();
    let loaded = match worker_budget::spawn_grant_states(sessions.iter().map(String::as_str)) {
        Ok(loaded) => loaded,
        Err(error) => {
            crate::logging::warn(&format!("Could not load live spawn grants: {error}"));
            return HashMap::new();
        }
    };
    loaded
        .into_iter()
        .filter_map(|(session, state)| match state {
            Ok(state) => Some((session, state)),
            Err(error) => {
                crate::logging::warn(&format!("Could not load live spawn grant: {error}"));
                None
            }
        })
        .collect()
}

pub(in crate::server) fn snapshot(
    member: &SwarmMember,
    states: &HashMap<String, worker_budget::SpawnGrantState>,
) -> Option<SpawnGrant> {
    let clean_root =
        member.report_back_to_session_id.is_none() && member.runtime.spawn_grant.is_none();
    let mut grant = match &member.runtime.spawn_grant {
        Some(grant) => grant.clone(),
        None => SpawnGrant::default(),
    };
    let Some((owner, limits)) = states.get(&member.session_id).cloned() else {
        return member.runtime.spawn_grant.clone();
    };
    if let Some(edit) = owner {
        grant.spawn = Some(edit.rights);
        if clean_root {
            grant.limits.tool_calls = edit.tool_calls;
            grant.limits.runtime_secs = edit.runtime_secs;
        } else if let Some(limits) = limits {
            grant.limits = limits;
        }
    } else if clean_root {
        let config = crate::config::config();
        let depth = super::depth_approval::DepthApproval::check(
            &member.session_id,
            config.agents.nesting.as_ref(),
            1,
        )
        .map_or(0, |approval| approval.depth);
        grant.spawn = Some(SpawnRights {
            depth,
            max_agents: grants::global_slots(&config.agents) as u16,
            profiles: vec![],
            models: config.agents.spawn_allowed_models.clone(),
        });
        grant.limits = config.worker_budget().initial();
    } else if let Some(limits) = limits {
        grant.limits = limits;
    }
    Some(grant)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_cannot_override_the_host_depth_or_agent_cap() {
        let config = AgentsConfig {
            swarm_max_concurrent_agents: 4,
            ..Default::default()
        };
        let mut rights = SpawnRights {
            depth: 2,
            max_agents: 4,
            profiles: vec![],
            models: vec![],
        };
        assert!(validate_rights(&mut rights, 0, &config).is_err());
        rights.depth = 1;
        assert!(validate_rights(&mut rights, 1, &config).is_err());
        assert!(validate_rights(&mut rights, 0, &config).is_ok());
        rights.max_agents = 5;
        assert!(validate_rights(&mut rights, 0, &config).is_err());
    }
}
