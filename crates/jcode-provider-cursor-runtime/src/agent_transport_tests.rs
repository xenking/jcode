use super::*;

#[test]
fn reasoning_progress_extends_the_deadline_not_heartbeats() {
    let start = Instant::now();
    let seconds = Duration::from_secs;
    let mut deadline = ProgressDeadline::new("gemini-4-neon", start);
    assert_eq!(
        deadline.remaining(start + seconds(120), false, 0),
        seconds(180)
    );
    deadline.mark_progress(start + seconds(250));
    assert_eq!(
        deadline.remaining(start + seconds(300), false, 0),
        seconds(250)
    );
    assert!(deadline.remaining(start + seconds(550), false, 0).is_zero());
    assert_eq!(
        deadline.remaining(start + seconds(251), true, 0),
        seconds(29)
    );
    assert_eq!(
        deadline.remaining(start + seconds(251), true, 1),
        seconds(299)
    );
    let non_reasoning = ProgressDeadline::new("other-model", start);
    assert!(
        non_reasoning
            .remaining(start + seconds(120), false, 0)
            .is_zero()
    );
}

#[test]
fn usable_model_decoder_reads_wire_ids_and_deduplicates() {
    let response = ["composer-2.5", "gpt-5.4-high", "composer-2.5"]
        .into_iter()
        .flat_map(|model| field_ld(1, &field_str(1, model)))
        .collect::<Vec<_>>();
    assert_eq!(
        crate::decode_agent_models(&response).unwrap(),
        vec!["composer-2.5", "gpt-5.4-high"]
    );
}

/// Issue #1226 and the Cursor support guidance: the AgentService accepts
/// only base ids, with speed/effort carried as separate params.
#[test]
fn resolve_model_id_reduces_composite_ids_to_base_ids() {
    let cases = [
        // Cursor rejects bare `grok-4.6` (ERROR_BAD_MODEL_NAME); its
        // catalog only serves the `cursor-grok-4.6-*` ids.
        (
            "cursor-grok-4.6-high-fast",
            "cursor-grok-4.6-high-fast",
            true,
        ),
        ("grok-4.6", "cursor-grok-4.6-high", false),
        ("grok-4.7", "grok-4.7", false),
        ("claude-opus-5-thinking-high", "claude-opus-5", false),
        ("claude-opus-5-thinking-high-fast", "claude-opus-5", true),
        ("gpt-5.4-high", "gpt-5.4", false),
        ("gpt-5.6-sol-xhigh", "gpt-5.6-sol", false),
        ("gemini-3.7-flash-high", "gemini-3.7-flash", false),
        ("gemini-3.1-pro", "gemini-3.1-pro", false),
        ("sonnet-4.6", "sonnet-4.6", false),
        ("cursor:grok-4.6", "cursor-grok-4.6-high", false),
    ];
    for (input, id, fast) in cases {
        assert_eq!(
            resolve_model_id(input, None),
            ResolvedModel {
                id: id.to_string(),
                fast
            },
            "{input}"
        );
    }
}

/// Cursor: `composer-2.5` with no params defaults to the Fast variant.
/// Live catalog (GetUsableModels, 2026-09-29): exact ids pass through,
/// base ids map to the variant Cursor labels with the plain model name.
#[test]
fn resolve_model_id_uses_live_catalog_ids() {
    let catalog: Vec<String> = [
        "composer-2.5",
        "composer-2.5-fast",
        "grok-4.7-high",
        "grok-4.7-high-fast",
        "grok-4.7-low",
        "cursor-grok-4.6-low",
        "cursor-grok-4.6-high",
        "cursor-grok-4.6-high-fast",
        "cursor-grok-4.6-xhigh",
        "claude-opus-5-5-low",
        "claude-opus-5-5-high",
        "claude-opus-5-5-high-fast",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let r = |m: &str, f: Option<bool>| resolve_model_id_with_catalog(m, f, &catalog);

    // Exact ids are sent verbatim.
    assert_eq!(r("cursor-grok-4.6-xhigh", None).id, "cursor-grok-4.6-xhigh");
    assert_eq!(r("grok-4.7-low", None).id, "grok-4.7-low");
    // Bare base ids Cursor rejects map onto the catalog.
    assert_eq!(r("grok-4.6", None).id, "cursor-grok-4.6-high");
    assert_eq!(r("grok-4.6", Some(true)).id, "cursor-grok-4.6-high-fast");
    assert_eq!(r("cursor:grok-4.6", None).id, "cursor-grok-4.6-high");
    assert_eq!(r("claude-opus-5-5", None).id, "claude-opus-5-5-high");
    assert_eq!(r("grok-4.7", None).id, "grok-4.7-high");
    // /fast toggles between catalog siblings.
    let fast = r("cursor-grok-4.6-high", Some(true));
    assert_eq!(
        (fast.id.as_str(), fast.fast),
        ("cursor-grok-4.6-high-fast", true)
    );
    let slow = r("cursor-grok-4.6-high-fast", Some(false));
    assert_eq!(
        (slow.id.as_str(), slow.fast),
        ("cursor-grok-4.6-high", false)
    );
    // Composer keeps its Fast default.
    let composer = r("composer-2.5", None);
    assert_eq!(
        (composer.id.as_str(), composer.fast),
        ("composer-2.5", true)
    );
    // Unknown models fall back to the base id.
    assert_eq!(r("gpt-5.4-high", None).id, "gpt-5.4");
}

#[test]
fn composer_defaults_to_fast_and_respects_override() {
    assert!(resolve_model_id("composer-2.5", None).fast);
    assert_eq!(
        resolve_model_id("composer-2.5-fast", None).id,
        "composer-2.5"
    );
    assert_eq!(resolve_model_id("composer-2-fast", None).id, "composer-2");
    assert!(!resolve_model_id("composer-2.5", Some(false)).fast);
    assert!(resolve_model_id("grok-4.6", Some(true)).fast);
    assert!(!resolve_model_id("grok-4.6-high-fast", Some(false)).fast);
}

#[test]
fn run_request_encodes_base_id_and_fast_param() {
    let frame = build_run_frames(
        "hi",
        &[],
        &resolve_model_id("cursor-grok-4.6-high-fast", None),
        "/tmp",
        &[],
        "req",
    )
    .into_iter()
    .next()
    .unwrap();
    let (_, payload, _) = next_frame(&frame).unwrap().unwrap();
    let run_request = iter_fields(&payload)
        .find(|field| field.field == 1 && field.wire == 2)
        .unwrap();
    let requested_model = iter_fields(run_request.data)
        .find(|field| field.field == 9 && field.wire == 2)
        .unwrap();
    let id = iter_fields(requested_model.data)
        .find(|field| field.field == 1 && field.wire == 2)
        .and_then(|field| std::str::from_utf8(field.data).ok());
    assert_eq!(id, Some("cursor-grok-4.6-high-fast"));
    let fast = iter_fields(requested_model.data)
        .find(|field| field.field == 3 && field.wire == 2)
        .and_then(|meta| {
            iter_fields(meta.data)
                .find(|field| field.field == 2 && field.wire == 2)
                .and_then(|field| std::str::from_utf8(field.data).ok())
        });
    assert_eq!(fast, Some("true"));
}

#[test]
fn user_message_carries_images_in_selected_context() {
    let png = vec![0x89, b'P', b'N', b'G', 0, 1, 2, 3];
    let images = [crate::CursorImage {
        mime_type: "image/png".to_string(),
        data: png.clone(),
    }];
    let frame = build_run_frames(
        "look",
        &images,
        &resolve_model_id("composer-2.5", None),
        "/tmp",
        &[],
        "request-id",
    )
    .remove(0);
    let (_, payload, _) = next_frame(&frame).unwrap().unwrap();
    let nested = |data: &'static [u8], field: u64| {
        iter_fields(data)
            .find(move |f| f.field == field && f.wire == 2)
            .unwrap()
            .data
    };
    let payload: &'static [u8] = Box::leak(payload.into_boxed_slice());
    let run_request = nested(payload, 1);
    let user_message = nested(nested(nested(run_request, 2), 1), 1);
    assert_eq!(nested(user_message, 1), b"look");
    let selected = nested(nested(user_message, 3), 1);
    assert_eq!(nested(selected, 7), b"image/png");
    assert_eq!(nested(selected, 8), png.as_slice());
}

#[test]
fn run_request_uses_current_model_metadata_shape() {
    let frame = build_run_frames(
        "hello",
        &[],
        &resolve_model_id("composer-2.5", Some(false)),
        "/tmp",
        &[],
        "request-id",
    )
    .into_iter()
    .next()
    .unwrap();
    let (_, payload, _) = next_frame(&frame).unwrap().unwrap();
    let run_request = iter_fields(&payload)
        .find(|field| field.field == 1 && field.wire == 2)
        .unwrap();

    let requested_model = iter_fields(run_request.data)
        .find(|field| field.field == 9 && field.wire == 2)
        .unwrap();
    assert_eq!(
        iter_fields(requested_model.data)
            .find(|field| field.field == 1 && field.wire == 2)
            .and_then(|field| std::str::from_utf8(field.data).ok()),
        Some("composer-2.5")
    );
    let fast_metadata = iter_fields(requested_model.data)
        .find(|field| field.field == 3 && field.wire == 2)
        .unwrap();
    assert_eq!(
        iter_fields(fast_metadata.data)
            .find(|field| field.field == 1 && field.wire == 2)
            .and_then(|field| std::str::from_utf8(field.data).ok()),
        Some("fast")
    );
    assert_eq!(
        iter_fields(fast_metadata.data)
            .find(|field| field.field == 2 && field.wire == 2)
            .and_then(|field| std::str::from_utf8(field.data).ok()),
        Some("false")
    );
    assert!(iter_fields(run_request.data).any(|field| field.field == 3 && field.wire == 2));

    let catalog_entries = iter_fields(run_request.data)
        .filter(|field| field.field == 14 && field.wire == 2)
        .collect::<Vec<_>>();
    let catalog_ids = catalog_entries
        .iter()
        .map(|field| {
            iter_fields(field.data)
                .find(|nested| nested.field == 1 && nested.wire == 2)
                .and_then(|nested| std::str::from_utf8(nested.data).ok())
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(catalog_ids, vec!["default", "composer-2.5"]);
    for entry in catalog_entries {
        let metadata = iter_fields(entry.data)
            .find(|field| field.field == 3 && field.wire == 2)
            .unwrap();
        assert_eq!(
            iter_fields(metadata.data)
                .find(|field| field.field == 1 && field.wire == 2)
                .and_then(|field| std::str::from_utf8(field.data).ok()),
            Some("fast")
        );
    }
}

/// Regression test for issue #637: teams routed to a region reject the
/// hardcoded `global` agent host, so a regional endpoint expressed as a full
/// URL must reduce to a bare host.
#[test]
fn normalize_agent_host_reduces_urls_to_bare_hosts() {
    assert_eq!(
        normalize_agent_host("https://agentn.us.api5.cursor.sh"),
        Some("agentn.us.api5.cursor.sh".to_string())
    );
    assert_eq!(
        normalize_agent_host("http://agentn.eu.api5.cursor.sh/agent.v1.AgentService/Run"),
        Some("agentn.eu.api5.cursor.sh".to_string())
    );
    // Already-bare hosts pass through, case-normalized.
    assert_eq!(
        normalize_agent_host("  AgentN.US.api5.cursor.sh  "),
        Some("agentn.us.api5.cursor.sh".to_string())
    );
    assert_eq!(normalize_agent_host(""), None);
    assert_eq!(normalize_agent_host("   "), None);
    assert_eq!(normalize_agent_host("https://"), None);
}

/// The normalized host is used as both the DNS name and the TLS
/// `ServerName`, so an explicit port must be stripped rather than carried
/// into either. Raised in review of the #637 fix.
#[test]
fn normalize_agent_host_strips_explicit_ports() {
    assert_eq!(
        normalize_agent_host("https://agentn.us.api5.cursor.sh:443/agent.v1.AgentService/Run"),
        Some("agentn.us.api5.cursor.sh".to_string())
    );
    assert_eq!(
        normalize_agent_host("agentn.us.api5.cursor.sh:443"),
        Some("agentn.us.api5.cursor.sh".to_string())
    );
    // A bare port with no host is not a usable host.
    assert_eq!(normalize_agent_host(":443"), None);
}

/// `agent_host()` must normalize env overrides the same way it normalizes
/// the cached CLI value: people copy these out of `cli-config.json` or a
/// browser, so the full-URL spelling has to work. Raised in review of #637.
#[test]
fn agent_host_normalizes_env_overrides() {
    // Serialized against other env-mutating tests in this module by the
    // shared lock in jcode-base.
    let _guard = jcode_base::storage::lock_test_env();
    let prev = jcode_env::var_os("JCODE_CURSOR_AGENT_HOST");

    jcode_base::env::set_var(
        "JCODE_CURSOR_AGENT_HOST",
        "https://agentn.us.api5.cursor.sh/agent.v1.AgentService/Run",
    );
    assert_eq!(agent_host(), "agentn.us.api5.cursor.sh");

    jcode_base::env::set_var("JCODE_CURSOR_AGENT_HOST", "agentn.eu.api5.cursor.sh:443");
    assert_eq!(agent_host(), "agentn.eu.api5.cursor.sh");

    // A blank override must not win; it falls through to the next source.
    jcode_base::env::set_var("JCODE_CURSOR_AGENT_HOST", "   ");
    assert_ne!(agent_host(), "   ");

    match prev {
        Some(value) => jcode_base::env::set_var("JCODE_CURSOR_AGENT_HOST", value),
        None => jcode_base::env::remove_var("JCODE_CURSOR_AGENT_HOST"),
    }
}

#[test]
fn frames_are_well_formed_connect_frames() {
    let frames = build_run_frames(
        "hi",
        &[],
        &resolve_model_id("composer-2.5", None),
        "/tmp",
        &[],
        "req",
    );
    assert!(!frames.is_empty());
    for frame in &frames {
        assert!(frame.len() >= 5);
        let len = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]) as usize;
        assert_eq!(
            len + 5,
            frame.len(),
            "frame length prefix must match payload"
        );
        assert_eq!(frame[0], 0, "request frames are uncompressed data frames");
    }
}

#[test]
fn frame0_contains_prompt_and_model() {
    let frames = build_run_frames(
        "PROMPT_MARKER",
        &[],
        &resolve_model_id("composer-2.5", None),
        "/tmp",
        &[],
        "req",
    );
    let frame0 = &frames[0];
    let hay = String::from_utf8_lossy(frame0);
    assert!(hay.contains("PROMPT_MARKER"));
    assert!(hay.contains("composer-2.5"));
}

#[test]
fn frame0_advertises_mcp_tools() {
    let tool = jcode_message_types::ToolDefinition {
        name: "read_file".to_string(),
        description: "Read a file".to_string(),
        input_schema: serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        defer_loading: false,
    };
    let frames = build_run_frames(
        "hi",
        &[],
        &resolve_model_id("composer-2.5", None),
        "/tmp",
        &[tool],
        "req",
    );
    let frame0 = &frames[0];
    let hay = String::from_utf8_lossy(frame0);
    assert!(hay.contains("read_file"));
    assert!(hay.contains("Read a file"));
}

#[test]
fn routed_prompt_uses_the_same_collision_safe_aliases_as_wire_tools() {
    let tools = vec![
        jcode_message_types::ToolDefinition {
            name: "mcp__server-a__tool.name".to_string(),
            description: "First".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            defer_loading: false,
        },
        jcode_message_types::ToolDefinition {
            name: "mcp__server_a__tool_name".to_string(),
            description: "Second".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            defer_loading: false,
        },
    ];
    let prompt = routed_prompt("Do the task", "", &tools);
    let aliases = crate::wire::mcp_wire_aliases(&tools);
    for tool in &tools {
        assert!(prompt.contains(aliases.get(&tool.name).unwrap()));
    }
    assert!(prompt.contains("__"));
    assert!(!prompt.contains("mcp__server-a__tool.name"));
}

#[test]
fn extract_answer_text_reads_nested_chunk() {
    // f1 { f1 { f1: "AUTH" } }
    let leaf = field_str(1, "AUTH");
    let mid = field_ld(1, &leaf);
    let top = field_ld(1, &mid);
    assert_eq!(extract_answer_text(&top).as_deref(), Some("AUTH"));
}

#[test]
fn extract_answer_text_ignores_reasoning() {
    // f1 { f4 { f1: "thinking" } } should not be surfaced as answer text.
    let leaf = field_str(1, "thinking");
    let f4 = field_ld(4, &leaf);
    let top = field_ld(1, &f4);
    assert_eq!(extract_answer_text(&top), None);
    assert_eq!(extract_thinking_text(&top).as_deref(), Some("thinking"));
}

#[test]
fn next_frame_parses_uncompressed() {
    let payload = field_str(1, "hello");
    let frame = connect_frame(&payload);
    let (flag, out, consumed) = next_frame(&frame).unwrap().unwrap();
    assert_eq!(flag, 0);
    assert_eq!(consumed, frame.len());
    assert_eq!(out, payload);
}

fn thinking_frame(text: &str) -> Vec<u8> {
    // Real shape: f1 { f4 { f1: text, f2: 1 (style) }, f25: timestamp }
    let mut f4 = field_str(1, text);
    f4.extend(field_varint(2, 1));
    let mut f1 = field_ld(4, &f4);
    f1.extend(field_varint(25, 1_796_129_739_812));
    field_ld(1, &f1)
}

/// Captured from a live Grok 4.7 High turn: `f1 { f5 { f1: 4929 }, f25 }`.
fn thinking_completed_frame() -> Vec<u8> {
    const HEX: &str = "0a0d2a0308c126c801a4a8b38da334";
    (0..HEX.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&HEX[i..i + 2], 16).unwrap())
        .collect()
}

fn thinking_text(events: &[StreamEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ThinkingDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn feed(stream: &mut ThinkingStream, payloads: &[Vec<u8>]) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    for payload in payloads {
        events.extend(stream.frame(payload).unwrap_or_default());
    }
    events.extend(stream.close());
    events
}

#[test]
fn thinking_completed_frame_is_recognised() {
    assert!(is_thinking_completed(&thinking_completed_frame()));
    assert!(!is_thinking_completed(&thinking_frame("text")));
}

#[test]
fn thinking_blocks_are_separated_at_completion_markers() {
    // Observed: the first block is cut mid-word by the server, a
    // thinking-completed marker follows, and the next block starts with
    // English. Without a separator the transcript read "précThe tools".
    let mut stream = ThinkingStream::new();
    let events = feed(
        &mut stream,
        &[
            thinking_frame("Je dois examiner le contexte pour être préc"),
            thinking_completed_frame(),
            thinking_frame("The tools failed and I need to re-issue."),
            thinking_frame("\n\nJe ne dispose pas de cet outil."),
        ],
    );
    assert_eq!(
        thinking_text(&events),
        "Je dois examiner le contexte pour être préc\n\nThe tools failed and I need to re-issue.\n\nJe ne dispose pas de cet outil."
    );
    let starts = events
        .iter()
        .filter(|e| matches!(e, StreamEvent::ThinkingStart))
        .count();
    let ends = events
        .iter()
        .filter(|e| matches!(e, StreamEvent::ThinkingEnd))
        .count();
    assert_eq!((starts, ends), (2, 2));
}

#[test]
fn block_separator_does_not_double_existing_newlines() {
    let mut stream = ThinkingStream::new();
    let events = feed(
        &mut stream,
        &[
            thinking_frame("first\n\n"),
            thinking_completed_frame(),
            thinking_frame("second"),
        ],
    );
    assert_eq!(thinking_text(&events), "first\n\nsecond");
}

#[test]
fn unterminated_fence_is_closed_when_a_block_ends() {
    // Observed: a block cut inside "```javascript" turned the rest of the
    // reasoning into one code block.
    let mut stream = ThinkingStream::new();
    let events = feed(
        &mut stream,
        &[
            thinking_frame("Clé du résolveur:\n```javascript\n"),
            thinking_completed_frame(),
            thinking_frame("La condition `if (await U())` renvoie I."),
        ],
    );
    let text = thinking_text(&events);
    assert_eq!(text.matches("```").count() % 2, 0, "{text:?}");
    assert!(text.ends_with("La condition `if (await U())` renvoie I."));
}

#[test]
fn closed_fence_is_left_alone() {
    let mut stream = ThinkingStream::new();
    let events = feed(
        &mut stream,
        &[
            thinking_frame("a\n```rust\nlet x = 1;\n```\nb"),
            thinking_completed_frame(),
        ],
    );
    assert_eq!(thinking_text(&events), "a\n```rust\nlet x = 1;\n```\nb");
}

#[test]
fn thinking_ends_when_the_stream_closes_without_a_marker() {
    let mut stream = ThinkingStream::new();
    let events = feed(&mut stream, &[thinking_frame("only")]);
    assert!(matches!(events.last(), Some(StreamEvent::ThinkingEnd)));
}

#[test]
fn thinking_text_joins_every_leaf_of_a_frame() {
    // One message may carry several thinking updates or leaves.
    let mut f4 = field_str(1, "alpha ");
    f4.extend(field_str(1, "beta"));
    let mut payload = field_ld(1, &field_ld(4, &f4));
    payload.extend(field_ld(1, &field_ld(4, &field_str(1, " gamma"))));
    assert_eq!(
        extract_thinking_text(&payload).as_deref(),
        Some("alpha beta gamma")
    );
}

#[test]
fn heartbeat_is_stable() {
    assert_eq!(heartbeat_frame(), vec![0, 0, 0, 0, 2, 0x3a, 0x00]);
}
