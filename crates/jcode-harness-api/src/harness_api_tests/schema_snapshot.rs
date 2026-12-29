//! Schema snapshot tests: fail if the wire shape changes accidentally.

use crate::*;

#[test]
fn todo_state_pending_swarm_await_is_optional_for_older_bridges() {
    let legacy = serde_json::to_value(ApiEvent::TodoState {
        session_id: "s".into(),
        state: Default::default(),
    })
    .unwrap();
    assert!(legacy["state"].get("pending_swarm_await").is_none());
    for value in [None, Some(false), Some(true)] {
        let mut wire = legacy.clone();
        if let Some(value) = value {
            wire["state"]["pending_swarm_await"] = serde_json::json!(value);
        }
        let event: ApiEvent = serde_json::from_value(wire.clone()).unwrap();
        assert!(
            matches!(&event, ApiEvent::TodoState { state, .. } if state.pending_swarm_await == value)
        );
        assert_eq!(serde_json::to_value(event).unwrap(), wire);
    }
}

#[test]
fn fifo_snapshot_roundtrips_without_exposing_new_mode_to_legacy_clients() {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum LegacyMode {
        Steer,
        AfterYield,
    }
    #[derive(serde::Deserialize)]
    struct LegacyPrompt {
        mode: LegacyMode,
    }
    let prompt = QueuedPrompt {
        client_id: "p".into(),
        content: "hello".into(),
        images: vec![],
        attachments: vec![],
        mode: QueuedPromptMode::Queue,
        active_skill: None,
        editing: false,
    };
    let wire = serde_json::to_value(prompt.clone()).unwrap();
    assert_eq!(wire["mode"], "after_yield");
    assert_eq!(wire["fifo_queue"], true);
    let legacy: LegacyPrompt = serde_json::from_value(wire.clone()).unwrap();
    assert!(matches!(legacy.mode, LegacyMode::AfterYield));
    assert_eq!(
        serde_json::from_value::<QueuedPrompt>(wire).unwrap(),
        prompt
    );
}

#[test]
fn queued_skill_wire_is_optional_and_round_trips() {
    let legacy = serde_json::json!({"req":"queue_prompt", "session_id":"s", "client_id":"p", "content":"hello", "mode":"after_yield"});
    let parsed: ApiRequest = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(serde_json::to_value(&parsed).unwrap(), legacy);
    let mut modern = legacy;
    modern["active_skill"] = "verification".into();
    let parsed: ApiRequest = serde_json::from_value(modern.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), modern);
    let prompt: QueuedPrompt = serde_json::from_value(serde_json::json!({"client_id":"p", "content":"hello", "mode":"after_yield", "active_skill":"verification"})).unwrap();
    assert_eq!(prompt.active_skill.as_deref(), Some("verification"));
    assert_eq!(
        serde_json::to_value(prompt).unwrap()["active_skill"],
        "verification"
    );
}

#[test]
fn review_hub_queue_author_wire_contract() {
    let fixture = serde_json::json!({"req":"queue_prompt","session_id":"s","client_id":"p","content":"hello","mode":"after_yield","author":{"kind":"automation","source":"review-hub"}});
    let request: ApiRequest = serde_json::from_value(fixture.clone()).unwrap();
    assert_eq!(serde_json::to_value(request).unwrap(), fixture);
}

#[test]
fn queued_attachment_wire_roundtrip() {
    for request in [
        serde_json::json!({"req":"queue_prompt", "session_id":"s", "client_id":"p", "content":"", "mode":"after_yield", "attachments":[{"type":"pasted_text","text":"one\ntwo"}]}),
        serde_json::json!({"req":"edit_queued_prompt", "session_id":"s", "client_id":"ui", "prompt_id":"p", "content":"", "attachments":[{"type":"file","name":"a.txt","mime":"text/plain","size":3,"data":"YWJj"}]}),
    ] {
        let decoded: ApiRequest = serde_json::from_value(request.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), request);
    }
}

#[test]
fn queued_prompt_mutations_wire_shape() {
    let remove = ClientFrame::new(
        7,
        ApiRequest::RemoveQueuedPrompt {
            session_id: "s".into(),
            client_id: "ui".into(),
            prompt_id: "p".into(),
        },
    );
    assert_eq!(
        serde_json::to_value(remove).unwrap(),
        serde_json::json!({"v":1,"id":7,"req":"remove_queued_prompt","session_id":"s","client_id":"ui","prompt_id":"p"})
    );
    let reorder = ClientFrame::new(
        8,
        ApiRequest::ReorderQueuedPrompts {
            session_id: "s".into(),
            client_id: "ui".into(),
            order: vec!["b".into(), "a".into()],
        },
    );
    assert_eq!(
        serde_json::to_value(reorder).unwrap(),
        serde_json::json!({"v":1,"id":8,"req":"reorder_queued_prompts","session_id":"s","client_id":"ui","order":["b","a"]})
    );
    for (outcome, wire) in [
        (QueuedPromptRemovalOutcome::Removed, "removed"),
        (QueuedPromptRemovalOutcome::InFlight, "in_flight"),
        (
            QueuedPromptRemovalOutcome::AlreadyDelivered,
            "already_delivered",
        ),
        (QueuedPromptRemovalOutcome::NotFound, "not_found"),
    ] {
        let frame = ServerFrame::reply(
            7,
            ApiEvent::QueuedPromptRemoved {
                session_id: "s".into(),
                prompt_id: "p".into(),
                outcome,
            },
        );
        let value = serde_json::to_value(&frame).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"v":1,"reply_to":7,"ev":"queued_prompt_removed","session_id":"s","prompt_id":"p","outcome":wire})
        );
        assert_eq!(serde_json::from_value::<ServerFrame>(value).unwrap(), frame);
    }
}

#[test]
fn queued_prompt_edit_wire_shape() {
    let hold = ClientFrame::new(
        9,
        ApiRequest::SetQueuedPromptEditing {
            session_id: "s".into(),
            client_id: "ui".into(),
            prompt_id: "p".into(),
            editing: true,
        },
    );
    assert_eq!(
        serde_json::to_value(hold).unwrap(),
        serde_json::json!({"v":1,"id":9,"req":"set_queued_prompt_editing","session_id":"s","client_id":"ui","prompt_id":"p","editing":true})
    );
    let edit = ClientFrame::new(
        10,
        ApiRequest::EditQueuedPrompt {
            session_id: "s".into(),
            client_id: "ui".into(),
            prompt_id: "p".into(),
            content: "new text".into(),
            images: Vec::new(),
            attachments: Vec::new(),
        },
    );
    assert_eq!(
        serde_json::to_value(edit).unwrap(),
        serde_json::json!({"v":1,"id":10,"req":"edit_queued_prompt","session_id":"s","client_id":"ui","prompt_id":"p","content":"new text"})
    );
    for (outcome, wire) in [
        (QueuedPromptEditOutcome::Edited, "edited"),
        (QueuedPromptEditOutcome::InFlight, "in_flight"),
        (
            QueuedPromptEditOutcome::AlreadyDelivered,
            "already_delivered",
        ),
        (QueuedPromptEditOutcome::NotFound, "not_found"),
    ] {
        let frame = ServerFrame::reply(
            10,
            ApiEvent::QueuedPromptEdited {
                session_id: "s".into(),
                prompt_id: "p".into(),
                outcome,
            },
        );
        let value = serde_json::to_value(&frame).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"v":1,"reply_to":10,"ev":"queued_prompt_edited","session_id":"s","prompt_id":"p","outcome":wire})
        );
        assert_eq!(serde_json::from_value::<ServerFrame>(value).unwrap(), frame);
    }
    // Queued prompt snapshots carry the editing hold only when held.
    let prompt: QueuedPrompt = serde_json::from_value(serde_json::json!({
        "client_id": "p", "content": "hello", "mode": "after_yield"
    }))
    .unwrap();
    assert!(!prompt.editing);
    assert_eq!(
        serde_json::to_value(&prompt).unwrap(),
        serde_json::json!({"client_id":"p","content":"hello","mode":"after_yield"})
    );
}

#[test]
fn create_session_system_prompt_roundtrip_and_legacy_default() {
    let legacy = serde_json::json!({"req": "create_session"});
    let decoded: ApiRequest = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), legacy);
    for prompt in ["Custom system instructions\nwith unicode: 世界", ""] {
        let request = ApiRequest::CreateSession {
            agent_started: false,
            working_dir: None,
            system_prompt: Some(prompt.into()),
            tool_allowlist: None,
            read_only: false,
            followup_policy: None,
        };
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire["system_prompt"], prompt);
        assert_eq!(serde_json::from_value::<ApiRequest>(wire).unwrap(), request);
    }
}

#[test]
fn token_usage_preserves_cache_creation_and_accepts_legacy_frames() {
    let legacy = r#"{"v":1,"ev":"token_usage","session_id":"s1","input":10,"output":5,"cache_read_input":2}"#;
    let legacy_frame: ServerFrame = serde_json::from_str(legacy).unwrap();
    assert!(matches!(
        &legacy_frame.event,
        ApiEvent::TokenUsage {
            prompt_tokens: None,
            cache_creation_input: None,
            cache_write_ttls: None,
            pricing: None,
            ..
        }
    ));
    assert_eq!(serde_json::to_string(&legacy_frame).unwrap(), legacy);

    for cache_creation_input in [Some(0), Some(42)] {
        let frame = ServerFrame::event(ApiEvent::TokenUsage {
            session_id: "s1".into(),
            input: 10,
            output: 5,
            prompt_tokens: None,
            cache_read_input: Some(2),
            cache_creation_input,
            cache_write_ttls: None,
            pricing: None,
            effective_budget: None,
        });
        let wire = serde_json::to_value(&frame).unwrap();
        assert_eq!(wire["cache_creation_input"], cache_creation_input.unwrap());
        assert!(wire.get("cache_write_ttls").is_none());
        let decoded: ServerFrame = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded.event, frame.event);
    }
}

#[test]
fn completed_request_usage_keeps_zero_separate_from_unreported() {
    let wire = serde_json::json!({
        "v": 1, "ev": "request_usage", "session_id": "s1", "request_id": "r1",
        "provider": "openai", "model": "served-model", "input": 100, "output": null,
        "cache_read_input": 0
    });
    let decoded: ServerFrame = serde_json::from_value(wire.clone()).unwrap();
    assert!(matches!(
        decoded.event,
        ApiEvent::RequestUsage {
            input: Some(100),
            output: None,
            cache_read_input: Some(0),
            cache_creation_input: None,
            ..
        }
    ));
    assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
}

#[test]
fn send_message_preserves_attachments() {
    let input = serde_json::json!({"v":1,"id":1,"req":"send_message","session_id":"s1","content":"hello","attachments":[
        {"type":"file","name":"a.txt","mime":"text/plain","size":3,"data":"YWJj"},
        {"type":"pasted_text","text":"one\ntwo"},
        {"type":"future_attachment"}
    ]});
    let frame: ClientFrame = serde_json::from_value(input).unwrap();
    let output = serde_json::to_value(frame).unwrap();
    assert_eq!(output["attachments"][0]["name"], "a.txt");
    assert_eq!(output["attachments"][1]["text"], "one\ntwo");
}

#[test]
fn token_usage_roundtrips_price_coverage_and_lossless_decimal_nanos() {
    use UsagePricingStatus::{Metered, Partial, Unpriced};
    use serde_json::json;

    for (pricing, expected) in [
        (json!({"status":"partial"}), Partial),
        (json!({"status":"unpriced"}), Unpriced),
        (
            json!({"status":"metered","nanos":"0"}),
            Metered { nanos: 0 },
        ),
        (
            json!({"status":"metered","nanos":"18446744073709551615"}),
            Metered { nanos: u64::MAX },
        ),
    ] {
        let wire = json!({"v":1, "ev":"token_usage", "session_id":"s1",
            "input":0, "output":0, "prompt_tokens":0, "pricing":pricing});
        let frame: ServerFrame = serde_json::from_value(wire.clone()).unwrap();
        assert!(matches!(
            frame.event,
            ApiEvent::TokenUsage { pricing: Some(status), .. } if status == expected
        ));
        assert_eq!(serde_json::to_value(frame).unwrap(), wire);
    }
}

#[test]
fn token_usage_roundtrips_cache_write_ttls_without_changing_the_total() {
    let wire = serde_json::json!({
        "v": 1, "ev": "token_usage", "session_id": "s1", "input": 10, "output": 5,
        "cache_creation_input": 42, "cache_write_ttls": {"five_minutes": 0, "one_hour": 42}
    });
    let frame: ServerFrame = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(frame).unwrap(), wire);
}

#[test]
fn client_frame_wire_shape() {
    let frame = ClientFrame::new(
        7,
        ApiRequest::SendMessage {
            session_id: "s1".into(),
            content: "hi".into(),
            images: vec![],
            attachments: vec![],
            system_reminder: None,
            no_reply: false,
            resume_cache_pause: false,
        },
    );
    let json = serde_json::to_string(&frame).unwrap();
    assert_eq!(
        json,
        r#"{"v":1,"id":7,"req":"send_message","session_id":"s1","content":"hi"}"#
    );
}

#[test]
fn peer_user_message_is_a_session_stream_event() {
    let frame = ServerFrame::event(ApiEvent::PeerUserMessage {
        session_id: "s1".into(),
        content: "hello\n世界".into(),
    });
    let wire = r#"{"v":1,"ev":"peer_user_message","session_id":"s1","content":"hello\n世界"}"#;
    assert_eq!(serde_json::to_string(&frame).unwrap(), wire);
    assert_eq!(serde_json::from_str::<ServerFrame>(wire).unwrap(), frame);
}

#[test]
fn send_message_no_reply_wire_shape_and_legacy_default() {
    let frame = ClientFrame::new(
        8,
        ApiRequest::SendMessage {
            session_id: "s1".into(),
            content: "context".into(),
            images: vec![],
            attachments: vec![],
            system_reminder: None,
            no_reply: true,
            resume_cache_pause: false,
        },
    );
    let json = serde_json::to_string(&frame).unwrap();
    assert_eq!(
        json,
        r#"{"v":1,"id":8,"req":"send_message","session_id":"s1","content":"context","no_reply":true}"#
    );

    let legacy: ClientFrame = serde_json::from_str(
        r#"{"v":1,"id":9,"req":"send_message","session_id":"s1","content":"old","images":[]}"#,
    )
    .unwrap();
    assert!(matches!(
        legacy.request,
        ApiRequest::SendMessage {
            system_reminder: None,
            no_reply: false,
            resume_cache_pause: false,
            ..
        }
    ));
}

#[test]
fn soft_interrupt_images_wire_shape_and_legacy_default() {
    let frame = ClientFrame::new(
        10,
        ApiRequest::SoftInterrupt {
            session_id: "s1".into(),
            content: "look".into(),
            images: vec![("image/png".into(), "aW1hZ2U=".into())],
            urgent: true,
            client_id: None,
        },
    );
    assert_eq!(
        serde_json::to_string(&frame).unwrap(),
        r#"{"v":1,"id":10,"req":"soft_interrupt","session_id":"s1","content":"look","images":[["image/png","aW1hZ2U="]],"urgent":true}"#
    );

    let legacy: ClientFrame = serde_json::from_str(
        r#"{"v":1,"id":11,"req":"soft_interrupt","session_id":"s1","content":"old"}"#,
    )
    .unwrap();
    assert!(matches!(
        legacy.request,
        ApiRequest::SoftInterrupt {
            images,
            urgent: false,
            ..
        } if images.is_empty()
    ));
}

#[test]
fn soft_interrupt_ids_requests_and_events_wire_shape() {
    let frame = ClientFrame::new(
        12,
        ApiRequest::SoftInterrupt {
            session_id: "s1".into(),
            content: "steer".into(),
            images: vec![],
            urgent: false,
            client_id: Some("f1".into()),
        },
    );
    assert_eq!(
        serde_json::to_string(&frame).unwrap(),
        r#"{"v":1,"id":12,"req":"soft_interrupt","session_id":"s1","content":"steer","urgent":false,"client_id":"f1"}"#
    );

    // Unfiltered cancel keeps the legacy shape; the filter is additive.
    let all: ClientFrame =
        serde_json::from_str(r#"{"v":1,"id":13,"req":"cancel_soft_interrupts","session_id":"s1"}"#)
            .unwrap();
    assert_eq!(
        all.request,
        ApiRequest::CancelSoftInterrupts {
            session_id: "s1".into(),
            client_ids: None
        }
    );
    let some = ClientFrame::new(
        14,
        ApiRequest::CancelSoftInterrupts {
            session_id: "s1".into(),
            client_ids: Some(vec!["f1".into()]),
        },
    );
    assert_eq!(
        serde_json::to_string(&some).unwrap(),
        r#"{"v":1,"id":14,"req":"cancel_soft_interrupts","session_id":"s1","client_ids":["f1"]}"#
    );
    let injected = ServerFrame::event(ApiEvent::SoftInterruptInjected {
        author: None,
        timestamp_ms: None,
        session_id: "s1".into(),
        content: None,
        client_ids: vec!["f1".into(), "f2".into()],
        point: "D".into(),
        tools_skipped: None,
        display_role: None,
    });
    let legacy = r#"{"v":1,"ev":"soft_interrupt_injected","session_id":"s1","client_ids":["f1","f2"],"point":"D"}"#;
    assert_eq!(serde_json::to_string(&injected).unwrap(), legacy);
    assert_eq!(
        serde_json::from_str::<ServerFrame>(legacy).unwrap(),
        injected
    );

    let cancelled = ServerFrame::reply(
        14,
        ApiEvent::SoftInterruptsCancelled {
            cancelled: vec!["f1".into()],
            not_queued: vec![],
        },
    );
    assert_eq!(
        serde_json::to_string(&cancelled).unwrap(),
        r#"{"v":1,"reply_to":14,"ev":"soft_interrupts_cancelled","cancelled":["f1"],"not_queued":[]}"#
    );

    let moved = ServerFrame::reply(
        15,
        ApiEvent::BackgroundToolResult {
            moved: true,
            tool_call_id: Some("call_1".into()),
            tool_name: Some("bash".into()),
        },
    );
    assert_eq!(
        serde_json::to_string(&moved).unwrap(),
        r#"{"v":1,"reply_to":15,"ev":"background_tool_result","moved":true,"tool_call_id":"call_1","tool_name":"bash"}"#
    );

    // A turn with nothing left queued keeps the legacy `turn_done` shape.
    let done = ServerFrame::event(ApiEvent::TurnDone {
        session_id: "s1".into(),
        success: None,
        stop_reason: None,
        pending_soft_interrupts: None,
    });
    assert_eq!(
        serde_json::to_string(&done).unwrap(),
        r#"{"v":1,"ev":"turn_done","session_id":"s1"}"#
    );
}

#[test]
fn server_frame_wire_shape() {
    let frame = ServerFrame::reply(
        3,
        ApiEvent::HelloOk {
            runtime_identity: None,
            version: 1,
            server: "jcode/0.55.1".into(),
            capabilities: vec![],
        },
    );
    let json = serde_json::to_string(&frame).unwrap();
    assert_eq!(
        json,
        r#"{"v":1,"reply_to":3,"ev":"hello_ok","version":1,"server":"jcode/0.55.1"}"#
    );
}

#[test]
fn unknown_event_kind_is_skippable() {
    let json = r#"{"v":1,"ev":"some_future_event","payload":123}"#;
    let frame: ServerFrame = serde_json::from_str(json).unwrap();
    assert_eq!(frame.event, ApiEvent::Unknown);
}

#[test]
fn unknown_fields_are_ignored() {
    let json = r#"{"v":1,"ev":"turn_done","session_id":"s1","future_field":true}"#;
    let frame: ServerFrame = serde_json::from_str(json).unwrap();
    assert_eq!(
        frame.event,
        ApiEvent::TurnDone {
            session_id: "s1".into(),
            success: None,
            stop_reason: None,
            pending_soft_interrupts: None,
        }
    );
}

#[test]
fn transcribe_audio_wire_shape_and_debug_hides_the_recording() {
    let request = ClientFrame::new(
        7,
        ApiRequest::TranscribeAudio {
            wav: "UklGRg==".into(),
            language: Some("en".into()),
        },
    );
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        serde_json::json!({"v":1,"id":7,"req":"transcribe_audio","wav":"UklGRg==","language":"en"})
    );
    let no_language: ClientFrame =
        serde_json::from_str(r#"{"v":1,"id":8,"req":"transcribe_audio","wav":"AA=="}"#).unwrap();
    assert!(matches!(
        no_language.request,
        ApiRequest::TranscribeAudio { language: None, .. }
    ));
    assert!(!format!("{request:?}").contains("UklGRg"));

    let reply = ServerFrame::reply(
        7,
        ApiEvent::AudioTranscript {
            text: "hello".into(),
        },
    );
    assert_eq!(
        serde_json::to_value(&reply).unwrap(),
        serde_json::json!({"v":1,"reply_to":7,"ev":"audio_transcript","text":"hello"})
    );
    let error = ServerFrame::reply(
        7,
        ApiEvent::Error {
            code: ErrorCode::AudioTooLarge,
            message: "too big".into(),
        },
    );
    assert_eq!(
        serde_json::to_value(&error).unwrap()["code"],
        "audio_too_large"
    );
    assert_eq!(
        MAX_TRANSCRIBE_WAV_BASE64_BYTES,
        MAX_TRANSCRIBE_WAV_BYTES.div_ceil(3) * 4
    );
}

#[test]
fn request_roundtrip() {
    let reqs = [
        ApiRequest::ListDraftModels,
        ApiRequest::ListDraftSkills { working_dir: None },
        ApiRequest::ListDraftSkills {
            working_dir: Some("/work".into()),
        },
        ApiRequest::ListProjectDirectories {
            directory: "/work".into(),
        },
        ApiRequest::TranscribeAudio {
            wav: "AA==".into(),
            language: None,
        },
        ApiRequest::Hello {
            min_version: 1,
            max_version: 1,
            client: "test/0".into(),
            supports_inline_html: false,
            supports_tool_output_delta: false,
            supports_user_response: false,
            supports_applets: None,
        },
        ApiRequest::ListSessions {
            include_archived: false,
            limit: None,
        },
        ApiRequest::ArchiveSession {
            session_id: "s1".into(),
        },
        ApiRequest::RestoreSession {
            session_id: "s1".into(),
        },
        ApiRequest::SetRetentionPolicy {
            archive_after_days: Some(30),
        },
        ApiRequest::CreateSession {
            agent_started: false,
            working_dir: None,
            system_prompt: None,
            tool_allowlist: None,
            read_only: false,
            followup_policy: None,
        },
        ApiRequest::AttachSession {
            session_id: "s1".into(),
        },
        ApiRequest::Cancel {
            session_id: "s1".into(),
        },
        ApiRequest::PermissionResponse {
            session_id: "s1".into(),
            request_id: "p1".into(),
            decision: PermissionDecision::Allow,
        },
        ApiRequest::GetRuntimeInfo {
            session_id: "s1".into(),
        },
        ApiRequest::SetApiKey {
            provider: "gemini".into(),
            api_key: "secret".into(),
        },
        ApiRequest::ClearApiKey {
            provider: "gemini".into(),
        },
        ApiRequest::SessionGitHead {
            session_id: "s1".into(),
        },
        ApiRequest::ReplaceSessionFile {
            session_id: "s1".into(),
            path: "src/a".into(),
            expected_sha256: "a".repeat(64),
            content: Some("new".into()),
        },
        ApiRequest::ReadFile {
            session_id: "s1".into(),
            path: "src/lib.rs".into(),
            max_bytes: Some(1024),
        },
        ApiRequest::ListDirectory {
            session_id: "s1".into(),
            path: "src".into(),
        },
        ApiRequest::FindFiles {
            session_id: "s1".into(),
            query: "lib".into(),
            limit: Some(10),
        },
        ApiRequest::SearchText {
            session_id: "s1".into(),
            query: "needle".into(),
            path: Some("src".into()),
            limit: Some(10),
        },
        ApiRequest::FileStatus {
            session_id: "s1".into(),
            path: "src/lib.rs".into(),
        },
        ApiRequest::GetTodoState {
            session_id: "s1".into(),
        },
        ApiRequest::AckTodoFollowUp {
            session_id: "s1".into(),
            effects: jcode_todo_policy::TodoEffects {
                clear_gate_observations: true,
                mark_long_session_review_delivered: false,
            },
        },
        ApiRequest::Ping,
    ];
    for req in reqs {
        let frame = ClientFrame::new(1, req);
        let json = serde_json::to_string(&frame).unwrap();
        let back: ClientFrame = serde_json::from_str(&json).unwrap();
        assert_eq!(frame, back);
    }
}

#[test]
fn client_handshake_over_in_memory_pipe() {
    let reply = serde_json::to_string(&ServerFrame::reply(
        1,
        ApiEvent::HelloOk {
            runtime_identity: None,
            version: 1,
            server: "jcode/test".into(),
            capabilities: vec!["sessions".into()],
        },
    ))
    .unwrap()
        + "\n";
    let mut out: Vec<u8> = Vec::new();
    let mut client = HarnessClient::new(std::io::BufReader::new(reply.as_bytes()), &mut out);
    let frame = client.hello("test-client/0.1").unwrap();
    match frame.event {
        ApiEvent::HelloOk { version, .. } => assert_eq!(version, 1),
        other => panic!("unexpected event: {other:?}"),
    }
    let sent = String::from_utf8(out).unwrap();
    assert!(sent.contains(r#""req":"hello""#), "sent: {sent}");
}

/// The TypeScript SDK mirrors these enums by hand, so a variant added here
/// without a matching entry in `sdk/typescript/src/protocol.ts` silently
/// leaves every JS client unable to name the new frame. Checking from the
/// Rust side means the guard runs in the normal `cargo test` suite, where
/// the change is actually being made, rather than only in the SDK's own
/// Node tests which a Rust-only contributor never runs. This reads the current
/// workspace's SDK rather than a published package.
#[test]
fn typescript_sdk_lists_every_variant() {
    let Some(sdk) = sdk_protocol_source() else {
        // Absent in vendored/packaged builds: nothing to check.
        return;
    };
    for (file, enum_name) in [("requests.rs", "ApiRequest"), ("events.rs", "ApiEvent")] {
        for variant in enum_variants(file, enum_name) {
            assert!(
                sdk.contains(&format!("\"{variant}\"")),
                "{enum_name}::{variant} is missing from sdk/typescript/src/protocol.ts; \
                 add it to the union and to KNOWN_*_KINDS"
            );
        }
    }
}

fn sdk_protocol_source() -> Option<String> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../sdk/typescript/src/protocol.ts");
    std::fs::read_to_string(path).ok()
}

/// Tag parity is not enough: a variant can keep its name and gain a field,
/// and every JS client would then be unable to read the new data while all
/// existing tests stay green. Renaming a field is worse, because the SDK
/// keeps compiling against a name the wire no longer carries. Check the
/// payload shape too, from the same side the change is made on.
#[test]
fn typescript_sdk_lists_every_field() {
    let Some(sdk) = sdk_protocol_source() else {
        return;
    };
    for (file, enum_name, tag) in [
        ("requests.rs", "ApiRequest", "req"),
        ("events.rs", "ApiEvent", "ev"),
    ] {
        for (variant, fields) in enum_variant_fields(file, enum_name) {
            let Some(block) = sdk_variant_block(&sdk, tag, &variant) else {
                panic!(
                    "{enum_name}::{variant} has no `{tag}: \"{variant}\"` member in \
                     sdk/typescript/src/protocol.ts"
                );
            };
            for field in fields {
                assert!(
                    block.contains(&format!("{field}:")) || block.contains(&format!("{field}?:")),
                    "{enum_name}::{variant}.{field} is missing from its TypeScript member \
                     in sdk/typescript/src/protocol.ts:\n{block}"
                );
            }
        }
    }
}

#[test]
fn typescript_sdk_names_the_flattened_codemode_fields() {
    let Some(sdk) = sdk_protocol_source() else {
        return;
    };
    let live = sdk_variant_block(&sdk, "ev", "tool_done").unwrap();
    let (_, history) = sdk.split_once("export interface HistoryTool {").unwrap();
    let (history, _) = history.split_once('}').unwrap();
    for row in [live.as_str(), history] {
        for field in [
            "codemode_status?",
            "codemode_calls?",
            "codemode_calls_omitted?",
            "report_body_bytes?",
        ] {
            assert!(row.contains(field), "missing {field} in {row}");
        }
    }
    let (_, call) = sdk.split_once("export interface CodemodeCall {").unwrap();
    let (call, _) = call.split_once('}').unwrap();
    assert!(call.contains("preview?: string"));
    assert!(call.contains("diagnostic?: string"));
}

#[test]
fn typescript_context_breakdown_matches_flattened_wire_payload() {
    let Some(sdk) = sdk_protocol_source() else {
        return;
    };
    use ContextBreakdownKind::*;
    let event = ApiEvent::ContextBreakdown {
        breakdown: ContextBreakdown {
            meter: Some(ContextMeter {
                long_context_pricing_above_input_tokens: Some(272_000),
                ..Default::default()
            }),
            residual_tokens: Some(-1_000),
            on_demand_tools: Some(ContextOnDemandTools {
                mcp_tools: 3,
                other_tools: 1,
                estimated_tokens: 900,
            }),
            session_id: None,
            model: None,
            total_tokens: None,
            limit_tokens: None,
            estimated: true,
            categories: [
                SystemPrompt,
                BuiltinTools,
                SkillsModes,
                DynamicTools,
                Agents,
                Conversation,
                Snapcompact,
                Unattributed,
            ]
            .into_iter()
            .map(|kind| ContextBreakdownCategory { kind, tokens: None })
            .collect(),
            action_forecast: Some(ContextActionForecast {
                current_tokens: Some(40_000),
                compact: None,
                shake: None,
                compact_measurement: Some(ContextActionMeasurement {
                    before_tokens: 40_000,
                    after_tokens: 10_000,
                }),
                compact_status: None,
                shake_status: Some(ContextActionStatus::NoEligible),
            }),
            conversation: Some(ContextConversationBreakdown {
                total_tokens: Some(30_000),
                parts: vec![ContextConversationPart {
                    kind: jcode_message_types::ConversationPart::ToolResults,
                    tokens: 30_000,
                    tools: vec![ContextConversationTool {
                        name: "bash".into(),
                        tokens: 12_000,
                    }],
                }],
            }),
        },
    };
    let wire = serde_json::to_value(event).unwrap();
    let block = sdk_variant_block(&sdk, "ev", "context_breakdown").unwrap();
    for key in wire.as_object().unwrap().keys() {
        assert!(
            block.contains(&format!("{key}:")) || block.contains(&format!("{key}?:")),
            "missing wire field {key}"
        );
    }
    assert_eq!(
        wire["action_forecast"]["compact_measurement"]["before_tokens"],
        40_000
    );
    assert_eq!(
        wire["action_forecast"]["compact_measurement"]["after_tokens"],
        10_000
    );
    assert_eq!(wire["action_forecast"]["shake_status"], "no_eligible");
    let forecast = sdk
        .split_once("export interface ContextActionForecast {")
        .unwrap()
        .1
        .split_once('}')
        .unwrap()
        .0;
    for key in wire["action_forecast"].as_object().unwrap().keys() {
        assert!(
            forecast.contains(&format!("{key}:")) || forecast.contains(&format!("{key}?:")),
            "missing context action forecast field {key}"
        );
    }
    assert!(!block.contains("breakdown:"));
    let meter = sdk.split_once("export interface ContextMeter {").unwrap().1;
    let meter = meter.split_once('}').unwrap().0;
    for key in wire["meter"].as_object().unwrap().keys() {
        assert!(
            meter.contains(&format!("{key}:")) || meter.contains(&format!("{key}?:")),
            "missing context meter field {key}"
        );
    }
    let kinds = sdk
        .split_once("export type ContextBreakdownKind =")
        .unwrap()
        .1;
    let kinds = kinds.split_once(';').unwrap().0;
    for category in wire["categories"].as_array().unwrap() {
        let kind = &category["kind"];
        assert!(kinds.contains(&kind.to_string()), "missing category {kind}");
    }
}

/// The `{ ev: "tag"; ... }` object literal for one variant, braces balanced.
fn sdk_variant_block(sdk: &str, tag: &str, variant: &str) -> Option<String> {
    let needle = format!("{tag}: \"{variant}\"");
    let hit = sdk.find(&needle)?;
    let open = sdk[..hit].rfind('{')?;
    let mut depth = 0usize;
    for (offset, ch) in sdk[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(sdk[open..open + offset + 1].to_string());
                }
            }
            _ => {}
        }
    }
    None
}

/// Snake-cased variant names paired with their serialized field names.
fn enum_variant_fields(file: &str, enum_name: &str) -> Vec<(String, Vec<String>)> {
    let body = enum_body(file, enum_name);
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    let mut flattened = false;
    for line in body.lines() {
        let Some(rest) = line.strip_prefix("    ") else {
            continue;
        };
        if rest.starts_with(' ') {
            if rest.trim() == "#[serde(flatten)]" {
                flattened = true;
                continue;
            }
            if let Some((_, fields)) = out.last_mut()
                && let Some(name) = field_name(rest)
            {
                // Serde serializes the inner fields, not the Rust wrapper name.
                if !std::mem::take(&mut flattened) {
                    fields.push(name);
                }
            }
            continue;
        }
        let name: String = rest
            .chars()
            .take_while(|ch| ch.is_ascii_alphanumeric())
            .collect();
        let Some(first) = name.chars().next() else {
            continue;
        };
        if !first.is_ascii_uppercase() || name == "Unknown" {
            continue;
        }
        let inline = rest
            .split_once('{')
            .and_then(|(_, tail)| tail.rsplit_once('}'))
            .map(|(inner, _)| {
                inner
                    .split(',')
                    .filter_map(|part| field_name(part.trim()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        out.push((snake_case(&name), inline));
    }
    out
}

/// `name` from a `name: Type` field line, skipping attributes and comments.
fn field_name(line: &str) -> Option<String> {
    let line = line.trim();
    if line.starts_with('#') || line.starts_with("//") || line.is_empty() {
        return None;
    }
    let (name, _) = line.split_once(':')?;
    let name = name.trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return None;
    }
    Some(name.to_string())
}

fn enum_body(file: &str, enum_name: &str) -> String {
    let source = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join(file),
    )
    .expect("read API source");
    let start = source
        .find(&format!("pub enum {enum_name} {{"))
        .expect("enum present");
    let body = &source[start..];
    let end = body.find("\n}").unwrap_or(body.len());
    body[..end].to_string()
}

/// Snake-cased variant names of `enum_name`, excluding the `Unknown` catch-all.
fn enum_variants(file: &str, enum_name: &str) -> Vec<String> {
    let source = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join(file),
    )
    .expect("read API source");
    let start = source
        .find(&format!("pub enum {enum_name} {{"))
        .expect("enum present");
    let body = &source[start..];
    let end = body.find("\n}").unwrap_or(body.len());
    body[..end]
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("    ")?;
            if rest.starts_with(' ') {
                return None;
            }
            let name: String = rest
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric())
                .collect();
            let mut chars = name.chars();
            let first = chars.next()?;
            if !first.is_ascii_uppercase() || name == "Unknown" {
                return None;
            }
            Some(snake_case(&name))
        })
        .collect()
}

fn snake_case(name: &str) -> String {
    let mut out = String::new();
    for (index, ch) in name.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if index > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

#[test]
fn session_recovery_wire_shape_roundtrips_optional_notice() {
    for reconnect_notice in [None, Some("reconnected".into())] {
        let frame = ServerFrame::event(ApiEvent::SessionRecovery {
            session_id: "s1".into(),
            continuation_message: "continue task".into(),
            reconnect_notice: reconnect_notice.clone(),
        });
        let wire = serde_json::to_value(&frame).unwrap();
        assert_eq!(wire["ev"], "session_recovery");
        assert_eq!(wire["session_id"], "s1");
        assert_eq!(wire["continuation_message"], "continue task");
        assert_eq!(
            wire.get("reconnect_notice").is_some(),
            reconnect_notice.is_some()
        );
        assert!(wire.get("reply_to").is_none());
        assert_eq!(serde_json::from_value::<ServerFrame>(wire).unwrap(), frame);
    }
}

#[test]
fn hidden_system_reminder_wire_shape_and_legacy_default() {
    let frame = ClientFrame::new(
        12,
        ApiRequest::SendMessage {
            session_id: "s1".into(),
            content: String::new(),
            system_reminder: Some("continue task".into()),
            images: vec![],
            attachments: vec![],
            no_reply: false,
            resume_cache_pause: false,
        },
    );
    let wire = serde_json::to_value(&frame).unwrap();
    assert_eq!(wire["content"], "");
    assert_eq!(wire["system_reminder"], "continue task");
    assert!(wire.get("no_reply").is_none());
    assert_eq!(serde_json::from_value::<ClientFrame>(wire).unwrap(), frame);
    let legacy: ClientFrame = serde_json::from_str(
        r#"{"v":1,"id":13,"req":"send_message","session_id":"s1","content":"hello"}"#,
    )
    .unwrap();
    assert!(matches!(
        legacy.request,
        ApiRequest::SendMessage {
            system_reminder: None,
            ..
        }
    ));
}

#[test]
fn side_panel_state_shared_types_roundtrip() {
    let snapshot = SidePanelSnapshot {
        focus_revision: 0,
        focused_page_id: Some("notes".into()),
        pages: vec![SidePanelPage {
            id: "notes".into(),
            title: "Notes".into(),
            file_path: "/notes.md".into(),
            content: "# Hello\n```mermaid\ngraph LR; A-->B\n```".into(),
            source: SidePanelPageSource::LinkedFile,
            updated_at_ms: 42,
            ..Default::default()
        }],
    };
    let mut pdf_snapshot = snapshot.clone();
    pdf_snapshot.focus_revision = 123;
    pdf_snapshot.pages[0].format = jcode_side_panel_types::SidePanelPageFormat::Pdf;
    pdf_snapshot.pages[0].pdf_data = Some("JVBERi0xLjQKJSVFT0Y=".into());
    pdf_snapshot.pages[0].content = "PDF document fallback".into();
    for snapshot in [snapshot, pdf_snapshot, SidePanelSnapshot::default()] {
        let frame = ServerFrame::event(ApiEvent::SidePanelState {
            session_id: "s1".into(),
            snapshot,
        });
        let wire = serde_json::to_value(&frame).unwrap();
        assert_eq!(wire["ev"], "side_panel_state");
        assert_eq!(wire["session_id"], "s1");
        assert_eq!(serde_json::from_value::<ServerFrame>(wire).unwrap(), frame);
    }
}

#[test]
fn text_framing_is_additive_and_accepts_unframed_legacy_deltas() {
    let old = r#"{"v":1,"ev":"text_delta","session_id":"s1","text":"hello"}"#;
    let frame: ServerFrame = serde_json::from_str(old).unwrap();
    assert!(matches!(
        frame.event,
        ApiEvent::TextDelta {
            message_id: None,
            ..
        }
    ));
    assert_eq!(serde_json::to_string(&frame).unwrap(), old);
    for event in [
        ApiEvent::TextDelta {
            session_id: "s1".into(),
            text: "hi".into(),
            message_id: Some("m1".into()),
        },
        ApiEvent::TextDone {
            session_id: "s1".into(),
            message_id: Some("m1".into()),
        },
        ApiEvent::TextReplace {
            session_id: "s1".into(),
            text: "".into(),
            message_id: Some("m1".into()),
        },
    ] {
        let frame = ServerFrame::event(event);
        let wire = serde_json::to_value(&frame).unwrap();
        assert_eq!(wire["message_id"], "m1");
        assert_eq!(
            serde_json::from_value::<ServerFrame>(wire).unwrap().event,
            frame.event
        );
    }
}

#[test]
fn session_tool_control_wire_shapes_and_defaults() {
    use serde_json::json;
    for tools in [
        json!({}),
        json!({"enabled":null}),
        json!({"enabled":[]}),
        json!({"enabled":["read"],"disabled":["bash"],"custom":[{"name":"lookup","description":"Look up","parameters":{"type":"object"}}]}),
    ] {
        let wire = json!({"v":1,"id":1,"req":"configure_tools","session_id":"s1","tools":tools});
        let frame: ClientFrame = serde_json::from_value(wire).unwrap();
        let ApiRequest::ConfigureTools { tools: config, .. } = &frame.request else {
            panic!()
        };
        assert_eq!(
            config.enabled,
            tools
                .get("enabled")
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value(v.clone()).unwrap())
        );
        assert_eq!(
            serde_json::from_value::<ClientFrame>(serde_json::to_value(&frame).unwrap()).unwrap(),
            frame
        );
    }
    for wire in [
        json!({"v":1,"id":2,"req":"list_tools","session_id":"s1"}),
        json!({"v":1,"id":3,"req":"tool_result","session_id":"s1","call_id":"c1","output":"ok"}),
        json!({"v":1,"id":4,"req":"tool_result","session_id":"s1","call_id":"c1","output":"","error":"failed"}),
    ] {
        let frame: ClientFrame = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(frame).unwrap(), wire);
    }
    for wire in [
        json!({"v":1,"reply_to":2,"ev":"tools","session_id":"s1","tools":[{"name":"read","description":"Read file","parameters":{"type":"object"}}]}),
        json!({"v":1,"ev":"tool_call","session_id":"s1","call_id":"c1","name":"lookup","input":{"key":1}}),
    ] {
        let frame: ServerFrame = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(frame).unwrap(), wire);
    }
    for parameters in [json!(null), json!([]), json!("object"), json!(42)] {
        assert!(
            serde_json::from_value::<SessionToolDefinition>(
                json!({"name":"bad","description":"bad","parameters":parameters})
            )
            .is_err()
        );
    }
    assert_eq!(
        serde_json::to_value(ToolConfiguration::default()).unwrap(),
        json!({})
    );
}

#[test]
fn turn_stopped_schema_and_future_reason_compatibility() {
    for reason in [
        "interrupted",
        "failure",
        "crash",
        "provider_guardrail",
        "limit_reached",
    ] {
        let wire = serde_json::json!({"v":1,"ev":"turn_stopped","session_id":"s1","reason":reason,"message":"Explanation"});
        let frame: ServerFrame = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(frame).unwrap(), wire);
    }
    let wire = serde_json::json!({"v":1,"ev":"turn_stopped","session_id":"s1","reason":"future_reason","message":"Explanation","provider_stop_reason":"refusal"});
    let frame: ServerFrame = serde_json::from_value(wire).unwrap();
    assert!(
        matches!(frame.event, ApiEvent::TurnStopped { reason: TurnStopReason::Unknown, provider_stop_reason: Some(reason), .. } if reason == "refusal")
    );
    let done: ServerFrame =
        serde_json::from_value(serde_json::json!({"v":1,"ev":"turn_done","session_id":"s1"}))
            .unwrap();
    assert!(matches!(done.event, ApiEvent::TurnDone { .. }));
}

include!("context_wire_tests.rs");

include!("memory_wire_tests.rs");
