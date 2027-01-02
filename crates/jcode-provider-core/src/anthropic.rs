/// Anthropic betas used on Claude subscription (OAuth) requests.
///
/// `claude-code-20250219` used to be first in this list to look like the
/// official Claude Code CLI. Live probes on 2026-11-05 showed it is not needed
/// for acceptance, billing or caching, so it was removed. `oauth-2025-04-20` is
/// required. See docs/ANTHROPIC_OAUTH_IDENTITY_PROBE_2026_11_05.md.
pub const ANTHROPIC_OAUTH_BETA_HEADERS: &str = "oauth-2025-04-20,interleaved-thinking-2025-05-14,context-management-2025-06-27,prompt-caching-scope-2026-01-05,advisor-tool-2026-03-01,advanced-tool-use-2025-11-20,effort-2025-11-24";

/// OAuth betas plus Anthropic's explicit 1M context beta.
pub const ANTHROPIC_OAUTH_BETA_HEADERS_1M: &str = "oauth-2025-04-20,interleaved-thinking-2025-05-14,context-management-2025-06-27,prompt-caching-scope-2026-01-05,advisor-tool-2026-03-01,advanced-tool-use-2025-11-20,effort-2025-11-24,context-1m-2025-08-07";

/// How a Claude model exposes its 1M-token long-context window.
///
/// These classifications were verified against the live Anthropic API on a
/// Claude subscription (raw 250K-token requests): the catalog's
/// `max_input_tokens` field is not a reliable signal because it over-advertises
/// 1M for models that are still hard-capped at 200K (e.g. `claude-sonnet-4-5`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnthropicContextMode {
    /// 1M input window available by default, no beta header or `[1m]` opt-in
    /// needed (e.g. `claude-opus-4-8`, `claude-opus-4-7`).
    Native1M,
    /// 200K by default; 1M available as an opt-in via the `context-1m` beta
    /// header (the `[1m]` suffix), which may require usage credits
    /// (e.g. `claude-opus-4-6`, `claude-sonnet-4-6`).
    OptIn1M,
    /// 200K input window, with no 1M path (e.g. `claude-opus-4-5`,
    /// `claude-sonnet-4-5`, `claude-haiku-4-5`).
    Standard,
}

impl AnthropicContextMode {
    /// The default context window (in tokens) for this mode, i.e. what a request
    /// gets without opting in to the 1M beta.
    pub fn default_context_window(self) -> usize {
        match self {
            AnthropicContextMode::Native1M => 1_000_000,
            AnthropicContextMode::OptIn1M | AnthropicContextMode::Standard => 200_000,
        }
    }

    /// The context window (in tokens) when the 1M long-context path is engaged
    /// (the `[1m]` suffix). For `Standard` models there is no 1M path, so this is
    /// the same as the default.
    pub fn long_context_window(self) -> usize {
        match self {
            AnthropicContextMode::Native1M => 1_000_000,
            // Anthropic's opt-in beta advertises a 1,048,576-token window.
            AnthropicContextMode::OptIn1M => 1_048_576,
            AnthropicContextMode::Standard => 200_000,
        }
    }

    /// Whether this model has any 1M long-context path at all (native or opt-in).
    pub fn has_1m_window(self) -> bool {
        !matches!(self, AnthropicContextMode::Standard)
    }

    /// Whether jcode should surface a distinct `[1m]` picker alias for this model.
    /// Only opt-in models benefit, native-1M models already use 1M by default so
    /// a `[1m]` alias would be a redundant duplicate.
    pub fn exposes_1m_alias(self) -> bool {
        matches!(self, AnthropicContextMode::OptIn1M)
    }
}

/// Classify how a Claude model exposes long context. Accepts both canonical
/// (`claude-opus-4-8`) and dotted (`claude-opus-4.8`) forms, with or without a
/// trailing `[1m]` suffix.
///
/// Known generations are pinned to behavior verified against the live API.
/// Unknown *future* generations are classified by parsed family/version rather
/// than a hardcoded prefix list, and default optimistically to `Native1M` from
/// version 5 on. Failing closed at 200K is the worse error: it silently
/// under-reports the context meter and shrinks compaction budgets ~5x with no
/// diagnostic (issues #450, #577, #578).
pub fn anthropic_context_mode(model: &str) -> AnthropicContextMode {
    let base = normalized_claude_caps_key(model);
    if !base.starts_with("claude") {
        return AnthropicContextMode::Standard;
    }
    let (family, version) = parse_claude_family_version(&base);
    let Some(version) = version else {
        return AnthropicContextMode::Standard;
    };

    match family {
        Some("opus") | Some("sonnet") => {
            if version >= (4, 7) {
                AnthropicContextMode::Native1M
            } else if version == (4, 6) {
                AnthropicContextMode::OptIn1M
            } else {
                AnthropicContextMode::Standard
            }
        }
        Some("haiku") if version < (5, 0) => AnthropicContextMode::Standard,
        _ => {
            if version >= (5, 0) {
                AnthropicContextMode::Native1M
            } else {
                AnthropicContextMode::Standard
            }
        }
    }
}

/// Check if a model name explicitly requests 1M context via suffix
/// (for example `claude-opus-4-6[1m]`).
pub fn anthropic_is_1m_model(model: &str) -> bool {
    model.ends_with("[1m]")
}

/// Whether `model` looks like a Claude id with a parseable family/version, i.e.
/// one [`anthropic_context_mode`] can classify rather than guess about.
pub fn claude_id_has_parseable_version(model: &str) -> bool {
    let base = normalized_claude_caps_key(model);
    base.starts_with("claude") && parse_claude_family_version(&base).1.is_some()
}

/// Whether [`anthropic_context_mode`]'s answer for `model` comes from a
/// generation whose long-context behavior was verified against the live
/// Anthropic API or official model specifications, rather than the optimistic
/// default for new generations.
///
/// Callers use this to decide precedence: a verified classification beats the
/// live catalog (whose `max_input_tokens` over-advertises 1M for 200K-capped
/// models), while an unverified one should yield to catalog/config data and be
/// used only as a last resort instead of the 200K default.
pub fn anthropic_context_mode_is_verified(model: &str) -> bool {
    let base = normalized_claude_caps_key(model);
    let (family, version) = parse_claude_family_version(&base);
    let Some(version) = version else {
        return false;
    };
    match family {
        Some("opus") => version <= (4, 8) || matches!(version, (5, 5 | 6)),
        Some("sonnet") => version <= (5, 0) || version == (5, 6),
        Some("haiku") => version <= (4, 5),
        _ => false,
    }
}

/// Models that accept a mid-conversation `role: "system"` message carrying
/// `output_config.effort` (beta `mid-conversation-output-config-2026-07-01`) on
/// Anthropic's own API. Lets an effort change mid-session keep the top-level
/// `output_config`, which is part of the prompt-cache key, byte-stable.
/// Support matrix: Opus >= 5, Sonnet >= 5.5, Haiku 5.5, Fable >= 5.1 and
/// Mythos >= 5.1. Vertex, Bedrock and other gateways reject the field.
pub fn anthropic_per_message_effort(model: &str) -> bool {
    let base = normalized_claude_caps_key(model);
    if !base.starts_with("claude-") {
        return false;
    }
    let (family, Some(version)) = parse_claude_family_version(&base) else {
        return false;
    };
    match family {
        Some("opus") => version >= (5, 0),
        Some("sonnet") => version >= (5, 5),
        Some("haiku") => ((5, 5)..(6, 0)).contains(&version),
        Some("fable" | "mythos") => version >= (5, 1),
        _ => false,
    }
}

pub fn is_legacy_claude(model: &str) -> bool {
    let base = normalized_claude_caps_key(model);
    if !base.starts_with("claude-") {
        return false;
    }
    match parse_claude_family_version(&base) {
        (Some("opus" | "sonnet"), Some(version)) => version < (5, 6),
        (Some("fable"), Some(version)) => version < (5, 2),
        (Some("haiku"), Some(version)) => version < (5, 5),
        _ => false,
    }
}

pub fn is_native_route(provider: &str) -> bool {
    let route = provider
        .split_once('@')
        .map_or(provider, |(route, _)| route);
    crate::AuthRoute::parse(route)
        .is_some_and(|route| route.provider == crate::DualAuthProvider::Anthropic)
}

pub fn is_native_claude_56(provider: &str, model: &str) -> bool {
    is_native_route(provider)
        && matches!(
            normalized_claude_caps_key(model).as_str(),
            "claude-opus-5-6" | "claude-sonnet-5-6"
        )
}

pub fn anthropic_default_effort(model: &str) -> Option<&'static str> {
    let base = normalized_claude_caps_key(model);
    if !base.starts_with("claude-") {
        return None;
    }
    match parse_claude_family_version(&base) {
        (Some("opus" | "sonnet"), Some((5, 6))) => Some("medium"),
        (Some("fable"), Some((5, _))) => Some("high"),
        _ => None,
    }
}

/// Models whose adaptive thinking is mandatory. Match normalized versions, not
/// prefixes, so Opus 5 and Fable 5 keep their existing optional-thinking behavior.
/// Verified against the Opus 5.5 migration guide (2026-09-22). Fable 5.2 was
/// probed live on 2026-11-11: `thinking: {type: disabled}` is a 400.
/// Opus 5.6 advertises adaptive-only thinking and requires binding controls
/// when replaying a signed block after a changed prefix (2026-12-22).
pub fn anthropic_thinking_always_on(model: &str) -> bool {
    let base = normalized_claude_caps_key(model);
    if !base.starts_with("claude-") {
        return false;
    }
    matches!(
        parse_claude_family_version(&base),
        (Some("opus"), Some((5, 5 | 6)))
            | (Some("sonnet"), Some((5, 6)))
            | (Some("fable"), Some((5, 1) | (5, 2)))
    )
}

/// Thinking and visible output share this budget. Use the full window on
/// current Claude families and a conservative default for unknown endpoints.
pub fn anthropic_max_output_tokens(model: &str) -> u32 {
    let base = normalized_claude_caps_key(model);
    match parse_claude_family_version(&base) {
        (Some("opus" | "sonnet" | "haiku" | "fable" | "mythos"), Some((5, _)))
            if base.starts_with("claude-") =>
        {
            128_000
        }
        _ => 32_768,
    }
}

/// Check if a model explicitly requests 1M context via the `[1m]` suffix.
pub fn anthropic_effectively_1m(model: &str) -> bool {
    anthropic_is_1m_model(model)
}

/// Strip the `[1m]` suffix to get the actual API model name.
pub fn anthropic_strip_1m_suffix(model: &str) -> &str {
    crate::model_id::strip_long_context_suffix(model)
}

/// Get the OAuth beta header value appropriate for the model.
pub fn anthropic_oauth_beta_headers(model: &str) -> &'static str {
    if anthropic_is_1m_model(model) {
        ANTHROPIC_OAUTH_BETA_HEADERS_1M
    } else {
        ANTHROPIC_OAUTH_BETA_HEADERS
    }
}

/// How a Claude model exposes reasoning effort and thinking on the live
/// Messages API.
///
/// This is the single source of truth shared by the Anthropic runtime (request
/// building, `set_reasoning_effort` validation) and the TUI effort cycler, so
/// new models cannot drift between the two.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnthropicReasoningCaps {
    /// Accepts `output_config: {effort}`.
    pub output_effort: bool,
    /// Accepts `thinking: {type: adaptive}`.
    pub adaptive_thinking: bool,
    /// Accepts the `xhigh` effort level.
    pub xhigh_effort: bool,
    /// Accepts the `max` effort level.
    pub max_effort: bool,
}

impl AnthropicReasoningCaps {
    /// Full modern ladder: `output_config` effort low..xhigh/max + adaptive thinking.
    const FULL: Self = Self {
        output_effort: true,
        adaptive_thinking: true,
        xhigh_effort: true,
        max_effort: true,
    };
    /// `output_config` effort + adaptive thinking, but no `xhigh` level.
    const EFFORT_NO_XHIGH: Self = Self {
        output_effort: true,
        adaptive_thinking: true,
        xhigh_effort: false,
        max_effort: true,
    };
    const NONE: Self = Self {
        output_effort: false,
        adaptive_thinking: false,
        xhigh_effort: false,
        max_effort: false,
    };

    /// Whether any reasoning-effort control is available at all.
    pub fn supports_reasoning_effort(self) -> bool {
        self.output_effort
    }
}

/// Normalize a Claude id for capability matching: lowercase, `[1m]` and
/// `-YYYYMMDD` date suffixes stripped, dotted versions (`4.6`) dashed (`4-6`).
fn normalized_claude_caps_key(model: &str) -> String {
    let base = anthropic_strip_1m_suffix(model.trim())
        .to_ascii_lowercase()
        .replace('.', "-");
    crate::model_id::strip_date_suffix(&base).to_string()
}

/// Parse `(family, version)` from a normalized Claude id. Handles both
/// version-last (`claude-sonnet-4-6`) and version-first (`claude-3-7-sonnet`)
/// forms. A single version number means `.0` (`claude-sonnet-5` -> 5.0).
fn parse_claude_family_version(base: &str) -> (Option<&str>, Option<(u32, u32)>) {
    let mut family = None;
    let mut nums: Vec<u32> = Vec::new();
    for segment in base.split('-') {
        if segment == "claude" {
            continue;
        }
        if let Ok(num) = segment.parse::<u32>() {
            if nums.len() < 2 {
                nums.push(num);
            }
        } else if family.is_none() && segment.chars().all(|c| c.is_ascii_alphabetic()) {
            family = Some(segment);
        }
    }
    let version = match nums.as_slice() {
        [] => None,
        [major] => Some((*major, 0)),
        [major, minor, ..] => Some((*major, *minor)),
    };
    (family, version)
}

pub fn anthropic_reasoning_caps(model: &str) -> AnthropicReasoningCaps {
    let base = normalized_claude_caps_key(model);
    if !base.starts_with("claude-") {
        return AnthropicReasoningCaps::NONE;
    }
    match parse_claude_family_version(&base) {
        (Some("mythos"), _) => AnthropicReasoningCaps::EFFORT_NO_XHIGH,
        (_, Some(version)) if version >= (5, 0) => AnthropicReasoningCaps::FULL,
        _ => AnthropicReasoningCaps::NONE,
    }
}

/// Tool name sent to Anthropic on the OAuth path.
///
/// Jcode used to rename its tools to Claude Code's PascalCase names (`bash` to
/// `Bash`, `subagent` to `Agent`, ...) on the way out. Live probes on
/// 2026-11-05 showed OAuth requests with Jcode's own tool names are accepted,
/// so tools now go out under their real names. Kept as a function so call
/// sites don't churn. [`anthropic_map_tool_name_from_oauth`] still accepts the
/// old PascalCase names, so a model that emits them out of habit, or a resumed
/// transcript that contains them, still resolves.
pub fn anthropic_map_tool_name_for_oauth(name: &str) -> String {
    name.to_string()
}

/// Map a tool name returned by Anthropic back to Jcode's local name. Accepts
/// the legacy Claude Code PascalCase names for compatibility.
pub fn anthropic_map_tool_name_from_oauth(name: &str) -> String {
    match name {
        "Bash" => "bash",
        "Read" => "read",
        "Write" => "write",
        "Edit" => "edit",
        "Glob" => "glob",
        "Grep" => "grep",
        "Agent" => "subagent",
        "ScheduleWakeup" => "schedule",
        "Skill" => "skill_manage",
        _ => name,
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ALL_CLAUDE_MODELS;

    #[test]
    fn per_message_effort_matches_official_support_matrix() {
        for model in [
            "claude-opus-5",
            "claude-opus-5-5",
            "claude-opus-5.5[1m]",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-1",
            "claude-fable-5-2",
            "claude-mythos-5-1",
        ] {
            assert!(anthropic_per_message_effort(model), "{model}");
        }
        for model in [
            "claude-opus-4-8",
            "claude-sonnet-5",
            "claude-sonnet-4-6",
            "claude-haiku-4-5",
            "claude-haiku-6",
            "claude-fable-5",
            "claude-mythos-5",
            "gpt-6.2-sol",
        ] {
            assert!(!anthropic_per_message_effort(model), "{model}");
        }
    }

    #[test]
    fn documented_capabilities_and_mandatory_thinking() {
        for model in [
            "claude-opus-5-6",
            "CLAUDE-SONNET-5.6-20261221[1m]",
            "claude-opus-5-5",
            "claude-opus-5.5",
            "CLAUDE-OPUS-5-5-20260922[1m]",
        ] {
            assert!(anthropic_thinking_always_on(model), "{model}");
            assert_eq!(
                anthropic_context_mode(model),
                AnthropicContextMode::Native1M
            );
            assert!(anthropic_context_mode_is_verified(model));
            assert_eq!(anthropic_max_output_tokens(model), 128_000);
            let caps = anthropic_reasoning_caps(model);
            assert!(
                caps.adaptive_thinking
                    && caps.output_effort
                    && caps.xhigh_effort
                    && caps.max_effort
            );
        }
    }

    #[test]
    fn mandatory_thinking_matches_exact_normalized_versions() {
        for model in [
            "claude-opus-5-6",
            "claude-opus-5.6",
            "CLAUDE-OPUS-5-6-20261222[1m]",
            "claude-fable-5-1",
            "claude-fable-5.1-20260828",
            "claude-fable-5-2",
            "claude-fable-5.2",
        ] {
            assert!(anthropic_thinking_always_on(model), "{model}");
        }
        for model in [
            "claude-opus-5",
            "claude-fable-5",
            "claude-opus-4-8",
            "claude-sonnet-5-5",
            "claude-opus-5-60",
            "claude-opus-5-50",
            "claude-opus-5-60",
            "other-opus-5-5",
        ] {
            assert!(!anthropic_thinking_always_on(model), "{model}");
        }
    }

    #[test]
    fn model_suffix_helpers_require_explicit_1m_suffix() {
        assert!(!anthropic_effectively_1m("claude-opus-4-6"));
        assert!(anthropic_effectively_1m("claude-opus-4-6[1m]"));
        assert_eq!(
            anthropic_strip_1m_suffix("claude-opus-4-6[1m]"),
            "claude-opus-4-6"
        );
    }

    #[test]
    fn oauth_beta_headers_follow_1m_suffix() {
        assert_eq!(
            anthropic_oauth_beta_headers("claude-opus-4-6"),
            ANTHROPIC_OAUTH_BETA_HEADERS
        );
        assert_eq!(
            anthropic_oauth_beta_headers("claude-opus-4-6[1m]"),
            ANTHROPIC_OAUTH_BETA_HEADERS_1M
        );
    }

    #[test]
    fn oauth_tool_names_go_out_unchanged_and_legacy_names_map_back() {
        for (local, legacy) in [
            ("bash", "Bash"),
            ("read", "Read"),
            ("subagent", "Agent"),
            ("schedule", "ScheduleWakeup"),
            ("skill_manage", "Skill"),
        ] {
            assert_eq!(anthropic_map_tool_name_for_oauth(local), local);
            assert_eq!(anthropic_map_tool_name_from_oauth(legacy), local);
            assert_eq!(anthropic_map_tool_name_from_oauth(local), local);
        }
        assert_eq!(anthropic_map_tool_name_for_oauth("custom"), "custom");
    }

    #[test]
    fn oauth_betas_do_not_claim_claude_code() {
        assert!(ANTHROPIC_OAUTH_BETA_HEADERS.contains("oauth-2025-04-20"));
        assert!(!ANTHROPIC_OAUTH_BETA_HEADERS.contains("claude-code-"));
        assert!(!ANTHROPIC_OAUTH_BETA_HEADERS_1M.contains("claude-code-"));
    }

    #[test]
    fn legacy_filter_is_scoped_to_known_families() {
        for model in [
            "claude-opus-5",
            "claude-sonnet-5.5[1m]",
            "claude-3-7-sonnet",
            "claude-fable-5-1",
            "claude-haiku-4-5",
        ] {
            assert!(is_legacy_claude(model));
        }
        for model in [
            "claude-sonnet-5-6",
            "claude-opus-5-10",
            "claude-opus-6",
            "claude-nova-5",
            "claude-opus-latest",
        ] {
            assert!(!is_legacy_claude(model));
        }
    }

    #[test]
    fn max_output_tokens_match_published_model_limits() {
        for model in ALL_CLAUDE_MODELS {
            assert_eq!(anthropic_max_output_tokens(model), 128_000, "{model}");
        }
        assert_eq!(anthropic_max_output_tokens("unknown"), 32_768);
    }

    #[test]
    fn reasoning_caps_normalize_suffixes_and_dots() {
        let base = anthropic_reasoning_caps("claude-sonnet-5");
        assert_eq!(anthropic_reasoning_caps("claude-sonnet-5[1m]"), base);
        assert_eq!(anthropic_reasoning_caps("claude-sonnet-5-20260701"), base);
        assert_eq!(anthropic_reasoning_caps("Claude-Sonnet-5"), base);
        assert_eq!(
            anthropic_reasoning_caps("claude-opus-4.6"),
            anthropic_reasoning_caps("claude-opus-4-6")
        );
    }

    #[test]
    fn reasoning_caps_are_optimistic_for_future_generations() {
        for model in [
            "claude-sonnet-5-1",
            "claude-sonnet-6",
            "claude-opus-5",
            "claude-haiku-5",
            "claude-fable-6",
            "claude-nova-5",
        ] {
            let caps = anthropic_reasoning_caps(model);
            assert_eq!(
                caps,
                anthropic_reasoning_caps("claude-fable-5"),
                "{model} should default to the full modern ladder"
            );
        }
        assert!(!anthropic_reasoning_caps("claude-haiku-4-5").supports_reasoning_effort());
        assert!(!anthropic_reasoning_caps("claude-instant").supports_reasoning_effort());
    }
}
