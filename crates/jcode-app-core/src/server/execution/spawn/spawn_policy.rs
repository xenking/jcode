use crate::config::SwarmSpawnMode;

/// Spawn effort policy is owned by the agent layer (`provider::spawn_model_policy`)
/// because a swarm worker retune resolves effort through the same chain.
pub(in crate::server) use crate::agent::provider::spawn_model_policy::{
    DEFAULT_SWARM_WORKER_EFFORT, resolve_swarm_spawn_effort,
};

pub(super) fn stopped_spawn_message(worker: &str) -> Option<String> {
    crate::turn_activity::session_is_stopped(worker).then(|| stopped_spawn_detail(worker))
}

pub(super) fn stopped_spawn_detail(worker: &str) -> String {
    format!(
        "Worker '{worker}' for this spawn is stopped. Resume it explicitly to keep its context, or use a new lane label."
    )
}

/// Spawn mode for one swarm spawn. An explicit per-call mode wins, except
/// `auto`: a model passing `auto` expresses no preference, so the user's
/// configured `agents.swarm_spawn_mode` (inline by default) decides. Without
/// this, `auto` tried a visible window first and, from terminals jcode cannot
/// target (VS Code, Cursor), opened a separate terminal app instead of the
/// inline gallery the user configured. Configuring `auto` still works.
pub(in crate::server) fn resolve_swarm_spawn_mode(
    requested: Option<SwarmSpawnMode>,
    configured: SwarmSpawnMode,
) -> SwarmSpawnMode {
    match requested {
        Some(SwarmSpawnMode::Auto) | None => configured,
        Some(mode) => mode,
    }
}

pub(in crate::server) fn is_inherit_sentinel(model: &str) -> bool {
    let trimmed = model.trim();
    trimmed.eq_ignore_ascii_case("inherit") || trimmed.eq_ignore_ascii_case("coordinator")
}
