use super::*;

impl PersistedSessionMetadata {
    pub(super) fn swarm_parent(&self, session_id: &str) -> Option<&str> {
        self.parent_id.as_deref().filter(|parent| {
            (self.is_swarm_worker || self.is_debug)
                && !self.hidden
                && !parent.trim().is_empty()
                && *parent != session_id
        })
    }
}

impl BridgeState {
    /// Fill swarm ownership, then add the missing ancestors of listed workers.
    /// A bounded page can contain a recent worker without its older spawner.
    /// Each added ancestor resolves its own owner exactly like a listed row, so
    /// the lineage does not depend on where the page ends. An archived
    /// ancestor stays out unless the caller asked for archived sessions. Its
    /// worker keeps the true owner id, so clients show it at the top level.
    pub(super) fn enrich_session_list_swarm(
        sessions: &mut Vec<SessionInfo>,
        archive: &ArchiveState,
        include_archived: bool,
    ) {
        let mut known: std::collections::HashSet<_> =
            sessions.iter().map(|row| row.session_id.clone()).collect();
        let mut start = 0;
        while start < sessions.len() {
            let added = start..sessions.len();
            start = sessions.len();
            // A durable swarm snapshot outranks the transcript's parent_id.
            jcode_harness_api::enrich_sessions_from_local_swarm_state(&mut sessions[added.clone()]);
            for index in added {
                Self::fill_transcript_swarm_parent(&mut sessions[index]);
                let Some(parent) = sessions[index]
                    .parent_session_id
                    .clone()
                    .filter(|id| known.insert(id.clone()))
                    .filter(|id| include_archived || !archive.sessions.contains_key(id))
                else {
                    continue;
                };
                if let Some(row) = Self::ancestor_row(parent, archive) {
                    sessions.push(row);
                }
            }
        }
    }

    fn fill_transcript_swarm_parent(session: &mut SessionInfo) {
        if session.parent_session_id.is_some() {
            return;
        }
        let Some(record) = Self::resolve_session_metadata(&session.session_id) else {
            return;
        };
        session.parent_session_id = record.swarm_parent(&session.session_id).map(str::to_owned);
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

    /// A row for an unlisted ancestor. Its owner is left for the next pass.
    fn ancestor_row(session_id: String, archive: &ArchiveState) -> Option<SessionInfo> {
        let record = Self::resolve_session_metadata(&session_id).filter(|record| !record.hidden)?;
        let archived_at_ms = archive.sessions.get(&session_id).copied();
        Some(SessionInfo {
            working_dir: record.working_dir.clone(),
            title: record.display_title(),
            status: "idle".into(),
            saved: record.saved,
            save_label: record.save_label(),
            transcript_bytes: Self::transcript_bytes(&session_id),
            updated_at_ms: Self::session_modified_ms(&session_id).map(|ms| ms as i64),
            parent_session_id: None,
            archived: archived_at_ms.is_some(),
            archived_at_ms,
            user_connected: false,
            agent_label: None,
            edit_stats: None,
            context: None,
            spawn_grant: record.spawn_grant,
            swarm_status: None,
            last_active_at_ms: record.last_active_at_ms,
            session_id,
        })
    }
}
