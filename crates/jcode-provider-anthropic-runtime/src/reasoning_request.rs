//! Request details shared by models with mandatory, conversation-bound thinking.
use super::{AnthropicProvider, ApiOutputConfig, Message, Value, strip_1m_suffix};
use jcode_provider_anthropic::{ApiRequest, ApiThinking, ApiThinkingBlockBinding};
use jcode_provider_core::anthropic::anthropic_thinking_always_on;

const BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";

pub(super) fn effective_effort<'a>(model: &str, effort: Option<&'a str>) -> Option<&'a str> {
    match effort {
        None => jcode_provider_core::anthropic::anthropic_default_effort(model),
        Some("none") if anthropic_thinking_always_on(model) => Some("low"),
        Some("minimal") => Some("low"),
        other => other,
    }
}

pub(super) fn request_parts(
    model: &str,
    is_oauth: bool,
    show_thinking: bool,
    effort: Option<&str>,
) -> (Option<ApiThinking>, Option<ApiOutputConfig>, Option<f32>) {
    // Preserve existing payloads unless the operator also requests explicit
    // disabling on a supported model. This does not depend on compaction.
    let explicit_off = effort == Some("none")
        && jcode_env::var("JCODE_ANTHROPIC_EXPLICIT_THINKING_OFF").as_deref() == Ok("1");
    configured_parts(model, is_oauth, show_thinking, effort, explicit_off)
}

fn configured_parts(
    model: &str,
    is_oauth: bool,
    show_thinking: bool,
    effort: Option<&str>,
    explicit_off: bool,
) -> (Option<ApiThinking>, Option<ApiOutputConfig>, Option<f32>) {
    let caps = jcode_provider_core::anthropic_reasoning_caps(model);
    let effort =
        effort.map(|level| jcode_base::prompt::swarm_root_reasoning_effort(level).unwrap_or(level));
    let effort = effective_effort(model, effort);
    // Haiku 5.5 defaults to adaptive thinking when the key is omitted. Only
    // override it for an explicit opt-out. Never strip previously signed data.
    // https://platform.claude.com/docs/en/build-with-claude/thinking/turn-off
    if explicit_off
        && effort == Some("none")
        && AnthropicProvider::normalized_model_key(model) == "claude-haiku-5-5"
    {
        return (Some(ApiThinking::Disabled), None, is_oauth.then_some(1.0));
    }
    let output = effort
        .filter(|level| caps.output_effort && *level != "none")
        .map(|level| {
            let level = if level == "xhigh" && !caps.xhigh_effort {
                "high"
            } else {
                level
            };
            ApiOutputConfig {
                effort: level.into(),
            }
        });
    let thinking = (caps.adaptive_thinking
        && (anthropic_thinking_always_on(model)
            || output.is_some()
            || (show_thinking && effort != Some("none"))))
    .then(|| adaptive_thinking(model));
    let temperature = (is_oauth && thinking.is_none()).then_some(1.0);
    (thinking, output, temperature)
}

impl AnthropicProvider {
    /// Keep the top-level effort byte-stable across the conversation and replay
    /// each effort change as a mid-conversation control (see
    /// [`jcode_provider_anthropic::effort_controls`]). Only on Anthropic's own
    /// API for models that accept per-message effort, and only with thinking
    /// on: Anthropic rejects a per-message effort with thinking disabled.
    /// Everything else keeps the plain top-level effort.
    pub(super) fn plan_effort_controls<'a>(
        &self,
        messages: &'a [Message],
        model: &str,
        is_oauth: bool,
        thinking: &Option<ApiThinking>,
        output_config: Option<ApiOutputConfig>,
    ) -> (
        std::borrow::Cow<'a, [Message]>,
        Option<ApiOutputConfig>,
        Option<Value>,
    ) {
        let supported = !jcode_provider_core::worker_request_is_pinned()
            && (is_oauth || self.first_party_api())
            && matches!(thinking, Some(ApiThinking::Adaptive { .. }))
            && jcode_provider_core::anthropic_per_message_effort(model);
        let plan = supported
            .then(|| {
                jcode_provider_anthropic::effort_controls::plan_effort_controls(
                    messages,
                    strip_1m_suffix(model),
                    output_config.as_ref().map(|config| config.effort.as_str()),
                )
            })
            .flatten();
        let Some(plan) = plan else {
            return (std::borrow::Cow::Borrowed(messages), output_config, None);
        };
        if !plan.inserts.is_empty() {
            jcode_base::logging::info(&format!(
                "Anthropic effort controls: top_level={} effort={} controls={}",
                plan.top_level,
                plan.effort,
                plan.inserts.len()
            ));
        }
        let messages =
            jcode_provider_anthropic::effort_controls::insert_effort_controls(messages, &plan);
        let output_config = Some(ApiOutputConfig {
            effort: plan.top_level,
        });
        (messages, output_config, Some(plan.record))
    }
}

pub(super) fn adaptive_thinking(model: &str) -> ApiThinking {
    ApiThinking::Adaptive {
        display: Some("summarized"),
        block_binding: anthropic_thinking_always_on(model).then_some(ApiThinkingBlockBinding {
            prefix_mismatch_behavior: "drop_block",
        }),
    }
}

pub(super) fn fallback_temperature(model: &str, is_oauth: bool) -> Option<f32> {
    (is_oauth && !anthropic_thinking_always_on(model)).then_some(1.0)
}

pub(super) fn with_binding_beta(base: &str, thinking: &Option<ApiThinking>) -> String {
    let binding = matches!(
        thinking,
        Some(ApiThinking::Adaptive {
            block_binding: Some(_),
            ..
        })
    );
    if binding && !base.split(',').any(|header| header.trim() == BINDING_BETA) {
        if base.is_empty() {
            BINDING_BETA.to_string()
        } else {
            format!("{base},{BINDING_BETA}")
        }
    } else {
        base.to_string()
    }
}

/// Preserve caller preferences, not the original model's resolved defaults.
/// Both fallback paths use this snapshot to rebuild the next wire request.
pub(super) struct RetrySettings {
    pub(super) worker_request_is_pinned: bool,
    /// Routing has another account for this turn, so an account limit is
    /// surfaced on its first occurrence.
    pub(super) fail_fast_limits: bool,
    effort: Option<String>,
    show_thinking: bool,
    max_tokens_override: Option<u32>,
}

impl RetrySettings {
    pub(super) fn from_provider(provider: &AnthropicProvider) -> Self {
        Self {
            worker_request_is_pinned: jcode_provider_core::worker_request_is_pinned(),
            fail_fast_limits: jcode_provider_core::account_limit_fail_fast(),
            effort: provider.request_reasoning_effort(),
            show_thinking: provider.show_thinking(),
            max_tokens_override: provider.max_tokens_override,
        }
    }

    pub(super) fn reshape(&self, request: &mut ApiRequest, model: &str, is_oauth: bool) {
        jcode_provider_anthropic::effort_controls::strip_effort_controls(&mut request.messages);
        request.effort_record = None;
        request.model = super::strip_1m_suffix(model).to_string();
        request.max_tokens = self
            .max_tokens_override
            .unwrap_or_else(|| jcode_provider_core::anthropic::anthropic_max_output_tokens(model));
        (request.thinking, request.output_config, request.temperature) =
            request_parts(model, is_oauth, self.show_thinking, self.effort.as_deref());
        request.service_tier = None;
    }
}

/// Retry at most once by dropping unsupported effort. Always-on models retain
/// their progress display and binding policy. If that payload itself is rejected,
/// surface the error instead of silently losing required request shaping.
pub(super) fn recover_rejected_reasoning(
    request: &mut ApiRequest,
    model: &str,
    is_oauth: bool,
) -> bool {
    if matches!(request.thinking, Some(ApiThinking::Disabled)) {
        // Omitting this field on retry would silently turn thinking back on.
        return false;
    }
    // A rejected effort or thinking shape also rules out per-message effort.
    let had_controls =
        jcode_provider_anthropic::effort_controls::strip_effort_controls(&mut request.messages);
    request.effort_record = None;
    if anthropic_thinking_always_on(model) {
        if request.output_config.take().is_none() {
            return had_controls;
        }
        request.thinking = Some(adaptive_thinking(model));
        request.temperature = None;
    } else {
        if request.thinking.is_none() && request.output_config.is_none() {
            return had_controls;
        }
        request.thinking = None;
        request.output_config = None;
        request.temperature = fallback_temperature(model, is_oauth);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request() -> ApiRequest {
        ApiRequest {
            model: "unused".into(),
            max_tokens: 1,
            system: None,
            messages: vec![],
            tools: None,
            tool_choice: None,
            metadata: None,
            thinking: None,
            output_config: None,
            temperature: None,
            service_tier: None,
            speed: None,
            stream: true,
            effort_record: None,
        }
    }

    fn settings(effort: Option<&str>) -> RetrySettings {
        RetrySettings {
            worker_request_is_pinned: false,
            fail_fast_limits: false,
            effort: effort.map(str::to_string),
            show_thinking: false,
            max_tokens_override: None,
        }
    }

    #[test]
    fn model_not_found_retry_rebuilds_mandatory_thinking_wire_payload() {
        for oauth in [false, true] {
            for effort in ["none", "low"] {
                let settings = settings(Some(effort));
                let mut request = request();
                settings.reshape(&mut request, "claude-haiku-5-5", oauth);
                settings.reshape(&mut request, "claude-opus-5-6", oauth);
                let wire = serde_json::to_value(&request).unwrap();
                assert_eq!(wire["model"], "claude-opus-5-6");
                assert_eq!(wire["thinking"]["type"], "adaptive");
                assert_eq!(wire["thinking"]["display"], "summarized");
                assert_eq!(
                    wire["thinking"]["block_binding"]["prefix_mismatch_behavior"],
                    "drop_block"
                );
                assert_eq!(wire["output_config"]["effort"], "low");
                assert_eq!(wire["max_tokens"], 128_000);
                assert!(wire.get("temperature").is_none());
                assert!(wire.get("service_tier").is_none());
                assert_eq!(with_binding_beta("", &request.thinking), BINDING_BETA);
            }
        }
    }

    #[test]
    fn fable_quota_retry_rebuilds_target_defaults() {
        let settings = settings(None);
        let mut request = request();
        settings.reshape(&mut request, "claude-fable-5-1", true);
        assert_eq!(
            serde_json::to_value(&request).unwrap()["output_config"]["effort"],
            "high"
        );
        settings.reshape(&mut request, "claude-sonnet-5-6", true);
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire["output_config"]["effort"], "medium");
        assert_eq!(with_binding_beta("", &request.thinking), BINDING_BETA);
        assert!(request.service_tier.is_none());
    }

    #[test]
    fn retry_preserves_explicit_budget_and_effort_preferences() {
        let mut settings = settings(Some("low"));
        settings.max_tokens_override = Some(4096);
        let mut request = request();
        for model in ["claude-fable-5-1", "claude-opus-5-6", "claude-haiku-5-5"] {
            settings.reshape(&mut request, model, false);
            assert_eq!(request.max_tokens, 4096);
            assert_eq!(request.output_config.as_ref().unwrap().effort, "low");
        }
    }

    #[test]
    fn always_on_rejection_keeps_bound_summaries_and_retries_only_once() {
        for model in [
            "claude-opus-5-5",
            "claude-opus-5-6",
            "claude-sonnet-5-6",
            "claude-fable-5-1",
            "claude-fable-5-2",
        ] {
            for oauth in [false, true] {
                let mut request = request();
                settings(Some("high")).reshape(&mut request, model, oauth);
                assert!(recover_rejected_reasoning(&mut request, model, oauth));
                let wire = serde_json::to_value(&request).unwrap();
                assert_eq!(wire["thinking"]["type"], "adaptive");
                assert_eq!(wire["thinking"]["display"], "summarized");
                assert_eq!(
                    wire["thinking"]["block_binding"]["prefix_mismatch_behavior"],
                    "drop_block"
                );
                assert!(wire.get("output_config").is_none());
                assert!(wire.get("temperature").is_none());
                assert!(!recover_rejected_reasoning(&mut request, model, oauth));
                assert_eq!(serde_json::to_value(&request).unwrap(), wire);
            }
        }
    }

    #[test]
    fn haiku_explicit_opt_out_survives_retry_or_surfaces_rejection() {
        for oauth in [false, true] {
            let mut request = request();
            let settings = settings(Some("none"));
            let haiku = "claude-haiku-5-5";
            assert!(
                configured_parts(haiku, oauth, true, Some("none"), false)
                    .0
                    .is_none()
            );
            assert!(!matches!(
                configured_parts(haiku, oauth, true, None, true).0,
                Some(ApiThinking::Disabled)
            ));
            request.model = haiku.to_owned();
            (request.thinking, request.output_config, request.temperature) =
                configured_parts(haiku, oauth, true, Some("none"), true);
            let wire = serde_json::to_value(&request).unwrap();
            assert_eq!(wire["thinking"], json!({"type":"disabled"}));
            assert!(!recover_rejected_reasoning(
                &mut request,
                "claude-haiku-5-5",
                oauth
            ));
            assert_eq!(serde_json::to_value(&request).unwrap(), wire);
            settings.reshape(&mut request, "claude-sonnet-5-6", oauth);
            assert!(matches!(
                request.thinking,
                Some(ApiThinking::Adaptive { .. })
            ));
            settings.reshape(&mut request, "claude-haiku-4-5", oauth);
            assert!(request.thinking.is_none());
        }
    }

    #[test]
    fn legacy_rejection_still_removes_unsupported_reasoning_once() {
        for oauth in [false, true] {
            let mut request = request();
            settings(Some("high")).reshape(&mut request, "claude-haiku-5-5", oauth);
            assert!(recover_rejected_reasoning(
                &mut request,
                "claude-haiku-5-5",
                oauth
            ));
            assert!(request.thinking.is_none());
            assert!(request.output_config.is_none());
            assert_eq!(request.temperature, oauth.then_some(1.0));
            assert!(!recover_rejected_reasoning(
                &mut request,
                "claude-haiku-5-5",
                oauth
            ));
        }
    }

    #[test]
    fn mandatory_models_request_bound_thinking_and_progress_summaries() {
        for model in ["claude-opus-5-6", "claude-sonnet-5-6", "claude-fable-5-2"] {
            let thinking = adaptive_thinking(model);
            assert_eq!(
                serde_json::to_value(&thinking).unwrap(),
                json!({
                    "type": "adaptive", "display": "summarized",
                    "block_binding": {"prefix_mismatch_behavior": "drop_block"}
                })
            );
            let header = with_binding_beta("prompt-caching-2024-07-31", &Some(thinking.clone()));
            assert!(header.ends_with(BINDING_BETA));
            assert_eq!(with_binding_beta(&header, &Some(thinking)), header);
            for is_oauth in [false, true] {
                assert_eq!(fallback_temperature(model, is_oauth), None);
            }
        }
    }

    #[test]
    fn optional_thinking_skips_binding_headers() {
        for model in ["claude-haiku-5-5", "claude-nova-6"] {
            let thinking = adaptive_thinking(model);
            assert_eq!(
                serde_json::to_value(&thinking).unwrap(),
                json!({
                    "type": "adaptive", "display": "summarized"
                })
            );
            assert_eq!(
                with_binding_beta("existing-beta", &Some(thinking)),
                "existing-beta"
            );
            assert_eq!(fallback_temperature(model, true), Some(1.0));
            assert_eq!(fallback_temperature(model, false), None);
        }
        assert_eq!(with_binding_beta("existing-beta", &None), "existing-beta");
    }
}
