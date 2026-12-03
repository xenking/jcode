use super::{HashMap, RwLock, Session, SwarmMember, depth_approval::DepthApproval, granted_tools};
use crate::config::AgentsConfig;
use crate::server::{member_consumes_swarm_capacity, swarm_ancestry::swarm_ancestors};
use anyhow::{Result, anyhow, ensure};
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
    member
        .runtime
        .spawn_grant
        .as_ref()
        .and_then(|grant| grant.spawn.as_ref())
        .is_some_and(|rights| rights.depth > 0)
}

/// A worker does not become a root merely because its report-back edge was lost.
pub(super) fn was_spawned(session_id: &str) -> bool {
    Session::load_startup_stub(session_id).is_ok_and(|session| session.is_swarm_worker())
}

pub(super) async fn admit(
    session_id: &str,
    members: &RwLock<HashMap<String, SwarmMember>>,
    config: &AgentsConfig,
    request: Option<SpawnGrant>,
    profile: Option<String>,
    cwd: Option<&std::path::Path>,
    prepared: &crate::server::premium_spawn::PreparedSwarmWorker,
) -> Result<Option<SpawnGrant>> {
    let (parent, ancestry_depth, committed, agents_at_level, is_headless) = {
        let members = members.read().await;
        let depth = swarm_ancestors(&members, session_id).len();
        let level_population = config.nesting.as_ref().map_or(0, |_| {
            let ancestry = swarm_ancestors(&members, session_id);
            let root = ancestry.last().map_or(session_id, String::as_str);
            members
                .values()
                .filter(|member| member_consumes_swarm_capacity(member))
                .filter(|member| {
                    let chain = swarm_ancestors(&members, &member.session_id);
                    chain.len() == depth + 1 && chain.last().is_some_and(|owner| owner == root)
                })
                .count()
        });
        (
            members
                .get(session_id)
                .and_then(|m| m.runtime.spawn_grant.clone()),
            depth,
            committed_slots(&members, session_id, MAX_SWARM_DEPTH),
            level_population,
            members
                .get(session_id)
                .is_none_or(|member| member.is_headless),
        )
    };
    let root = parent.is_none() && ancestry_depth == 0 && !was_spawned(session_id);
    if root && request.is_none() && config.nesting.is_none() {
        return Ok(None);
    }
    let parent_depth = u8::try_from(ancestry_depth).unwrap_or(u8::MAX);
    let approval = if root {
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
    let rights = if root {
        Some(&root_rights)
    } else {
        parent.as_ref().and_then(|grant| grant.spawn.as_ref())
    };
    let level = config
        .nesting
        .as_ref()
        .map(|policy| policy.policy_at(parent_depth.saturating_add(1)))
        .unwrap_or_default();
    if let Some(max_agents) = level.max_agents {
        ensure!(
            agents_at_level < usize::from(max_agents),
            "spawn level {} reached its cap of {max_agents} agents",
            parent_depth.saturating_add(1)
        );
    }
    let mut request = request.unwrap_or_default();
    request.profile = profile;
    request.modes = crate::session::resolve_spawn_modes(&request.modes, cwd)?;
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
    let limits = level_limits(
        &level,
        parent
            .as_ref()
            .map_or_else(SpawnLimits::default, |grant| grant.limits),
    )?;
    let mut effective = SpawnAuthority {
        rights,
        remaining_depth: MAX_SWARM_DEPTH.saturating_sub(parent_depth),
        remaining_slots: rights.map_or(0, |rights| {
            usize::from(rights.max_agents).saturating_sub(committed)
        }),
        limits,
    }
    .narrow(request, |tool| {
        crate::tool::can_delegate_tool(&selection, tool)
    })?;
    granted_tools::freeze_selection(&mut effective, selection);
    let route = prepared
        .provider_key
        .as_deref()
        .unwrap_or_else(|| prepared.provider.name());
    let allowed_models = rights.map_or(&[][..], |rights| rights.models.as_slice());
    if !route_allowed(allowed_models, route, &prepared.model)
        || !route_allowed(
            level.models.as_deref().unwrap_or_default(),
            route,
            &prepared.model,
        )
    {
        return Err(GrantError::Model(format!("{route}:{}", prepared.model)).into());
    }
    if let Some(cap) = level.effort_cap.as_deref() {
        let cap_rank = jcode_provider_core::reasoning_effort_rank(cap)
            .ok_or_else(|| anyhow!("invalid nesting effort cap `{cap}`"))?;
        let actual_rank = prepared
            .effort
            .as_deref()
            .and_then(jcode_provider_core::reasoning_effort_rank);
        ensure!(
            actual_rank.is_some_and(|rank| rank <= cap_rank),
            "worker effort exceeds nesting cap `{cap}`"
        );
    }
    if let Some(approval) = approval {
        approval
            .authorize(session_id, is_headless, config.nesting.as_ref())
            .await?;
    }
    Ok(Some(effective))
}

fn global_slots(config: &AgentsConfig) -> usize {
    match config.swarm_max_concurrent_agents {
        0 => MAX_SWARM_MEMBERS - 1,
        limit => limit.min(MAX_SWARM_MEMBERS - 1),
    }
}

/// Reserve each live direct child's full delegation, without double-counting
/// its descendants. A terminal member still accounts for its live descendants.
fn committed_slots(members: &HashMap<String, SwarmMember>, parent: &str, depth: u8) -> usize {
    if depth == 0 {
        return 0;
    }
    members
        .values()
        .filter(|child| child.report_back_to_session_id.as_deref() == Some(parent))
        .map(|child| {
            let descendants = committed_slots(members, &child.session_id, depth - 1);
            if member_consumes_swarm_capacity(child) {
                let reserved = child
                    .runtime
                    .spawn_grant
                    .as_ref()
                    .and_then(|grant| grant.spawn.as_ref())
                    .map_or(0, |rights| usize::from(rights.max_agents));
                1 + descendants.max(reserved)
            } else {
                descendants
            }
        })
        .sum()
}

fn route_allowed(allowed: &[String], route: &str, model: &str) -> bool {
    let model = model.split_once('@').map_or(model, |(model, _)| model);
    allowed.is_empty()
        || allowed
            .iter()
            .any(|entry| match entry.trim().split_once(':') {
                Some((provider, allowed_model)) => {
                    allowed_model == model
                        && (route == provider
                            || route
                                .strip_prefix(provider)
                                .is_some_and(|suffix| suffix.starts_with('-')))
                }
                None => entry.trim() == model,
            })
}

fn level_limits(level: &crate::config::NestingLevel, parent: SpawnLimits) -> Result<SpawnLimits> {
    let cost = level.cost_usd.unwrap_or(0.0);
    ensure!(
        cost.is_finite() && cost >= 0.0 && cost * 1000.0 < u64::MAX as f64,
        "invalid nesting cost_usd"
    );
    Ok(SpawnLimits {
        requests: lower(parent.requests, level.requests.filter(|limit| *limit > 0)),
        runtime_secs: lower(
            parent.runtime_secs,
            level.runtime_secs.filter(|limit| *limit > 0),
        ),
        cost_usd_milli: lower(
            parent.cost_usd_milli,
            (cost > 0.0).then_some((cost * 1000.0).floor() as u64),
        ),
        context_tokens: lower(
            parent.context_tokens,
            level.context_tokens.filter(|limit| *limit > 0),
        ),
    })
}

fn lower<T: Ord>(parent: Option<T>, level: Option<T>) -> Option<T> {
    match (parent, level) {
        (Some(parent), Some(level)) => Some(parent.min(level)),
        (parent, level) => parent.or(level),
    }
}
