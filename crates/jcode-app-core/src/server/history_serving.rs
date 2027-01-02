//! A new connection's provider fork has no receipt for a turn already in flight.

use super::*;
use crate::server::SessionControlHandle;
use jcode_provider_core::{SpeedMode, SpeedOption};

pub(super) fn service_tiers(provider: &dyn Provider) -> Vec<String> {
    provider
        .available_service_tiers()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

// A new connection can have a different speed even on the same model and
// account. Never advertise a premium mode from its unrelated provider fork.
pub(super) fn session_speed(provider: Option<&dyn Provider>) -> (SpeedMode, Vec<SpeedOption>) {
    match provider {
        Some(p) => (p.speed_mode(), p.speed_options(&p.model())),
        None => (SpeedMode::Standard, vec![SpeedOption::standard()]),
    }
}

pub(super) fn snapshot_model(provider: &dyn Provider, persisted: Option<String>) -> String {
    if provider.name() == "serverless" && provider.serving_account_key().is_some() {
        return provider.model();
    }
    persisted.unwrap_or_else(|| provider.model())
}

/// Write under one connection writer lock. History carries billing metadata,
/// but only a turn-scoped confirmation distinguishes a receipt from a pin.
pub(super) async fn write_history_snapshot(
    writer: &mut WriteHalf,
    json: &str,
    sessions: &SessionAgents,
    session_id: &str,
    supports_turn_identity: bool,
) -> std::io::Result<()> {
    let Some(observer) = supports_turn_identity
        .then(|| sessions.turn_observer(session_id))
        .flatten()
    else {
        return writer.write_all(json.as_bytes()).await;
    };
    let (latest_turn_id, active) = observer.snapshot();
    let state = ServerEvent::TurnState {
        session_id: session_id.to_owned(),
        runtime_generation: observer.runtime_generation().to_owned(),
        turn_id: active.as_ref().map(|identity| identity.turn_id),
        latest_turn_id,
    };
    writer.write_all(encode_event(&state).as_bytes()).await?;
    writer.write_all(json.as_bytes()).await?;

    // A large history can be backpressured across a credential switch or
    // even a new turn. Re-read the live provider and validate the turn fence.
    if let Some(identity) = active
        && let Some(provider) = SessionControlHandle::provider_for_session(session_id)
        && provider.name() == "serverless"
        && observer.snapshot().1.as_ref() == Some(&identity)
    {
        // Keep the selected alias in History and ModelChanged. A reconnect
        // also needs the provider's response snapshot for the live footer.
        if let (Some(family), Some(model)) = (provider.serving_provider(), provider.serving_model())
        {
            let route = ServerEvent::TurnEvent {
                identity: identity.clone(),
                text_frames: None,
                event: Box::new(ServerEvent::UpstreamProvider {
                    provider: family,
                    model: Some(model),
                    auth_method: provider.serving_auth_method(),
                }),
            };
            writer.write_all(encode_event(&route).as_bytes()).await?;
        }
        if provider.serving_account_key().is_none()
            || observer.snapshot().1.as_ref() != Some(&identity)
        {
            return Ok(());
        }
        let event = ServerEvent::TurnEvent {
            identity,
            text_frames: None,
            event: Box::new(ServerEvent::ModelChanged {
                id: 0,
                model: provider.model(),
                provider_name: Some(provider.display_name()),
                context_window: Some(provider.context_window() as u64),
                error: None,
                resolved_credential: provider.active_resolved_credential(),
                provider_oauth_email: crate::provider_identity::provider_oauth_email(
                    provider.as_ref(),
                ),
                provider_oauth_masked_email: crate::provider_identity::provider_oauth_masked_email(
                    provider.as_ref(),
                ),
                provider_oauth_account_label: provider.serving_oauth_account_label(),
                reasoning_effort: provider.reasoning_effort(),
            }),
        };
        writer.write_all(encode_event(&event).as_bytes()).await?;
    }
    Ok(())
}
