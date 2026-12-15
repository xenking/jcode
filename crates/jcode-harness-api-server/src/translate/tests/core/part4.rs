use super::*;

#[test]
fn persistent_turn_is_live_at_standard_speed_and_preserves_preference() {
    use jcode_harness_api::{PersistentTurnState, SpeedMode};
    let mut bridge = state_with_session();
    bridge.note_models(&json!({"reasoning_effort":"persistent", "speed_mode":"standard"}));
    let started_at = "2026-12-15T00:00:00Z".parse().unwrap();
    let deadline = "2026-12-16T00:00:00Z".parse().unwrap();
    for state in [
        PersistentTurnState::Persistent {
            started_at,
            deadline,
        },
        PersistentTurnState::FellBackToMax,
    ] {
        let wire = json!({"type": "persistent_turn", "state": state});
        let frames = bridge.legacy_event_to_api(&wire);
        assert!(
            matches!(frames.as_slice(), [frame] if frame.reply_to.is_none()
            && matches!(&frame.event, ApiEvent::PersistentTurn { session_id, state: actual }
                if session_id == "s1" && *actual == state))
        );
    }
    assert!(matches!(bridge.runtime_info(), ApiEvent::RuntimeInfo {
        reasoning_effort: Some(effort), speed_mode: SpeedMode::Standard, ..
    } if effort == "persistent"));
}

#[test]
fn credential_provisioning_stores_openai_compatible_catalog_keys_under_their_own_env_file() {
    let home = ScopedJcodeHome::new("credentials-openai-compatible");
    let config = home.path.join("config/jcode");
    std::fs::create_dir_all(&config).unwrap();
    let mut state = BridgeState::default();

    let outbound = state.api_request_to_legacy(&json!({
        "req": "set_api_key",
        "id": 21,
        "provider": "opencode-go",
        "api_key": "oc-go-secret"
    }));
    let [Outbound::Legacy(notify)] = outbound.as_slice() else {
        panic!("opencode-go credential should notify the daemon: {outbound:?}");
    };
    assert_eq!(notify["provider"], "opencode-go");
    assert_eq!(
        std::fs::read_to_string(config.join("opencode-go.env")).unwrap(),
        "OPENCODE_GO_API_KEY=oc-go-secret\n"
    );
    assert!(
        !config.join("openrouter.env").exists(),
        "an OpenCode Go key must never land in the OpenRouter credential file"
    );

    // Unknown providers are still refused.
    let event = only_reply_event(state.api_request_to_legacy(&json!({
        "req": "set_api_key",
        "id": 22,
        "provider": "no-such-provider",
        "api_key": "x"
    })));
    assert!(matches!(
        event,
        ApiEvent::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));
}
#[path = "../additional.rs"]
mod additional_session_mutations_correlate_interleaved_terminals_after_receipt;

#[test]
fn memory_injection_is_forwarded_as_a_transcript_row() {
    let mut state = state_with_session();
    let frames = state.legacy_event_to_api(&json!({
        "type": "memory_injected",
        "count": 2,
        "prompt": "<system-reminder>raw payload</system-reminder>",
        "display_prompt": "- [fact] the build uses mold\n- [pref] terse replies",
        "prompt_chars": 42,
        "computed_age_ms": 1500
    }));
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert!(
        matches!(
            &frames[0].event,
            ApiEvent::MemoryInjected { session_id, count: 2, content, memory: None }
                if session_id == "s1"
                    && content == "auto-recalled 2 memories\n\n- [fact] the build uses mold\n- [pref] terse replies"
        ),
        "{:?}",
        frames
    );
}

#[test]
fn memory_injection_falls_back_to_the_raw_prompt_and_keeps_one_singular() {
    let mut state = state_with_session();
    let frames = state.legacy_event_to_api(&json!({
        "type": "memory_injected",
        "count": 1,
        "prompt": "# Memory\n\n## Notes\n1. keep the socket private"
    }));
    assert!(
        matches!(
            &frames[0].event,
            ApiEvent::MemoryInjected { count: 1, content, .. }
                if content == "auto-recalled 1 memory\n\n# Memory\n\n## Notes\n1. keep the socket private"
        ),
        "{:?}",
        frames
    );
}

#[test]
fn memory_activity_is_forwarded_and_malformed_snapshots_are_ignored() {
    let mut state = state_with_session();
    let frames = state.legacy_event_to_api(&json!({
        "type": "memory_activity",
        "activity": {
            "state": {"found_relevant": {"count": 3}},
            "state_age_ms": 12,
            "pipeline": null
        }
    }));
    assert!(
        matches!(
            &frames[..],
            [frame] if matches!(
                &frame.event,
                ApiEvent::MemoryActivity { session_id, activity }
                    if session_id == "s1"
                        && activity.status_label().as_deref() == Some("Found 3 memories")
            )
        ),
        "{frames:?}"
    );

    let mut state = state_with_session();
    let frames = state.legacy_event_to_api(&json!({
        "type": "memory_activity",
        "activity": {"state": "not-a-state"}
    }));
    assert!(
        frames.is_empty(),
        "display-only garbage must not reach a client"
    );
}

#[test]
fn an_empty_memory_payload_names_the_placeholder_the_session_stores() {
    let mut state = state_with_session();
    let frames = state.legacy_event_to_api(&json!({
        "type": "memory_injected",
        "count": 1,
        "prompt": "   "
    }));
    assert!(
        matches!(
            &frames[0].event,
            ApiEvent::MemoryInjected { content, .. }
                if content == "auto-recalled 1 memory\n\n# Memory\n\n## Notes\n1. (empty injection payload)"
        ),
        "{frames:?}"
    );
}

#[test]
fn skill_advice_is_forwarded_whole_and_malformed_snapshots_are_ignored() {
    let mut state = state_with_session();
    let advice = json!({
        "suggestion": {"id": "sug-3", "skill": "review-helper",
            "reason": "The parser is done and untested.", "is_mode": false},
        "mode_states": [{"mode": "flow-mode", "state": "build", "label": "Building",
            "icon": "B", "source": "todo"}],
        "muted": false,
    });
    let mut legacy = advice.clone();
    legacy["type"] = json!("skill_advice");
    legacy["session_id"] = json!("s1");
    let frames = state.legacy_event_to_api(&legacy);
    let [frame] = &frames[..] else {
        panic!("{frames:?}")
    };
    let mut expected = advice;
    expected["v"] = json!(1);
    expected["ev"] = json!("skill_advice");
    expected["session_id"] = json!("s1");
    assert_eq!(serde_json::to_value(frame).unwrap(), expected);

    let frames = state.legacy_event_to_api(&json!({
        "type": "skill_advice", "session_id": "s1", "mode_states": "nope"
    }));
    assert!(
        frames.is_empty(),
        "display-only garbage must not reach a client"
    );
}
