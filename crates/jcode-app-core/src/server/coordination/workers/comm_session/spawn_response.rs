//! Turn a spawn attempt and the approval notes it collected into the persisted
//! mutation response.

use super::*;
use crate::tool::interactive::append_approval_note;

/// The persisted result of a swarm spawn, with any spawned-worker reasoning
/// appended to its message so the caller can answer the approval prompts.
pub(super) fn spawn_response<E: std::fmt::Display>(
    result: std::result::Result<String, E>,
    approval_notes: Vec<String>,
) -> PersistedSwarmMutationResponse {
    match result {
        Ok(new_session_id) => {
            let session = match Session::load_startup_stub(&new_session_id) {
                Ok(session) => Some(session),
                Err(error) => {
                    crate::logging::warn(&format!(
                        "spawn metadata unavailable for {new_session_id}: {error}"
                    ));
                    None
                }
            };
            PersistedSwarmMutationResponse::Spawn {
                worker_speed: session
                    .as_ref()
                    .and_then(|session| session.speed_state().worker),
                isolation: session
                    .as_ref()
                    .map_or_else(Default::default, Session::worker_isolation),
                working_dir: session
                    .as_ref()
                    .and_then(|session| session.working_dir().map(str::to_owned)),
                new_session_id,
                approval_notes,
            }
        }
        Err(error) => {
            let mut message = format!("Failed to spawn agent: {error}");
            for note in &approval_notes {
                append_approval_note(&mut message, Some(note));
            }
            PersistedSwarmMutationResponse::Error {
                message,
                retry_after_secs: None,
            }
        }
    }
}
