use super::{App, DisplayMessage, RemoteConnection, Result};
use crate::tui::TuiState;

pub(super) fn feature_status(app: &mut App) {
    let label = |enabled| if enabled { "enabled" } else { "disabled" };
    app.push_display_message(DisplayMessage::system(format!(
        "Swarm feature: {} (config default: {})",
        label(app.swarm_enabled),
        label(crate::config::config().features.swarm)
    )));
}

pub(super) async fn stop(
    app: &mut App,
    remote: &mut RemoteConnection,
    input: &str,
) -> Result<bool> {
    let Some(address) = input.strip_prefix("/swarm stop ").map(str::trim) else {
        return Ok(false);
    };
    let Some(row) = app
        .federated_roster_rows()
        .iter()
        .find(|row| row.address == address)
    else {
        app.push_display_message(DisplayMessage::error(format!(
            "No roster seat named {address}"
        )));
        return Ok(true);
    };
    remote.stop_roster_seat(&row.seat_id).await?;
    Ok(true)
}
