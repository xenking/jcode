use super::{HashMap, RwLock, Session, SwarmMember, depth_approval::DepthApproval, granted_tools};
use crate::agent::provider::spawn_model_policy;
use crate::config::AgentsConfig;
use crate::server::{member_consumes_swarm_capacity, swarm_ancestry::swarm_ancestors};
use anyhow::{Result, ensure};
use jcode_config_types::NestingLevel;
use jcode_session_types::{SpawnGrant, SpawnLimits, SpawnRights};
use jcode_swarm_core::{GrantError, MAX_SWARM_DEPTH, MAX_SWARM_MEMBERS, SpawnAuthority};

pub(super) fn requested_profile(
    legacy: Option<String>,
    grant: Option<&SpawnGrant>,
) -> Result<Option<String>> {
    let profile = grant.and_then(|grant| grant.profile.as_ref());
    if let (Some(legacy), Some(profile)) = (legacy.as_deref(), profile) {
        ensure!(
            legacy.trim() == profile.trim(),
            "profile conflicts with grant.profile"
        );
    }
    Ok(profile.cloned().or(legacy))
}

pub(super) fn holds_spawn_right(member: &SwarmMember) -> bool {
    match jcode_base::worker_budget::spawn_grant_state(&member.session_id) {
        Ok((Some(edit), _)) => edit.rights.depth > 0 && edit.rights.max_agents > 0,
        Ok((None, _)) => member
            .runtime
            .spawn_grant
            .as_ref()
            .and_then(|grant| grant.spawn.as_ref())
            .is_some_and(|rights| rights.depth > 0),
        Err(_) => false,
    }
}

/// A worker does not become a root merely because its report-back edge was lost.
pub(super) fn was_spawned(session_id: &str) -> bool {
    Session::load_startup_stub(session_id).is_ok_and(|session| session.is_swarm_worker())
}

/// The route, model and effort a spawn grant is checked against. Local spawns
/// fill this from the resolved worker; remote spawns use the destination's
/// requested model without restoring it on the coordinator's provider.
pub(super) struct GrantTarget {
    pub(super) route: String,
    pub(super) model: String,
    pub(super) effort: Option<String>,
}

impl GrantTarget {
    pub(super) fn from_prepared(
        prepared: &crate::server::premium_spawn::PreparedSwarmWorker,
    ) -> Self {
        Self {
            route: prepared
                .provider_key
                .clone()
                .unwrap_or_else(|| prepared.provider.name().to_string()),
            model: prepared.model.clone(),
            effort: prepared.effort.clone(),
        }
    }

    pub(super) fn for_remote(
        provider: &dyn crate::provider::Provider,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Self {
        Self {
            route: provider.name().to_string(),
            model: model.map(str::to_owned).unwrap_or_else(|| provider.model()),
            effort: effort
                .map(str::to_owned)
                .or_else(|| provider.reasoning_effort()),
        }
    }
}

pub(super) async fn admit(
    session_id: &str,
    members: &RwLock<HashMap<String, SwarmMember>>,
    config: &AgentsConfig,
    request: Option<SpawnGrant>,
    profile: Option<String>,
    target: &GrantTarget,
    remote_seats: &HashMap<String, usize>,
) -> Result<Option<SpawnGrant>> {
    let (parent, ancestry_depth, committed, agents_at_level, is_headless) = {
        let members = members.read().await;
        let depth = swarm_ancestors(&members, session_id).len();
        let level_population = config.nesting.as_ref().map_or(0, |_| {
            let ancestry = swarm_ancestors(&members, session_id);
            let root = ancestry.last().map_or(session_id, String::as_str);
            let local = members
                .values()
                .filter(|member| member_consumes_swarm_capacity(member))
                .filter(|member| {
                    let chain = swarm_ancestors(&members, &member.session_id);
                    chain.len() == depth + 1 && chain.last().is_some_and(|owner| owner == root)
                })
                .count();
            let remote = remote_seats
                .iter()
                .filter(|(owner, _)| {
                    let chain = swarm_ancestors(&members, owner);
                    chain.len() == depth
                        && if owner.as_str() == session_id {
                            true
                        } else {
                            chain.last().is_some_and(|owner| owner == root)
                        }
                })
                .map(|(_, count)| *count)
                .sum::<usize>();
            local + remote
        });
        (
            members
                .get(session_id)
                .and_then(|m| m.runtime.spawn_grant.clone()),
            depth,
            committed_slots(&members, session_id, MAX_SWARM_DEPTH, remote_seats)?,
            level_population,
            members
                .get(session_id)
                .is_none_or(|member| member.is_headless),
        )
    };
    let root = parent.is_none() && ancestry_depth == 0 && !was_spawned(session_id);
    let (owner, worker_limits) = jcode_base::worker_budget::spawn_grant_state(session_id)?;
    let defaults = crate::config::config().worker_budget().initial();
    if root && owner.is_none() && request.is_none() && config.nesting.is_none() {
        return Ok(Some(SpawnGrant {
            limits: defaults,
            budget_only: true,
            ..Default::default()
        }));
    }
    let parent_depth = u8::try_from(ancestry_depth).unwrap_or(u8::MAX);
    let approval = if root && owner.is_none() {
        let requested = request
            .as_ref()
            .and_then(|grant| grant.spawn.as_ref())
            .map_or(1, |spawn| spawn.depth.saturating_add(1));
        Some(DepthApproval::check(
            session_id,
            config.nesting.as_ref(),
            requested,
        )?)
    } else {
        None
    };
    let root_rights = SpawnRights {
        depth: approval.as_ref().map_or(0, |approval| approval.depth),
        max_agents: u16::try_from(global_slots(config)).unwrap_or(u16::MAX),
        profiles: vec![],
        models: config.spawn_allowed_models.clone(),
    };
    let rights = if let Some(edit) = &owner {
        Some(&edit.rights)
    } else if root {
        Some(&root_rights)
    } else {
        parent.as_ref().and_then(|grant| grant.spawn.as_ref())
    };
    let level = config
        .nesting
        .as_ref()
        .map_or_else(NestingLevel::default, |policy| {
            policy.policy_at(parent_depth.saturating_add(1))
        });
    let level_number = parent_depth.saturating_add(1);
    match level.max_agents {
        Some(0) => {
            return Err(GrantError::LevelClosed {
                level: level_number,
            }
            .into());
        }
        Some(max_agents) if agents_at_level >= usize::from(max_agents) => {
            return Err(GrantError::LevelFull {
                level: level_number,
                max_agents,
            }
            .into());
        }
        _ => {}
    }
    let mut request = request.unwrap_or_default();
    request.profile = profile;
    if let Some(tools) = request.tools.as_mut() {
        granted_tools::normalize_selectors(tools);
    }
    granted_tools::normalize_selectors(&mut request.exclude_tools);
    let selection = granted_tools::spawner_tool_selection(session_id);
    if let Some(profiles) = level
        .profiles
        .as_ref()
        .filter(|profiles| !profiles.is_empty())
    {
        let name = request.profile.as_deref().unwrap_or("(default)");
        if !profiles.iter().any(|profile| profile == name) {
            return Err(GrantError::Profile(name.into()).into());
        }
    }
    let inherited = if root {
        owner
            .as_ref()
            .map_or_else(SpawnLimits::default, |edit| SpawnLimits {
                tool_calls: edit.tool_calls,
                runtime_secs: edit.runtime_secs,
                ..Default::default()
            })
    } else if let Some(limits) = worker_limits {
        limits
    } else {
        parent
            .as_ref()
            .map_or_else(SpawnLimits::default, |grant| grant.limits)
    };
    let limits = level_limits(&level, inherited)?;
    request.limits.tool_calls = request
        .limits
        .tool_calls
        .or(lower(limits.tool_calls, defaults.tool_calls));
    request.limits.runtime_secs = request
        .limits
        .runtime_secs
        .or(lower(limits.runtime_secs, defaults.runtime_secs));
    let mut effective = SpawnAuthority {
        rights,
        remaining_depth: if owner.is_some() {
            config
                .nesting
                .as_ref()
                .map_or(1, |policy| policy.max_depth)
                .min(MAX_SWARM_DEPTH)
        } else {
            MAX_SWARM_DEPTH
        }
        .saturating_sub(parent_depth),
        remaining_slots: rights.map_or(0, |rights| {
            usize::from(rights.max_agents)
                .min(global_slots(config))
                .saturating_sub(committed)
        }),
        limits,
    }
    .narrow(request, |tool| {
        crate::tool::can_delegate_tool(&selection, tool)
    })?;
    granted_tools::freeze_selection(&mut effective, selection);
    let route = target.route.as_str();
    let mut model_policy = parent.as_ref().map(|grant| grant.model_policy.clone());
    let admitted_models = parent
        .as_ref()
        .and_then(|grant| grant.spawn.as_ref())
        .map_or(&[][..], |rights| rights.models.as_slice());
    let owner_changed_models = owner.as_ref().is_some_and(|edit| {
        edit.rights.models.len() != admitted_models.len()
            || edit
                .rights
                .models
                .iter()
                .any(|model| !admitted_models.contains(model))
    });
    if owner_changed_models && let Some(policy) = &mut model_policy {
        policy.route_allowlists = config
            .nesting
            .as_ref()
            .into_iter()
            .flat_map(|nesting| {
                (1..=parent_depth).filter_map(|level| nesting.policy_at(level).models)
            })
            .filter(|models| !models.is_empty())
            .collect();
    }
    effective.model_policy = spawn_model_policy::narrow(
        model_policy.as_ref(),
        [
            rights.map_or(&[][..], |rights| rights.models.as_slice()),
            level.models.as_deref().unwrap_or(&[]),
            owner
                .as_ref()
                .map_or(&[], |_| config.spawn_allowed_models.as_slice()),
        ],
        level.effort_cap.as_deref(),
    )?;
    spawn_model_policy::check_route(&effective.model_policy, route, &target.model)
        .map_err(|_| GrantError::Model(format!("{route}:{}", target.model)))?;
    spawn_model_policy::check_effort(&effective.model_policy, target.effort.as_deref())?;
    if let Some(approval) = approval {
        approval
            .authorize(session_id, is_headless, config.nesting.as_ref())
            .await?;
    }
    Ok(Some(effective))
}

pub(super) fn global_slots(config: &AgentsConfig) -> usize {
    match config.swarm_max_concurrent_agents {
        0 => MAX_SWARM_MEMBERS - 1,
        limit => limit.min(MAX_SWARM_MEMBERS - 1),
    }
}

/// Reserve each live direct child's full delegation, without double-counting
/// its descendants. A terminal member still accounts for its live descendants.
fn committed_slots(
    members: &HashMap<String, SwarmMember>,
    parent: &str,
    depth: u8,
    remote_seats: &HashMap<String, usize>,
) -> Result<usize> {
    if depth == 0 {
        return Ok(0);
    }
    let local: usize = members
        .values()
        .filter(|child| child.report_back_to_session_id.as_deref() == Some(parent))
        .map(|child| {
            let descendants = committed_slots(members, &child.session_id, depth - 1, remote_seats)?;
            if member_consumes_swarm_capacity(child) {
                let original = child
                    .runtime
                    .spawn_grant
                    .as_ref()
                    .and_then(|grant| grant.spawn.as_ref());
                let (edit, _) = jcode_base::worker_budget::spawn_grant_state(&child.session_id)?;
                let edited = edit.map(|edit| edit.rights);
                let reserved = edited
                    .as_ref()
                    .or(original)
                    .filter(|rights| rights.depth > 0)
                    .map_or(0, |rights| usize::from(rights.max_agents));
                Ok(1 + descendants.max(reserved))
            } else {
                Ok(descendants)
            }
        })
        .collect::<Result<Vec<usize>>>()?
        .into_iter()
        .sum();
    Ok(local + remote_seats.get(parent).copied().unwrap_or(0))
}

/// The level's limits under the parent's: an omitted field adds no limit, and
/// zero is a limit like any other value.
fn level_limits(level: &NestingLevel, parent: SpawnLimits) -> Result<SpawnLimits> {
    let cost_usd_milli = level
        .cost_usd
        .map(|usd| {
            ensure!(
                usd.is_finite() && usd >= 0.0 && usd * 1000.0 < u64::MAX as f64,
                "invalid nesting cost_usd"
            );
            Ok((usd * 1000.0).floor() as u64)
        })
        .transpose()?;
    Ok(SpawnLimits {
        requests: lower(parent.requests, level.requests),
        tool_calls: lower(parent.tool_calls, level.tool_calls),
        runtime_secs: lower(parent.runtime_secs, level.runtime_secs),
        cost_usd_milli: lower(parent.cost_usd_milli, cost_usd_milli),
        context_tokens: lower(parent.context_tokens, level.context_tokens),
    })
}

fn lower<T: Ord>(parent: Option<T>, level: Option<T>) -> Option<T> {
    match (parent, level) {
        (Some(parent), Some(level)) => Some(parent.min(level)),
        (parent, level) => parent.or(level),
    }
}

#[cfg(test)]
#[path = "grants_tests.rs"]
mod tests;
