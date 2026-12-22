use super::*;

#[test]
fn automatic_failover_excludes_opus_by_default() {
    let config: ProviderConfig = serde_json::from_str("{}").unwrap();
    assert!(config.failover_model_excluded("claude-oauth:Claude-Opus-4-6"));
    assert!(!config.failover_model_excluded("claude-sonnet-4-6"));
    let overridden: ProviderConfig =
        serde_json::from_str(r#"{"failover_excluded_models":[]}"#).unwrap();
    assert!(!overridden.failover_model_excluded("claude-opus-4-6"));
    let custom: ProviderConfig =
        serde_json::from_str(r#"{"failover_excluded_models":["FA*le", "astra"]}"#).unwrap();
    assert!(custom.failover_model_excluded("claude-fable-5"));
    assert!(custom.failover_model_excluded("provider:astra-1"));
    assert!(!custom.failover_model_excluded("astra-provider:sonnet"));
}

#[test]
fn anthropic_effort_defers_to_the_selected_model() {
    let config = ProviderConfig::default();
    assert!(config.anthropic_reasoning_effort.is_none());
    let parsed: ProviderConfig = serde_json::from_str("{}").unwrap();
    assert!(parsed.anthropic_reasoning_effort.is_none());
    let explicit: ProviderConfig =
        serde_json::from_str(r#"{"anthropic_reasoning_effort":"low"}"#).unwrap();
    assert_eq!(explicit.anthropic_reasoning_effort.as_deref(), Some("low"));
}

#[test]
fn proactive_floor_defaults_and_legacy_config() {
    let config = CompactionConfig::default();
    assert_eq!(config.reactive_threshold, 0.80);
    assert_eq!(config.jcode_reactive_threshold_tokens(), 400_000);
    assert_eq!(config.proactive_floor, 0.40);
    assert_eq!(config.proactive_floor_tokens, 150_000);
    let parsed: CompactionConfig = serde_json::from_str(r#"{"proactive_floor":0.15}"#).unwrap();
    assert_eq!(parsed.proactive_floor, 0.15);
    assert_eq!(parsed.proactive_floor_tokens, 150_000);
    assert_eq!(parsed.reactive_threshold, 0.80);
    assert_eq!(parsed.jcode_reactive_threshold_tokens(), 400_000);
}

#[test]
fn per_provider_compaction_thresholds_override_globals_case_insensitively() {
    let parsed: CompactionConfig = serde_json::from_str(
        r#"{
            "reactive_threshold": 0.80,
            "reactive_threshold_tokens": 400000,
            "providers": {
                "gemini": {
                    "reactive_threshold_tokens": 300000,
                    "max_context_tokens": 500000
                }
            }
        }"#,
    )
    .unwrap();

    assert_eq!(
        parsed
            .resolve(Some("Gemini"), None)
            .jcode_reactive_threshold_tokens(),
        300_000
    );
    assert_eq!(
        parsed
            .resolve(Some("gemini"), None)
            .jcode_reactive_threshold_tokens(),
        300_000
    );
    assert_eq!(
        parsed.resolve(Some("Gemini"), None).reactive_threshold,
        0.80
    );
    assert_eq!(
        parsed.resolve(Some("Gemini"), None).max_context_tokens,
        500_000
    );

    // Other providers inherit global defaults
    assert_eq!(
        parsed
            .resolve(Some("Claude"), None)
            .jcode_reactive_threshold_tokens(),
        400_000
    );
    assert_eq!(parsed.resolve(Some("Claude"), None).max_context_tokens, 0);
    assert_eq!(parsed.jcode_reactive_threshold_tokens(), 400_000);
}

#[test]
fn explicit_reasoning_display_is_distinguishable_from_the_legacy_fallback() {
    // Front-ends (the desktop) apply their own default only when the user
    // has not chosen one, so this flag must not be true just because
    // `show_thinking` happens to be set.
    let mut display = DisplayConfig {
        reasoning_display: None,
        show_thinking: true,
        ..DisplayConfig::default()
    };
    assert!(!display.has_explicit_reasoning_display());
    assert_eq!(display.reasoning_display(), ReasoningDisplayMode::Full);

    display.set_reasoning_display(ReasoningDisplayMode::Current);
    assert!(display.has_explicit_reasoning_display());
    assert_eq!(display.reasoning_display(), ReasoningDisplayMode::Current);
    assert!(
        display.show_thinking,
        "any active display mode must keep reasoning requested from the provider"
    );

    display.set_reasoning_display(ReasoningDisplayMode::Off);
    assert!(display.has_explicit_reasoning_display());
    assert!(!display.show_thinking);
}
