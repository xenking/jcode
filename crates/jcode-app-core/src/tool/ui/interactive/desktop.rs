//! Which attached Desktop can show a session's native UI: its own, or for a
//! worker the one its ask cards reach.
use super::{DesktopCapabilities, State, presentation_sessions, spawn_info, state, worker_name};

fn desktop_attached(
    state: &State,
    session_id: &str,
    supports: fn(&DesktopCapabilities) -> bool,
) -> bool {
    state.clients.get(session_id).is_some_and(|clients| {
        clients
            .iter()
            .any(|client| client.live() && supports(&client.desktop))
    })
}

pub(crate) fn require_user_response(session_id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        desktop_attached(&state(), session_id, |desktop| desktop.user_response),
        "no Desktop client attached with user_response support"
    );
    Ok(())
}

/// Where an `applet` call from `session_id` shows its card.
pub(crate) struct AppletHome {
    /// The session whose Desktop shows the card.
    pub(crate) shown_in: String,
    /// How the card names the worker when it is shown away from it.
    pub(crate) worker: Option<String>,
    pub(crate) attached: bool,
}

/// Own session first, then the session that presents the worker's questions.
/// A client attachment selects a home for a new card, not for a stored card.
pub(crate) async fn applet_homes(session_id: &str) -> Vec<AppletHome> {
    let applets = |desktop: &DesktopCapabilities| desktop.applets;
    let info = spawn_info(session_id).await;
    let state = state();
    std::iter::once(session_id)
        .chain(presentation_sessions(session_id, &info.ancestors).filter(|s| *s != session_id))
        .map(|shown_in| AppletHome {
            shown_in: shown_in.to_owned(),
            worker: (shown_in != session_id)
                .then(|| worker_name(session_id, info.label.as_deref())),
            attached: desktop_attached(&state, shown_in, applets),
        })
        .collect()
}
