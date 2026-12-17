//! `comm_list_models`: model routes available for spawning swarm agents.

use super::{Arc, Provider, ServerEvent, SessionAgents};
use super::{resolve_coordinator_spawn_identity, session_swarm_model};

/// Report the model routes available for spawning swarm agents, plus the
/// requester's current model and any `agents.swarm_model` config pin.
/// Read-only, so it needs no coordinator check or mutation dedup.
pub(in crate::server) async fn handle_comm_list_models(
    id: u64,
    req_session_id: &str,
    sessions: &SessionAgents,
    provider_template: &Arc<dyn Provider>,
    send_event: impl FnOnce(ServerEvent),
) {
    let template_offers =
        || crate::provider::model_subset::offered_routes(provider_template.model_routes());
    if req_session_id.is_empty() {
        let mut model_routes = template_offers();
        crate::model_usage::enrich_routes(&mut model_routes);
        send_event(ServerEvent::CommListModelsResponse {
            id,
            current_model: Some(provider_template.model()),
            configured_swarm_model: None,
            model_routes,
        });
        return;
    }
    let coordinator = resolve_coordinator_spawn_identity(req_session_id, sessions).await;
    let agent = {
        let agent_sessions = sessions.snapshot().await;
        agent_sessions.get(req_session_id).cloned()
    };
    let model_routes = match agent.as_ref().and_then(|agent| agent.try_lock().ok()) {
        Some(agent_guard) => agent_guard.model_routes(),
        None => template_offers(),
    };
    send_event(ServerEvent::CommListModelsResponse {
        id,
        current_model: coordinator.model,
        configured_swarm_model: session_swarm_model(
            req_session_id,
            sessions,
            crate::config::Config::load().agents.swarm_model,
        )
        .await,
        model_routes,
    });
}
