use super::*;

impl App {
    pub(super) fn inline_swarm_members_unticked(&self) -> Vec<crate::protocol::SwarmMemberStatus> {
        if self.debug_force_inline_gallery {
            return self.remote_swarm_members.clone();
        }
        if !self.swarm_enabled {
            return Vec::new();
        }
        // Scope the inline gallery to the subtree this session actually spawned.
        // Other sessions can share the same swarm (e.g. same repo) without this
        // session having spawned them; showing those would be noise. The spawn
        // tree is reconstructed from each member's `report_back_to_session_id`
        // parent edge.
        let self_id = if self.is_remote {
            self.remote_session_id.as_deref()
        } else {
            Some(self.session.id())
        };
        match self_id {
            Some(self_id) => crate::tui::app::swarm_subtree::filter_inline_swarm_subtree(
                &self.remote_swarm_members,
                self_id,
            ),
            // Session identity is not known yet (e.g. right after connect,
            // before the History event sets `remote_session_id`). Showing all
            // swarm members here caused the inline strip to flash on startup
            // and then disappear once the subtree filter kicked in. Hide the
            // strip until we know who we are.
            None => Vec::new(),
        }
    }
    pub(in crate::tui::app) fn has_inline_swarm_members_now(&self) -> bool {
        if self.debug_force_inline_gallery {
            return !self.remote_swarm_members.is_empty();
        }
        let session_id = if self.is_remote {
            self.remote_session_id.as_deref()
        } else {
            Some(self.session.id())
        };
        self.swarm_enabled
            && session_id.is_some_and(|id| {
                crate::tui::app::swarm_subtree::has_inline_swarm_descendants(
                    &self.remote_swarm_members,
                    id,
                )
            })
    }

    pub(in crate::tui::app) fn inline_swarm_members_ticked(
        &self,
    ) -> Vec<crate::protocol::SwarmMemberStatus> {
        let mut members = self.inline_swarm_members_unticked();
        // Server snapshots only arrive on state changes, so advance active
        // workers' stopwatches locally to make them tick every second.
        if let Some(received_at) = self.remote_swarm_members_received_at {
            let since = received_at.elapsed().as_secs();
            for member in &mut members {
                if jcode_tui_render::swarm_gallery::is_active_status(&member.status)
                    && let Some(elapsed) = member.runtime.elapsed_secs.as_mut()
                {
                    *elapsed = elapsed.saturating_add(since);
                }
            }
        }
        members
    }

    pub(in crate::tui::app) fn roster_rows_for_session(
        &self,
    ) -> &[crate::protocol::swarm_roster::RosterRow] {
        let session = if self.is_remote {
            self.remote_session_id.as_deref()
        } else {
            Some(self.session.id())
        };
        self.federated_roster
            .as_ref()
            .filter(|snapshot| Some(snapshot.session_id.as_str()) == session)
            .map_or(&[], |snapshot| snapshot.rows.as_slice())
    }
}
