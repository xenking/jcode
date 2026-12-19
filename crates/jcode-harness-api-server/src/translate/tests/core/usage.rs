use super::*;
use jcode_harness_api::UsagePricingStatus::{Metered, Partial, Unpriced};

fn acknowledged_turn(state: &mut BridgeState) -> Value {
    let out = state.api_request_to_legacy(
        &json!({"req":"send_message", "id":2, "session_id":"s1", "content":"hi"}),
    );
    let id = &legacy_out(&out)["id"];
    let accepted = state.legacy_event_to_api(&json!({"type":"ack", "id":id}));
    assert!(matches!(
        accepted[0].event,
        ApiEvent::MessageAccepted { .. }
    ));
    json!({"type":"done", "id":id})
}

#[test]
fn token_usage_silent_latest_attempt_replaces_only_this_turns_prior_receipt() {
    let mut state = state_with_session();
    for boundary in ["retry_rollback", "kv_cache_request"] {
        let done = acknowledged_turn(&mut state);
        let first = state.legacy_event_to_api(&json!({
            "type":"tokens", "input":10, "output":2, "prompt_tokens":15,
            "cache_read_input":5, "effective_budget":100, "pricing":{"status":"metered", "nanos":42}
        }));
        assert!(matches!(
            first[0].event,
            ApiEvent::TokenUsage {
                pricing: Some(Metered { nanos: 42 }),
                ..
            }
        ));
        assert!(
            state
                .legacy_event_to_api(&json!({"type":boundary}))
                .is_empty()
        );
        state.legacy_event_to_api(&json!({"type":"text_delta", "text":"answer"}));
        let end = state.legacy_event_to_api(&json!({"type":"message_end"}));
        assert_eq!(end.len(), 1);
        assert!(matches!(end[0].event, ApiEvent::TextDone { .. }));
        let frames = state.legacy_event_to_api(&done);
        assert_eq!(frames.len(), 2, "{boundary}: {frames:?}");
        assert_eq!(
            json!(frames[0]),
            json!({"v":1, "ev":"token_usage", "session_id":"s1",
                "input":0, "output":0, "pricing":{"status":"partial"}})
        );
        assert!(matches!(frames[1].event, ApiEvent::TurnDone { .. }));
        assert!(state.legacy_event_to_api(&done).is_empty());

        // Legacy turns without a single receipt must still have no usage.
        let done = acknowledged_turn(&mut state);
        state.legacy_event_to_api(&json!({"type":boundary}));
        let frames = state.legacy_event_to_api(&done);
        assert_eq!(frames.len(), 1);
        assert!(matches!(frames[0].event, ApiEvent::TurnDone { .. }));
    }
}

#[test]
fn token_usage_late_zero_or_daemon_partial_prevents_synthetic_replacement() {
    use jcode_base::protocol::{ServerEvent, UsagePricingStatus as Daemon};

    for (pricing, prompt, expected) in [
        (
            Some(Daemon::Metered { nanos: 0 }),
            Some(0),
            Some(Metered { nanos: 0 }),
        ),
        (Some(Daemon::Partial), None, Some(Partial)),
        (None, Some(0), None),
    ] {
        let mut state = state_with_session();
        let done = acknowledged_turn(&mut state);
        state.legacy_event_to_api(&json!({"type":"tokens", "input":10, "output":2}));
        for kind in ["retry_rollback", "kv_cache_request", "message_end"] {
            assert!(state.legacy_event_to_api(&json!({"type":kind})).is_empty());
        }
        let receipt = state.legacy_event_to_api(&json!(ServerEvent::TokenUsage {
            response_only: false,
            input: 0,
            output: 0,
            prompt_tokens: prompt,
            cache_read_input: None,
            cache_creation_input: None,
            cache_write_ttls: None,
            pricing,
            effective_budget: None,
            output_tps_milli: None,
        }));
        assert!(matches!(receipt[0].event, ApiEvent::TokenUsage {
            input: 0, output: 0, prompt_tokens, pricing, ..
        } if prompt_tokens == prompt && pricing == expected));
        let frames = state.legacy_event_to_api(&done);
        assert_eq!(frames.len(), 1);
        assert!(matches!(frames[0].event, ApiEvent::TurnDone { .. }));
    }
}

#[test]
fn token_usage_response_only_keeps_exact_price_until_replaced() {
    use jcode_base::protocol::{ServerEvent, UsagePricingStatus as Daemon};

    let mut state = state_with_session();
    let done = acknowledged_turn(&mut state);
    let snapshot = ServerEvent::TokenUsage {
        response_only: true,
        input: 8,
        output: 2,
        prompt_tokens: Some(12),
        cache_read_input: Some(4),
        cache_creation_input: None,
        cache_write_ttls: None,
        pricing: Some(Daemon::Metered { nanos: u64::MAX }),
        effective_budget: None,
        output_tps_milli: None,
    };
    let frames = state.legacy_event_to_api(&json!(snapshot));
    assert_eq!(
        json!(frames),
        json!([{"v":1,"ev":"token_usage","session_id":"s1","input":8,"output":2,
            "prompt_tokens":12,"cache_read_input":4,
            "pricing":{"status":"metered","nanos":"18446744073709551615"}}])
    );

    // The next response can arrive after the text ends, without a price.
    for kind in ["kv_cache_request", "message_end"] {
        assert!(state.legacy_event_to_api(&json!({"type":kind})).is_empty());
    }
    let replacement = state.legacy_event_to_api(&json!({
        "type":"tokens", "response_only":true, "input":1, "output":0, "prompt_tokens":1
    }));
    assert_eq!(
        json!(replacement),
        json!([{"v":1,"ev":"token_usage","session_id":"s1","input":1,"output":0,"prompt_tokens":1}])
    );
    let frames = state.legacy_event_to_api(&done);
    assert_eq!(frames.len(), 1);
    assert!(matches!(frames[0].event, ApiEvent::TurnDone { .. }));
}

#[test]
fn token_usage_translates_only_the_current_daemon_receipt() {
    use jcode_base::protocol::{ServerEvent, UsagePricingStatus as Daemon};

    let mut state = state_with_session();
    for (pricing, expected) in [
        (
            Some(Daemon::Metered { nanos: 0 }),
            Some(Metered { nanos: 0 }),
        ),
        (Some(Daemon::Unpriced), Some(Unpriced)),
        (Some(Daemon::Partial), Some(Partial)),
        (None, None),
    ] {
        let snapshot = ServerEvent::TokenUsage {
            response_only: false,
            input: 0,
            output: 0,
            prompt_tokens: Some(0),
            cache_read_input: None,
            cache_creation_input: None,
            cache_write_ttls: None,
            effective_budget: None,
            output_tps_milli: None,
            pricing,
        };
        let frames = state.legacy_event_to_api(&serde_json::to_value(snapshot).unwrap());
        assert_eq!(frames.len(), 1);
        assert!(matches!(
            frames[0].event,
            ApiEvent::TokenUsage { prompt_tokens: Some(0), pricing, .. } if pricing == expected
        ));
    }
    assert!(
        state
            .legacy_event_to_api(&json!({"type":"metered_cost", "nanos":1}))
            .is_empty()
    );
}

#[test]
fn token_usage_never_prices_missing_or_malformed_counters_as_free() {
    let mut state = state_with_session();
    for mut event in [
        json!({"output":1}),
        json!({"input":0}),
        json!({"input":null, "output":2}),
        json!({"input":-1, "output":2}),
        json!({"input":3, "output":"0"}),
        json!({"input":3, "output":0.5}),
        json!({"input":3, "output":0, "prompt_tokens":"0"}),
        json!({"input":3, "output":0, "prompt_tokens":-1}),
        json!({"input":3, "output":0, "cache_read_input":-1}),
        json!({"input":3, "output":0, "cache_creation_input":"0"}),
        json!({"input":3, "output":0, "cache_write_ttls":{"one_hour":0}}),
    ] {
        event["type"] = json!("tokens");
        for pricing in [None, Some(json!({"status":"metered", "nanos":0}))] {
            if let Some(receipt) = pricing {
                event["pricing"] = receipt;
            }
            let frames = state.legacy_event_to_api(&event);
            assert!(
                matches!(
                    frames[0].event,
                    ApiEvent::TokenUsage {
                        prompt_tokens: None,
                        cache_read_input: None,
                        cache_creation_input: None,
                        cache_write_ttls: None,
                        pricing: Some(Partial),
                        ..
                    }
                ),
                "{event}"
            );
        }
    }
}

#[test]
fn token_usage_downgrades_bad_receipts_without_losing_counts() {
    let mut state = state_with_session();
    for price in [
        json!({"status":"metered"}),
        json!({"status":"metered", "nanos":-1}),
        json!({"status":"metered", "nanos":0.5}),
        json!({"status":"metered", "nanos":"0"}),
        json!({"status":"future", "nanos":0}),
    ] {
        let frames = state.legacy_event_to_api(&json!({
            "type":"tokens", "input":3, "output":5, "pricing":price
        }));
        assert!(matches!(
            frames[0].event,
            ApiEvent::TokenUsage {
                input: 3,
                output: 5,
                pricing: Some(Partial),
                ..
            }
        ));
    }
}

#[test]
fn token_usage_ignores_incomplete_ttls_without_losing_the_write_total() {
    let mut state = state_with_session();
    for split in [
        json!({"five_minutes":0}),
        json!({"five_minutes":1,"one_hour":-1}),
        Value::Null,
    ] {
        let frames = state.legacy_event_to_api(&json!({
            "type":"tokens", "input":10, "output":5, "cache_creation_input":42, "cache_write_ttls":split
        }));
        assert!(matches!(
            frames[0].event,
            ApiEvent::TokenUsage {
                cache_creation_input: Some(42),
                cache_write_ttls: None,
                ..
            }
        ));
    }
}

#[test]
fn token_usage_keeps_the_complete_ttl_split_separate_from_the_total() {
    let frames = state_with_session().legacy_event_to_api(&json!({
        "type":"tokens", "input":10, "output":5, "cache_creation_input":42,
        "cache_write_ttls":{"five_minutes":0,"one_hour":42}
    }));
    let wire = json!(frames[0]);
    assert_eq!(wire["cache_creation_input"], 42);
    assert_eq!(
        wire["cache_write_ttls"],
        json!({"five_minutes":0,"one_hour":42})
    );
}
