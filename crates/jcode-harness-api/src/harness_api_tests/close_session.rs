//! Wire contract for `close_session` / `session_closed`.

use crate::{ApiEvent, ApiRequest, ClientFrame};
use serde_json::json;

#[test]
fn close_session_wire_shapes() {
    let request = ClientFrame::new(
        7,
        ApiRequest::CloseSession {
            session_id: "s1".into(),
        },
    );
    assert_eq!(
        serde_json::to_value(request).unwrap(),
        json!({"v": 1, "id": 7, "req": "close_session", "session_id": "s1"})
    );
    let decoded: ApiRequest =
        serde_json::from_value(json!({"req": "close_session", "session_id": "s1"})).unwrap();
    assert_eq!(
        decoded,
        ApiRequest::CloseSession {
            session_id: "s1".into()
        }
    );

    let event = ApiEvent::SessionClosed {
        session_id: "s1".into(),
        dropped_queued_prompts: 2,
    };
    assert_eq!(
        serde_json::to_value(&event).unwrap(),
        json!({"ev": "session_closed", "session_id": "s1", "dropped_queued_prompts": 2})
    );
    let decoded: ApiEvent = serde_json::from_value(json!({
        "ev": "session_closed", "session_id": "s1", "dropped_queued_prompts": 2
    }))
    .unwrap();
    assert_eq!(decoded, event);
}
