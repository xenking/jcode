use super::*;

impl BridgeState {
    /// Record the session set the daemon reported, plus any working
    /// directory it mentioned. Kept separate so both the attach probe and an
    /// explicit history request feed the same list.
    pub(in crate::translate) fn note_sessions(&mut self, event: &Value) {
        if let Some(all) = event["all_sessions"].as_array() {
            let listed: Vec<String> = all
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect();
            if !listed.is_empty() {
                self.known_sessions = listed;
            }
        }
        if let Some(dir) = event["working_dir"].as_str()
            && let Some(session_id) = event["session_id"].as_str()
        {
            self.session_dirs
                .insert(session_id.to_string(), dir.to_string());
        }
    }

    /// The session an unsolicited daemon event belongs to. The daemon can
    /// replay a pending event before the attach reply establishes this
    /// connection's identity, so fall back to the attach target.
    pub(in crate::translate) fn event_session_id(&self) -> String {
        match self.session_id.clone().or_else(|| {
            self.pending_attach_id
                .as_ref()
                .and_then(|(_, _, target)| target.clone())
        }) {
            Some(session_id) => session_id,
            None => String::new(),
        }
    }

    pub(in crate::translate) fn take_simple(
        &mut self,
        legacy_id: u64,
        kind: SimpleKind,
    ) -> Option<u64> {
        let index = self
            .pending_simple
            .iter()
            .position(|(id, _, k)| *id == legacy_id && *k == kind)?;
        Some(self.pending_simple.remove(index).1)
    }
}
