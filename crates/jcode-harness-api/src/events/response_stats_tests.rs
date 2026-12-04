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
    assert_eq!(message.response_stats.as_ref().unwrap().duration_secs, None);
    assert_eq!(serde_json::to_value(message).unwrap(), new);
}
