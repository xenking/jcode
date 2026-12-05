use super::*;

impl BridgeState {
    pub(super) fn enrich_session_list_swarm(
        sessions: &mut Vec<SessionInfo>,
        archive: &ArchiveState,
    ) {
        jcode_harness_api::enrich_sessions_from_local_swarm_state(sessions);
        let mut known: std::collections::HashSet<_> =
            sessions.iter().map(|row| row.session_id.clone()).collect();
        // A bounded page can contain a recent worker without its older spawner.
        // Include that lineage without scanning or returning unrelated history.
        let mut index = 0;
        while index < sessions.len() {
            let session = &mut sessions[index];
            index += 1;
            if session.parent_session_id.is_none()
                && let Some(record) = Self::resolve_session_metadata(&session.session_id)
            {
                session.parent_session_id =
                    record.swarm_parent(&session.session_id).map(str::to_owned);
                if session.spawn_grant.is_none() {
                    session.spawn_grant = record.spawn_grant;
                }
                if session.parent_session_id.is_some() {
                    let context = session.context.get_or_insert_with(Default::default);
                    context
                        .activity
                        .get_or_insert(jcode_harness_api::SessionCatalogActivity {
                            origin: jcode_harness_api::SessionOrigin::Agent,
                            last_agent_activity_at_ms: None,
                            last_message_at_ms: None,
                        })
                        .origin = jcode_harness_api::SessionOrigin::Agent;
                }
            }
            let Some(parent) = session
                .parent_session_id
                .as_ref()
                .filter(|id| known.insert((*id).clone()))
            else {
                continue;
            };
            let Some(record) =
                Self::resolve_session_metadata(parent).filter(|record| !record.hidden)
            else {
                continue;
            };
            let archived_at_ms = archive.sessions.get(parent).copied();
            let row = SessionInfo {
                session_id: parent.clone(),
                working_dir: record.working_dir.clone(),
                title: record.display_title(),
                status: "idle".into(),
                saved: record.saved,
                save_label: record.save_label(),
                transcript_bytes: Self::transcript_bytes(parent),
                updated_at_ms: Self::session_modified_ms(parent).map(|ms| ms as i64),
                parent_session_id: record.swarm_parent(parent).map(str::to_owned),
                archived: archived_at_ms.is_some(),
                archived_at_ms,
                user_connected: false,
                agent_label: None,
                edit_stats: None,
                context: None,
                spawn_grant: record.spawn_grant,
                swarm_status: None,
                last_active_at_ms: record.last_active_at_ms,
            };
            sessions.push(row);
        }
    }
}
