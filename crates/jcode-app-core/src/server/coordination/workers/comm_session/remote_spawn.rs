//! The spawn tool's remote placement branch: validate the caller, resolve a
//! placement against the hosting daemon's offers, admit the grant, and hand
//! the placement to the federation spawn module.

use futures::future::BoxFuture;
use jcode_federation_types::budget::Envelope;
use jcode_federation_types::offers::ResolvedPlacement;
use jcode_federation_types::spawn::SpawnRefusalKind;
use jcode_session_types::SpawnLimits;

use super::*;
use crate::server::harness_listener::federation::offers::{GrantConstraints, PlacementRequest};
use crate::server::harness_listener::federation::spawn::{
    AdmittedRemote, REMOTE_BUDGET_REQUIRED, RemoteAdmission, SpawnFailure,
};

pub(super) struct RemoteSpawn {
    pub placement: crate::protocol::SpawnPlacement,
    pub lane_id: Option<String>,
    pub label: String,
    pub prompt: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub grant: Option<SpawnGrant>,
    pub profile: Option<String>,
    pub isolation: Option<WorkerIsolation>,
}

fn envelope_from_grant(grant: Option<&SpawnGrant>) -> Envelope {
    let Some(limits) = grant.map(|grant| grant.limits) else {
        return Envelope::ZERO;
    };
    let requests = u64::from(limits.requests.unwrap_or(0));
    Envelope {
        requests,
        tool_calls: limits.tool_calls.unwrap_or(requests),
        runtime_quanta: 0,
        currency_micros: 0,
    }
}

struct GrantAdmission {
    session_id: String,
    members: Arc<RwLock<HashMap<String, SwarmMember>>>,
    requested: Option<SpawnGrant>,
    profile: Option<String>,
}

impl RemoteAdmission for GrantAdmission {
    fn admit<'a>(
        &'a self,
        placement: &'a ResolvedPlacement,
    ) -> BoxFuture<'a, Result<AdmittedRemote, SpawnFailure>> {
        Box::pin(async move {
            let grant = admit_remote_grant(
                &self.session_id,
                &self.members,
                self.requested.clone(),
                self.profile.clone(),
                placement,
            )
            .await
            .map_err(admission_failure)?;
            let admitted = admitted_from_grant(grant.as_ref());
            let tools = grant
                .as_ref()
                .map(|effective| restrict_placement_tools(&placement.tools, effective));
            Ok(AdmittedRemote { tools, ..admitted })
        })
    }
}

pub(super) fn admitted_from_grant(grant: Option<&SpawnGrant>) -> AdmittedRemote {
    let Some(grant) = grant else {
        return AdmittedRemote {
            runtime_secs: None,
            budget: None,
            tools: None,
        };
    };
    let requests = u64::from(grant.limits.requests.unwrap_or(0));
    AdmittedRemote {
        runtime_secs: grant.limits.runtime_secs,
        budget: Some(Envelope {
            requests,
            tool_calls: grant.limits.tool_calls.unwrap_or(requests),
            runtime_quanta: 0,
            currency_micros: 0,
        }),
        tools: None,
    }
}

pub(super) fn restrict_placement_tools(tools: &[String], grant: &SpawnGrant) -> Vec<String> {
    tools
        .iter()
        .filter(|name| {
            let allowed = grant.tools.as_ref().is_none_or(|allowed| {
                allowed
                    .iter()
                    .any(|selector| crate::tool::tool_selector_covers(selector, name))
            });
            let denied = grant
                .exclude_tools
                .iter()
                .any(|selector| crate::tool::tool_selector_covers(selector, name));
            allowed && !denied
        })
        .cloned()
        .collect()
}

fn admission_failure(error: anyhow::Error) -> SpawnFailure {
    SpawnFailure::new(SpawnRefusalKind::Unsupported, format!("{error:#}"))
}

pub(super) async fn admit_remote_grant(
    session_id: &str,
    members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    requested: Option<SpawnGrant>,
    profile: Option<String>,
    placement: &ResolvedPlacement,
) -> anyhow::Result<Option<SpawnGrant>> {
    let agents_config = crate::config::config().agents.clone();
    let target = grants::GrantTarget::for_placement(placement);
    let remote_seats =
        crate::server::harness_listener::federation::spawn::live_remote_seat_counts();
    let grant = grants::admit(
        session_id,
        members,
        &agents_config,
        requested,
        profile,
        &target,
        &remote_seats,
    )
    .await?;
    if let Some(effective) = &grant {
        refuse_unenforced_remote_caps(&effective.limits)?;
    }
    Ok(grant)
}

async fn remote_constraints(
    req_session_id: &str,
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
) -> anyhow::Result<GrantConstraints> {
    let grants: Vec<SpawnGrant> = {
        let members = swarm_members.read().await;
        let ancestors = crate::server::swarm_ancestry::swarm_ancestors(&members, req_session_id);
        std::iter::once(req_session_id.to_owned())
            .chain(ancestors)
            .filter_map(|session| {
                members
                    .get(&session)
                    .and_then(|member| member.runtime.spawn_grant.clone())
            })
            .collect()
    };
    GrantConstraints::from_grants(grants.iter())
}

pub(super) async fn spawn_remote_worker(
    req_session_id: &str,
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    args: RemoteSpawn,
) -> anyhow::Result<String> {
    if let Some(lane) = args.lane_id.as_deref() {
        anyhow::bail!(
            "Remote spawn does not support todo lane tasks (lane \"{lane}\"); spawn without a lane or use a local placement."
        );
    }
    anyhow::ensure!(
        !crate::turn_activity::session_is_stopped(req_session_id),
        "Stopped sessions cannot spawn workers"
    );
    let unusable_limits = args.profile.is_some()
        || args.grant.as_ref().is_some_and(|grant| {
            grant.tools.is_some()
                || !grant.exclude_tools.is_empty()
                || !grant.modes.is_empty()
                || grant.profile.is_some()
        });
    if unusable_limits {
        anyhow::bail!(
            "Remote spawn supports only numeric limits; tools, exclude_tools, modes and profile need a local placement."
        );
    }
    if let Some(requested) = &args.grant {
        refuse_unenforced_remote_caps(&requested.limits)?;
    }
    let requested_limits = match &args.grant {
        Some(requested) => requested.limits,
        None => SpawnLimits::default(),
    };
    refuse_missing_requests(&requested_limits)?;
    let prompt = args
        .prompt
        .filter(|prompt| !prompt.trim().is_empty())
        .unwrap_or_else(|| args.label.clone());
    let budget = envelope_from_grant(args.grant.as_ref());
    let constraints = remote_constraints(req_session_id, swarm_members).await?;
    let admission = Arc::new(GrantAdmission {
        session_id: req_session_id.to_owned(),
        members: Arc::clone(swarm_members),
        requested: args.grant,
        profile: args.profile,
    });
    let request = PlacementRequest {
        model: args.model,
        effort: args.effort,
        required_tools: Vec::new(),
        optional_tools: Vec::new(),
    };
    let agents = crate::config::config().agents.clone();
    let owner = crate::server::harness_listener::federation::offers::OwnerPolicy::from_config()
        .map_err(|detail| anyhow::anyhow!("R host policy: {detail}"))?;
    crate::server::harness_listener::federation::spawn::spawn_remote(
        req_session_id,
        &args.placement.peer,
        args.placement.workspace,
        &args.label,
        &prompt,
        request,
        constraints,
        agents,
        owner,
        budget,
        args.isolation,
        admission,
    )
    .await
}

pub(super) fn refuse_unenforced_remote_caps(limits: &SpawnLimits) -> anyhow::Result<()> {
    let cap = if limits.context_tokens.unwrap_or(0) != 0 {
        "context_tokens"
    } else if limits.cost_usd_milli.unwrap_or(0) != 0 {
        "cost_usd_milli"
    } else {
        return Ok(());
    };
    anyhow::bail!(
        "Remote spawn enforces requests, tool_calls and runtime_secs limits only; {cap} is not available yet."
    )
}

fn refuse_missing_requests(limits: &SpawnLimits) -> anyhow::Result<()> {
    if limits.requests.unwrap_or(0) == 0 {
        anyhow::bail!(REMOTE_BUDGET_REQUIRED);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn remote_spawn_rejects_todo_lane_tasks_before_admission() {
        let members = Arc::new(RwLock::new(HashMap::new()));
        let error = spawn_remote_worker(
            "session_root",
            &members,
            RemoteSpawn {
                placement: crate::protocol::SpawnPlacement {
                    peer: "ai-core".into(),
                    workspace: None,
                },
                lane_id: Some("lane-1".into()),
                label: "fox".into(),
                prompt: None,
                model: None,
                effort: None,
                grant: None,
                profile: None,
                isolation: None,
            },
        )
        .await
        .expect_err("a remote spawn cannot carry a todo lane");
        assert!(error.to_string().contains("todo lane"), "{error:#}");
    }
}
