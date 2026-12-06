use super::*;
use desktop_capabilities::{send, until};
use serde_json::json;

const ROLLOUT_ID: &str = "rollout_socket_fixture";

pub(super) fn begin_hold(
    activity: &crate::turn_activity::ActivityRegistry,
    session_id: &str,
    cancelling: bool,
) -> (
    crate::turn_activity::NewTurnHold,
    crate::reload_state::rollout::RolloutCancellation,
    Option<crate::server::rollout::RegisteredRollout>,
) {
    let cancellation = crate::reload_state::rollout::RolloutCancellation::new(true);
    let _registered = cancelling.then(|| {
        crate::server::rollout::RegisteredRollout::new(ROLLOUT_ID.into(), cancellation.clone())
    });
    let hold = if cancelling {
        activity
            .scoped_rollout_hold(session_id, ROLLOUT_ID)
            .unwrap()
    } else {
        activity.hold_new_turns_for(&[session_id]).unwrap()
    };
    (hold, cancellation, _registered)
}

pub(super) fn is_held_notice(event: &ServerEvent, cancelling: bool) -> bool {
    if cancelling {
        return matches!(event, ServerEvent::RolloutAdmission { hold: Some(reason) }
            if reason.rollout_id == ROLLOUT_ID && reason.blockers[0].session_id == "session_calf"
                && reason.blockers[0].turn_age_secs == Some(2280) && reason.deadline_unix_ms == 2_000_000_000_000);
    }
    matches!(event, ServerEvent::Notification { notification_type, .. }
        if matches!(notification_type, crate::protocol::NotificationType::Message { scope: Some(scope), .. } if scope == "update"))
}

pub(super) async fn assert_held_control_responsive(
    client_writer: &mut crate::transport::WriteHalf,
    client_reader: &mut BufReader<crate::transport::ReadHalf>,
) {
    // Pings and cancels are answered while the drain holds new turns.
    send(client_writer, json!({"type":"ping","id":60})).await;
    until(client_reader, |event| {
        matches!(event, ServerEvent::Pong { id: 60, .. })
    })
    .await;
    send(client_writer, json!({"type":"cancel","id":61})).await;
    tokio::time::timeout(
        Duration::from_secs(2),
        until(client_reader, |event| {
            matches!(event, ServerEvent::Interrupted)
                || matches!(event, ServerEvent::TurnEvent { event, .. } if matches!(event.as_ref(), ServerEvent::Interrupted))
        }),
    )
    .await
    .expect("cancel must be answered during a drain");
}

#[tokio::test]
async fn cancel_rollout_releases_held_prompts_and_preserves_typed_reason() {
    sdk_socket_cancel_workflow(
        false,
        true,
        true,
        false,
        false,
        false,
        false,
        Some("hold_cancel"),
    )
    .await;
}

pub(super) async fn cancel_through_socket(
    client_writer: &mut crate::transport::WriteHalf,
    client_reader: &mut BufReader<crate::transport::ReadHalf>,
    hold: crate::turn_activity::NewTurnHold,
    cancellation: crate::reload_state::rollout::RolloutCancellation,
    terminal_provider: &TerminalSocketProvider,
) {
    let driver = tokio::spawn(async move {
        cancellation.cancelled().await;
        drop(hold);
    });
    send(
        client_writer,
        json!({"type":"cancel_rollout","id":81,"rollout_id":"rollout_stale"}),
    )
    .await;
    until(client_reader, |event| {
        matches!(event, ServerEvent::Error { id: 81, .. })
    })
    .await;
    assert_eq!(terminal_provider.calls.load(Ordering::SeqCst), 0);
    send(
        client_writer,
        json!({"type":"cancel_rollout","id":82,"rollout_id":ROLLOUT_ID}),
    )
    .await;
    let first = until(client_reader, |event| {
        matches!(
            event,
            ServerEvent::Done { id: 82 } | ServerEvent::RolloutAdmission { hold: None }
        )
    })
    .await;
    let done = matches!(first, ServerEvent::Done { id: 82 });
    until(client_reader, |event| {
        if done {
            matches!(event, ServerEvent::RolloutAdmission { hold: None })
        } else {
            matches!(event, ServerEvent::Done { id: 82 })
        }
    })
    .await;
    driver.await.unwrap();
}
