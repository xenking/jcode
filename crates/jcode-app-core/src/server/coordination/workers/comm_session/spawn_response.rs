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
            let (session, isolation, working_dir) =
                match Session::load_startup_stub(&new_session_id) {
                    Ok(session) => (
                        session.speed_state().worker,
                        session.worker_isolation(),
                        session.working_dir().map(str::to_owned),
                    ),
                    Err(error) => {
                        crate::logging::warn(&format!(
                            "spawn metadata unavailable for {new_session_id}: {error}"
                        ));
                        let (isolation, working_dir) =
                            crate::server::harness_listener::federation::spawn::remote_spawn_info(
                                &new_session_id,
                            )
                            .map_or((Default::default(), None), |(isolation, working_dir)| {
                                (isolation, working_dir)
                            });
                        (None, isolation, working_dir)
                    }
                };
            PersistedSwarmMutationResponse::Spawn {
                worker_speed: session,
                isolation,
                working_dir,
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
