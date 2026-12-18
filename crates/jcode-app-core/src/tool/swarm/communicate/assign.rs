use super::*;

pub(super) async fn spawn_assignment_session(
    ctx: &ToolContext,
    worker: &WorkerSpawn,
) -> Result<Spawned> {
    let spawn_request = Request::CommSpawn {
        grant: None,
        id: REQUEST_ID,
        session_id: ctx.session_id.clone(),
        working_dir: worker.working_dir.clone(),
        isolation: None,
        initial_message: None,
        request_nonce: Some(ctx.tool_call_id.clone()),
        spawn_mode: worker.spawn_mode.clone(),
        model: worker.model.clone(),
        // Worker effort is not agent-controlled: the server applies
        // `agents.swarm_effort` (default "low").
        effort: None,
        speed: None,
        label: None,
        lane_id: None,
        profile: worker.profile.clone(),
        placement: None,
    };

    match send_request(spawn_request).await {
        Ok(ServerEvent::CommSpawnResponse {
            new_session_id,
            approval_notes,
            ..
        }) if !new_session_id.is_empty() => Ok((new_session_id, approval_notes)),
        Ok(spawn_response) => {
            ensure_success(&spawn_response)?;
            Err(anyhow::anyhow!(
                "Spawn succeeded but new session ID was not returned."
            ))
        }
        Err(e) => Err(anyhow::anyhow!(
            "Failed to spawn agent for task assignment: {}",
            e
        )),
    }
}
