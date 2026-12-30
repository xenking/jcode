use super::*;

#[test]
fn native_claude_effort_matches_the_request() {
    let provider = AnthropicProvider::new();
    for model in ["claude-opus-5-6", "claude-sonnet-5-6"] {
        provider.set_model(model).unwrap();
        assert_eq!(
            provider.available_efforts(),
            ["low", "medium", "high", "xhigh", "max", "swarm"]
        );
        assert!(provider.available_service_tiers().is_empty());
        assert!(provider.set_service_tier("priority").is_err());
        for (choice, expected) in [
            ("default", "medium"),
            ("off", "low"),
            ("low", "low"),
            ("high", "high"),
            ("xhigh", "xhigh"),
            ("max", "max"),
            ("auto", "medium"),
        ] {
            provider.set_reasoning_effort(choice).unwrap();
            assert_eq!(provider.reasoning_effort().as_deref(), Some(expected));
            for oauth in [false, true] {
                let (thinking, output, temperature) =
                    provider.build_reasoning_request_parts(model, oauth);
                assert!(matches!(
                    thinking,
                    Some(ApiThinking::Adaptive {
                        block_binding: Some(_),
                        ..
                    })
                ));
                assert_eq!(output.unwrap().effort, expected);
                assert_eq!(temperature, None);
            }
        }
        provider.set_reasoning_effort("swarm").unwrap();
        assert!(provider.set_reasoning_effort("swarm-deep").is_err());
        assert!(provider.set_reasoning_effort("minimal").is_err());
        assert_eq!(provider.reasoning_effort().as_deref(), Some("swarm"));
    }
}

#[test]
fn optional_thinking_respects_display_and_explicit_off() {
    for (show, effort, enabled) in [
        (false, None, false),
        (true, None, true),
        (true, Some("none"), false),
    ] {
        let (thinking, output, temperature) =
            reasoning_request::request_parts("claude-haiku-5-5", true, show, effort);
        assert_eq!(
            matches!(thinking, Some(ApiThinking::Adaptive { .. })),
            enabled
        );
        assert_eq!(
            matches!(thinking, Some(ApiThinking::Disabled)),
            effort == Some("none")
        );
        assert!(output.is_none());
        assert_eq!(temperature, (!enabled).then_some(1.0));
    }
}
