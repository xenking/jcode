use super::*;

const MAX_CLOSE_DELAY_MS: u64 = 15_000;

impl BridgeState {
    /// Forward a linked phone's close request only to the idle attachment it names.
    pub(super) fn mobile_close_event(&self, event: &Value) -> Vec<ServerFrame> {
        let (Some(session_id), Some(expires_at_ms)) = (
            event["session_id"].as_str(),
            event["expires_at_ms"].as_u64(),
        ) else {
            return vec![];
        };
        let remaining_ms = expires_at_ms.saturating_sub(Self::now_ms());
        if session_id.is_empty()
            || self.session_id.as_deref() != Some(session_id)
            || !self.accepts_mobile_close()
            || self.has_pending_work()
            || !(1..=MAX_CLOSE_DELAY_MS).contains(&remaining_ms)
        {
            return vec![];
        }
        vec![ServerFrame::event(ApiEvent::MobileSessionCloseRequested {
            session_id: session_id.to_owned(),
            expires_at_ms,
        })]
    }

    fn accepts_mobile_close(&self) -> bool {
        let Some(name) = &self.client_name else {
            return false;
        };
        name.split('/')
            .skip(1)
            .any(|part| part == "mobile_session_close_v1")
            && name.split('/').all(|part| part != "global-events")
    }

    fn has_pending_work(&self) -> bool {
        self.pending_attach_id.is_some()
            || self.pending_fork_id.is_some()
            || self
                .pending_simple
                .iter()
                .any(|(_, _, kind)| *kind == SimpleKind::Detach)
            || self.observed_turn_active
            || self.pending_message_id.is_some()
            || self.pending_no_reply_message_id.is_some()
            || !self.pending_soft_interrupt_ids.is_empty()
    }
}
