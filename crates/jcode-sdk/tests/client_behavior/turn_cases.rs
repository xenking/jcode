/// `run` collects one turn: text, reasoning, tool calls, usage. The turn ends
/// on `turn_done` rather than on the stream closing.
#[test]
fn run_collects_one_turn() {
    let client = fake_harness(|frame, writer| {
        if let ApiRequest::SendMessage { session_id, .. } = &frame.request {
            let s = session_id.clone();
            push(
                ApiEvent::MessageAccepted {
                    session_id: s.clone(),
                },
                writer,
            );
            push(
                ApiEvent::ReasoningDelta {
                    session_id: s.clone(),
                    text: "thinking".to_string(),
                },
                writer,
            );
            push(
                ApiEvent::TextDelta {
                    message_id: None,
                    session_id: s.clone(),
                    text: "hello ".to_string(),
                },
                writer,
            );
            push(
                ApiEvent::ToolDone {
                    memory: None,
                    codemode: None,
                    ask: None,
                    session_id: s.clone(),
                    call_id: "c1".to_string(),
                    name: "bash".to_string(),
                    output: "ok".to_string(),
                    error: None,
                },
                writer,
            );
            push(
                ApiEvent::TextDelta {
                    message_id: None,
                    session_id: s.clone(),
                    text: "world".to_string(),
                },
                writer,
            );
            push(
                ApiEvent::TokenUsage {
                    session_id: s.clone(),
                    input: 10,
                    output: 5,
                    cache_read_input: Some(2),
                    cache_creation_input: Some(3),
                    cache_write_ttls: None,
                    pricing: None,
                    prompt_tokens: None,
                    effective_budget: None,
                },
                writer,
            );
            push(
                ApiEvent::TurnDone {
                    session_id: s,
                    success: None,
                    stop_reason: None,
                    pending_soft_interrupts: None,
                },
                writer,
            );
        }
    });

    let turn = client
        .run("s1", "hi", Default::default())
        .expect("the turn must complete");
    assert_eq!(turn.text, "hello world");
    assert_eq!(turn.final_text, "hello world");
    assert!(turn.messages.is_empty());
    assert_eq!(turn.reasoning, "thinking");
    assert_eq!(turn.tool_calls.len(), 1);
    assert_eq!(turn.tool_calls[0].name, "bash");
    let usage = turn.usage.expect("usage");
    assert_eq!(usage.input, 10);
    assert_eq!(usage.output, 5);
    assert_eq!(usage.cache_read_input, Some(2));
    assert_eq!(usage.cache_creation_input, Some(3));
}

#[test]
fn tool_names_arrive_before_any_arguments_and_interleaved_inputs_keep_call_ids() {
    let (release, wait) = channel();
    let client = fake_harness(move |frame, writer| {
        if let ApiRequest::Ping = frame.request {
            reply(frame, ApiEvent::Pong, writer);
            for id in ["a", "b"] {
                push(
                    ApiEvent::ToolStart {
                        session_id: "mine".into(),
                        call_id: id.into(),
                        name: "bash".into(),
                    },
                    writer,
                );
            }
            // The SDK must deliver both names with the connection open and no
            // argument frame available. No transport EOF can mask buffering.
            wait.recv_timeout(Duration::from_secs(5))
                .expect("client observed names");
            for (id, delta) in [("b", "{\"command\":"), ("a", "{}"), ("b", "\"pwd\"}")] {
                push(
                    ApiEvent::ToolInputDelta {
                        session_id: "mine".into(),
                        call_id: id.into(),
                        delta: delta.into(),
                    },
                    writer,
                );
            }
        }
    });
    let events = client.events(Some("mine"));
    client.ping().unwrap();
    for id in ["a", "b"] {
        assert!(
            matches!(events.next_timeout(Duration::from_secs(5)), Some(ApiEvent::ToolStart { call_id, name, .. }) if call_id == id && name == "bash")
        );
    }
    release.send(()).unwrap();
    for (id, fragment) in [("b", "{\"command\":"), ("a", "{}"), ("b", "\"pwd\"}")] {
        assert!(
            matches!(events.next_timeout(Duration::from_secs(5)), Some(ApiEvent::ToolInputDelta { call_id, delta, .. }) if call_id == id && delta == fragment)
        );
    }
}
