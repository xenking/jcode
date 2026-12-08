#[test]
fn context_occupancy_wire_shape() {
    let frame = ServerFrame::event(ApiEvent::ContextOccupancy {
        session_id: "s".into(),
        prompt_tokens: 41_000,
    });
    let wire = serde_json::to_value(&frame).unwrap();
    assert_eq!(
        wire,
        serde_json::json!({
            "v": 1,
            "ev": "context_occupancy",
            "session_id": "s",
            "prompt_tokens": 41_000
        })
    );
    assert_eq!(serde_json::from_value::<ServerFrame>(wire).unwrap(), frame);
}
