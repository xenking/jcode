//! The spawn tool's remote placement branch: validate the caller and hand
//! the placement to the federation spawn module.

use jcode_federation_types::budget::Envelope;

use super::*;

pub(super) struct RemoteSpawn {
    pub placement: crate::protocol::SpawnPlacement,
    pub lane_id: Option<String>,
    pub label: String,
    pub prompt: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub grant: Option<SpawnGrant>,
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

pub(super) async fn spawn_remote_worker(
    req_session_id: &str,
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
    if let Some(grant) = &args.grant
        && (grant.tools.is_some()
            || !grant.exclude_tools.is_empty()
            || !grant.modes.is_empty()
            || grant.profile.is_some())
    {
        anyhow::bail!(
            "Remote spawn supports only numeric limits; tools, exclude_tools, modes and profile need a local placement."
        );
    }
    let prompt = args
        .prompt
        .filter(|prompt| !prompt.trim().is_empty())
        .unwrap_or_else(|| args.label.clone());
    let budget = envelope_from_grant(args.grant.as_ref());
    let model_policy = args
        .grant
        .as_ref()
        .map(|grant| &grant.model_policy)
        .filter(|policy| !policy.is_empty())
        .map(|policy| jcode_federation_types::spawn::ModelPolicy {
            route_allowlists: policy.route_allowlists.clone(),
            effort_cap: policy.effort_cap.clone(),
        });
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
        model_policy,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn remote_spawn_rejects_todo_lane_tasks_before_admission() {
        let error = spawn_remote_worker(
            "session_root",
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
                isolation: None,
            },
        )
        .await
        .expect_err("a remote spawn cannot carry a todo lane");
        assert!(error.to_string().contains("todo lane"), "{error:#}");
    }
}
