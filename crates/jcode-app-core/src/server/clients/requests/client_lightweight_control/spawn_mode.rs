use super::{ServerEvent, mpsc};
use crate::config::SwarmSpawnMode;

pub(in crate::server) fn parse_swarm_spawn_mode(
    id: u64,
    spawn_mode: Option<String>,
    client_event_tx: &mpsc::UnboundedSender<ServerEvent>,
) -> Option<Option<SwarmSpawnMode>> {
    match spawn_mode {
        Some(value) => match SwarmSpawnMode::parse(&value) {
            Some(mode) => Some(Some(mode)),
            None => {
                if client_event_tx.send(ServerEvent::Error {
                    id,
                    message: format!(
                        "Invalid spawn_mode '{value}'. Expected one of: visible, headless, inline, auto"
                    ),
                    retry_after_secs: None,
                }).is_err() {
                    crate::logging::debug("Client disconnected before receiving invalid spawn mode");
                }
                None
            }
        },
        None => Some(None),
    }
}
