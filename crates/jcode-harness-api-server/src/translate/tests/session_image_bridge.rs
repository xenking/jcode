use super::*;

#[test]
fn user_images_wait_for_an_unambiguous_session() {
    let receipt = json!({"type":"user_image_ids","original_content":"photo","content":"photo [#img_test]","image_ids":["img_test"]});
    let mut state = BridgeState::default();
    assert!(state.legacy_event_to_api(&receipt).is_empty());
    state.session_id = Some("s1".into());
    state.api_request_to_legacy(&json!({"req":"attach_session", "session_id":"s2", "id":3}));
    assert!(state.legacy_event_to_api(&receipt).is_empty());
}

#[test]
fn live_user_image_ids_are_forwarded_to_the_attached_session() {
    let mut state = BridgeState {
        session_id: Some("s1".into()),
        ..Default::default()
    };
    let frames = state.legacy_event_to_api(&json!({
        "type":"user_image_ids", "original_content":"look [#image 1]",
        "content":"look [#img_test]", "image_ids":["img_test"], "image_ordinals":[7]
    }));
    assert!(matches!(&frames[..], [frame] if matches!(&frame.event,
        ApiEvent::UserImageIds { session_id, original_content, content, image_ids, image_ordinals }
        if session_id == "s1" && original_content == "look [#image 1]"
            && content == "look [#img_test]" && image_ids == &["img_test"] && image_ordinals == &[7]
    )));
}

#[test]
fn session_image_requests_and_replies_are_correlated() {
    let mut state = BridgeState {
        session_id: Some("s1".into()),
        ..Default::default()
    };
    for (api_id, request, kind, event) in [
        (
            71,
            json!({"req":"list_session_images", "id":71, "session_id":"s1"}),
            "list_session_images",
            json!({"type":"session_images", "session_id":"s1", "images":[{"image_id":"img_test", "message_index":2}]}),
        ),
        (
            72,
            json!({"req":"get_session_image", "id":72, "session_id":"s1", "image_id":"img_test", "offset":0}),
            "get_session_image",
            json!({"type":"session_image", "session_id":"s1", "image_id":"img_test", "media_type":"image/png", "offset":0, "total":4, "data":"test"}),
        ),
    ] {
        let out = state.api_request_to_legacy(&request);
        let [Outbound::Legacy(wire)] = out.as_slice() else {
            panic!("unexpected response: {out:?}")
        };
        assert_eq!(wire["type"], kind);
        assert_eq!(wire["session_id"], "s1");
        let mut event = event;
        event["id"] = wire["id"].clone();
        let frames = state.legacy_event_to_api(&event);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].reply_to, Some(api_id));
        let translated = serde_json::to_value(&frames[0].event).unwrap();
        assert_eq!(translated["ev"], event["type"]);
        assert_eq!(translated["session_id"], "s1");
    }
}

#[test]
fn session_image_requests_require_the_matching_attachment() {
    let mut state = BridgeState {
        session_id: Some("s1".into()),
        ..Default::default()
    };
    for req in ["list_session_images", "get_session_image"] {
        let out = state.api_request_to_legacy(
            &json!({"req":req, "id":3, "session_id":"other", "image_id":"img_test", "offset":0}),
        );
        assert!(
            matches!(&out[..], [Outbound::Reply(frame)] if matches!(frame.event, ApiEvent::Error { code: ErrorCode::UnknownSession, .. }))
        );
    }
}

#[test]
fn prompt_preview_requests_are_correlated_and_session_scoped() {
    let mut state = BridgeState {
        session_id: Some("s1".into()),
        ..Default::default()
    };
    let out = state.api_request_to_legacy(
        &json!({"req":"get_prompt_previews", "id":81, "session_id":"s1", "from":128, "limit":128}),
    );
    let [Outbound::Legacy(wire)] = out.as_slice() else {
        panic!("unexpected response: {out:?}")
    };
    assert_eq!(wire["type"], "get_prompt_previews");
    assert_eq!(wire["session_id"], "s1");
    assert_eq!(
        (wire["from"].as_u64(), wire["limit"].as_u64()),
        (Some(128), Some(128))
    );
    let frames = state.legacy_event_to_api(&json!({
        "type":"prompt_previews", "id":wire["id"], "session_id":"s1", "total":300,
        "previews":[{"ordinal":128, "text":"old request", "truncated":true}]
    }));
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].reply_to, Some(81));
    assert!(matches!(&frames[0].event,
        ApiEvent::PromptPreviews { session_id, total: 300, previews }
        if session_id == "s1" && previews[0].ordinal == 128 && previews[0].truncated && !previews[0].ask
    ));
    let out = state.api_request_to_legacy(
        &json!({"req":"get_prompt_previews", "id":82, "session_id":"other", "from":0, "limit":1}),
    );
    assert!(
        matches!(&out[..], [Outbound::Reply(frame)] if matches!(frame.event, ApiEvent::Error { code: ErrorCode::UnknownSession, .. }))
    );
}
