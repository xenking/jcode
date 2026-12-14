//! A `send_message` the daemon refuses because a turn is already running is
//! an answer to that request, not a failure of the running turn: it replies
//! to the send, and the running turn keeps its own bookkeeping.

use super::*;

/// The daemon's refusal of a message while the session processes another.
const BUSY: &str = "Already processing a message";

impl BridgeState {
    pub(super) fn refused_send(&mut self, id: u64, event: &Value) -> Option<ServerFrame> {
        let (legacy_id, api_id, previous) = self.pending_send?;
        if legacy_id != id || event["message"].as_str() != Some(BUSY) {
            return None;
        }
        self.pending_send = None;
        self.pending_message_id = previous;
        Some(ServerFrame::reply(
            api_id,
            ApiEvent::Error {
                code: ErrorCode::InvalidRequest,
                message: format!(
                    "{BUSY}: a turn is running in this session. Queue the message with queue_prompt."
                ),
            },
        ))
    }
}
