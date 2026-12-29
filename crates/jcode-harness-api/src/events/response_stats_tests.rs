use super::*;

#[test]
fn history_response_stats_are_backward_compatible_and_optional() {
    let old = serde_json::json!({"role":"assistant","content":"answer"});
    let message: HistoryMessage = serde_json::from_value(old.clone()).unwrap();
    assert!(message.response_stats.is_none());
    assert_eq!(serde_json::to_value(message).unwrap(), old);
    let new = serde_json::json!({"role":"assistant","content":"answer",
        "response_stats":{"input_tokens":0,"output_tokens":12,"cache_read_tokens":0}});
    let message: HistoryMessage = serde_json::from_value(new.clone()).unwrap();
    let stats = message.response_stats.as_ref().unwrap();
    assert_eq!(stats.duration_secs, None);
    assert_eq!(stats.prompt_tokens, None);
    assert_eq!(stats.metered_cost_nanos, None);
    assert_eq!(serde_json::to_value(message).unwrap(), new);
}

#[test]
fn history_response_stats_roundtrip_prompt_and_decimal_estimates() {
    for nanos in [0, u64::MAX] {
        let wire = serde_json::json!({"input_tokens":0,"output_tokens":0,
            "prompt_tokens":0,"metered_cost_nanos":nanos.to_string()});
        let stats: ResponseStats = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(stats.prompt_tokens, Some(0));
        assert_eq!(stats.metered_cost_nanos, Some(nanos));
        assert_eq!(serde_json::to_value(stats).unwrap(), wire);
    }
}

#[test]
fn history_response_stats_distinguish_final_context_from_turn_usage() {
    for (cost, expected) in [
        (serde_json::json!(0), None),
        (serde_json::json!("0"), Some(100)),
    ] {
        let message: HistoryMessage = serde_json::from_value(serde_json::json!({
            "role":"assistant","content":"done","response_stats":{
                "input_tokens":40,"output_tokens":7,"prompt_tokens":100,"metered_cost_nanos":cost
            }
        }))
        .unwrap();
        let stats = message.response_stats.unwrap();
        assert_eq!(stats.metered_cost_nanos, Some(0));
        assert_eq!(stats.prompt_tokens, expected);
    }
}
