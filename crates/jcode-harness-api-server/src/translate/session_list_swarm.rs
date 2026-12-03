use super::*;

impl BridgeState {
    pub(super) fn enrich_session_list_swarm(sessions: &mut [SessionInfo]) {
        jcode_harness_api::enrich_sessions_from_local_swarm_state(sessions);
        // A durable swarm snapshot can omit older workers. Their own
        // session records still distinguish workers from ordinary forks.
        for session in sessions
            .iter_mut()
            .filter(|session| session.parent_session_id.is_none())
        {
            let Some(record) = Self::resolve_session_metadata(&session.session_id) else {
                continue;
            };
            if session.spawn_grant.is_none() {
                session.spawn_grant = record.spawn_grant;
            }
            if !record.is_debug || record.hidden {
                continue;
            }
            let Some(parent) = record
                .parent_id
                .filter(|parent| !parent.trim().is_empty() && parent != &session.session_id)
            else {
                continue;
            };
            session.parent_session_id = Some(parent);
            let context = session.context.get_or_insert_with(Default::default);
            let activity =
                context
                    .activity
                    .get_or_insert(jcode_harness_api::SessionCatalogActivity {
                        origin: jcode_harness_api::SessionOrigin::Agent,
                        last_agent_activity_at_ms: None,
                        last_message_at_ms: None,
                    });
            activity.origin = jcode_harness_api::SessionOrigin::Agent;
        }
    }
}
