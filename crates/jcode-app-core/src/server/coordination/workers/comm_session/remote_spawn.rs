//! The spawn tool's remote placement branch: validate the caller and hand
//! the placement to the federation spawn module.

use jcode_federation_types::budget::Envelope;

use super::*;

pub(super) struct RemoteSpawn {
    pub placement: crate::protocol::SpawnPlacement,
    pub label: String,
    pub prompt: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub grant: Option<SpawnGrant>,
    pub isolation: Option<WorkerIsolation>,
    pub max_children: Option<u16>,
}

fn envelope_from_grant(grant: Option<&SpawnGrant>) -> Envelope {
    let Some(limits) = grant.map(|grant| grant.limits) else {
        return Envelope::ZERO;
    };
    let requests = u64::from(limits.requests.unwrap_or(0));
    Envelope {
        requests,
        tool_calls: limits.tool_calls.unwrap_or(requests),
        runtime_quanta: limits.runtime_secs.unwrap_or(0),
        currency_micros: limits.cost_usd_milli.unwrap_or(0).saturating_mul(1000),
    }
}

pub(super) async fn spawn_remote_worker(
    req_session_id: &str,
    args: RemoteSpawn,
) -> anyhow::Result<String> {
    anyhow::ensure!(
        !crate::turn_activity::session_is_stopped(req_session_id),
        "Stopped sessions cannot spawn workers"
    );
    if let Some(grant) = &args.grant {
        if grant.tools.is_some()
            || !grant.exclude_tools.is_empty()
            || !grant.modes.is_empty()
            || grant.profile.is_some()
        {
            anyhow::bail!(
                "Remote spawn supports only numeric limits; tools, exclude_tools, modes and profile need a local placement."
            );
        }
        if grant.limits.runtime_secs.unwrap_or(0) != 0
            || grant.limits.cost_usd_milli.unwrap_or(0) != 0
        {
            anyhow::bail!(
                "Remote spawn enforces requests and tool_calls limits only; runtime_secs and cost_usd_milli are not available yet."
            );
        }
    }
    let prompt = args
        .prompt
        .filter(|prompt| !prompt.trim().is_empty())
        .unwrap_or_else(|| args.label.clone());
    let budget = envelope_from_grant(args.grant.as_ref());
    crate::server::harness_listener::federation::spawn::spawn_remote(
        req_session_id,
        &args.placement.peer,
        args.placement.workspace,
        &args.label,
        &prompt,
        args.model,
        args.effort,
        budget,
        args.isolation,
        args.max_children,
    )
    .await
}
