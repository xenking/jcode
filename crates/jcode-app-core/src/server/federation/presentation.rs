//! How a direct message from another daemon reads to its recipient.
//!
//! Owner review: this is the one place that decides how the sender's address
//! and name appear in the text. The address comes from this daemon's own
//! link, never from a field the sender controls, so the sender cannot claim
//! another name.

use jcode_federation_types::DirectMessage;

use super::RemoteAddress;
use crate::server::live_turn::{LiveTurnInput, wake_input};

pub(super) fn recipient_input(sender: &RemoteAddress, message: &DirectMessage) -> LiveTurnInput {
    wake_input(
        &format!("DM from {sender}: {}", message.text),
        Some(format!(
            "You just received a direct message from {sender}, a session on another machine. \
             To reply, use swarm action=message with to_session='{sender}'."
        )),
    )
}
