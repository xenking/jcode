//! Wire shape of the stable id on stored history rows.

use crate::*;

#[test]
fn history_row_id_is_optional_and_round_trips() {
    let legacy = serde_json::json!({"role": "user", "content": "hello"});
    let parsed: HistoryMessage = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(parsed.id, None);
    assert_eq!(serde_json::to_value(&parsed).unwrap(), legacy);

    let modern = serde_json::json!({
        "id": "session_1:message_1:0",
        "role": "user",
        "content": "hello"
    });
    let parsed: HistoryMessage = serde_json::from_value(modern.clone()).unwrap();
    assert_eq!(parsed.id.as_deref(), Some("session_1:message_1:0"));
    assert_eq!(serde_json::to_value(&parsed).unwrap(), modern);

    let history = ApiEvent::History {
        session_id: "session_1".into(),
        messages: vec![parsed],
        images: Vec::new(),
    };
    let wire = serde_json::to_value(&history).unwrap();
    assert_eq!(wire["messages"][0]["id"], "session_1:message_1:0");
    assert_eq!(serde_json::from_value::<ApiEvent>(wire).unwrap(), history);
}
