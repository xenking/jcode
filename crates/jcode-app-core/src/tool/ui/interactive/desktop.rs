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
}

/// The session's own Desktop when one with applet support is attached,
/// otherwise the first such session where the session's ask cards are shown:
/// its spawner for a direct worker, the swarm root for a nested one. A worker's
/// card then reaches the owner the same way its questions do.
pub(crate) async fn applet_home(session_id: &str) -> anyhow::Result<AppletHome> {
    let applets = |desktop: &DesktopCapabilities| desktop.applets;
    if desktop_attached(&state(), session_id, applets) {
        return Ok(AppletHome {
            shown_in: session_id.to_owned(),
            worker: None,
        });
    }
    let info = spawn_info(session_id).await;
    let state = state();
    let shown_in = presentation_sessions(session_id, &info.ancestors)
        .filter(|session| *session != session_id)
        .find(|session| desktop_attached(&state, session, applets))
        .ok_or_else(|| anyhow::anyhow!("no Desktop client attached with applet support"))?;
    Ok(AppletHome {
        shown_in: shown_in.to_owned(),
        worker: Some(worker_name(session_id, info.label.as_deref())),
    })
}
