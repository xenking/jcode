use super::*;

#[test]
fn rollout_hold_preserves_typed_reason_and_release_for_the_attached_client() {
    let mut bridge = state_with_session();
    let hold = json!({
        "rollout_id":"rollout_fixture", "phase":"checkpointing", "cancellable":true,
        "blockers":[{"session_id":"session_calf", "turn_age_secs":2280}],
        "deadline_unix_ms":2_000_000_000_000_u64
    });
    let frames = bridge.legacy_event_to_api(&json!({"type":"rollout_admission", "hold":hold}));
    assert!(matches!(&frames[..], [frame] if matches!(&frame.event,
        ApiEvent::RolloutAdmission { hold: Some(typed), .. }
            if typed.rollout_id == "rollout_fixture" && typed.blockers[0].turn_age_secs == Some(2280)
                && typed.deadline_unix_ms == 2_000_000_000_000)));
    let frames = bridge.legacy_event_to_api(&json!({"type":"rollout_admission", "hold":null}));
    assert!(matches!(&frames[..], [frame] if matches!(&frame.event,
        ApiEvent::RolloutAdmission { hold: None, .. })));
}
