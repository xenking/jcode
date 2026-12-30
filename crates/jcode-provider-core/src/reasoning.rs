//! Shared reasoning-effort ladders.
//!
//! Keep these in provider-core so provider runtimes and UI clients expose the
//! same ordered values. `swarm` is a Jcode UI sentinel rather than a
//! wire-level provider value, but it belongs in the selectable ladder.

/// OpenAI Responses API effort levels, followed by Jcode's swarm mode.
pub const OPENAI_SELECTABLE_EFFORTS: &[&str] = &[
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "swarm",
];

pub fn supports_openai_persistent(model: &str) -> bool {
    let model = crate::model_id::strip_long_context_suffix(model);
    model == "gpt-6.3-astra" || model.starts_with("gpt-6.3-astra-")
}

pub fn openai_model_efforts(model: &str, advertised: Option<&[String]>) -> Vec<&'static str> {
    let model = model.rsplit([':', '/']).next().unwrap_or(model);
    let mut efforts = openai_reasoning_efforts(model, advertised)
        .unwrap_or_else(|| OPENAI_SELECTABLE_EFFORTS.to_vec());
    if !efforts.contains(&"swarm") {
        efforts.push("swarm");
    }
    efforts
}

/// New-user preference for native OpenAI routes. Never force an unavailable level.
pub fn preferred_openai_effort(levels: &[&str]) -> Option<&'static str> {
    ["persistent", "low"]
        .into_iter()
        .find(|e| levels.contains(e))
}

fn add_openai_persistent(model: &str, efforts: &mut Vec<&'static str>) {
    if supports_openai_persistent(model) && !efforts.contains(&"persistent") {
        let index = efforts
            .iter()
            .position(|&e| e == "max")
            .map(|i| i + 1)
            .or_else(|| efforts.iter().position(|&e| e == "swarm"))
            .unwrap_or(efforts.len());
        efforts.insert(index, "persistent");
    }
}

/// OpenRouter's unified reasoning effort levels.
///
/// OpenRouter currently treats `max` as an alias for `xhigh`, so it is not a
/// separate rung in this ladder.
pub const OPENROUTER_SELECTABLE_EFFORTS: &[&str] =
    &["none", "minimal", "low", "medium", "high", "xhigh", "swarm"];

/// Direct DeepSeek effort levels, followed by Jcode's swarm mode.
pub const DEEPSEEK_SELECTABLE_EFFORTS: &[&str] = &["none", "low", "medium", "high", "max", "swarm"];

/// Effort a provider runs with when the caller has not selected one.
///
/// Clients that must display a concrete effort (for example the ACP
/// `reasoning_effort` select, which requires a `currentValue`) use this instead
/// of inventing a middle rung. Only documented defaults are covered; `None`
/// means the default is unknown.
pub fn default_reasoning_effort(
    provider_name: Option<&str>,
    model_name: Option<&str>,
) -> Option<&'static str> {
    let provider = provider_name.unwrap_or("").to_ascii_lowercase();
    let model = model_name.unwrap_or("").to_ascii_lowercase();
    let bare_model = model.rsplit([':', '/']).next().unwrap_or(model.as_str());

    // OpenRouter routes each model to an upstream whose own default applies.
    if provider.contains("openrouter") {
        return None;
    }

    if crate::anthropic::is_native_route(&provider) {
        return crate::anthropic::anthropic_default_effort(bare_model);
    }

    // DeepSeek thinking mode is enabled by default at effort `high`
    // (https://api-docs.deepseek.com/guides/thinking_mode).
    if provider.contains("deepseek") || model.contains("deepseek") {
        return Some("high");
    }

    if !provider.contains("openai-compatible") && supports_openai_persistent(bare_model) {
        return Some("persistent");
    }

    // Platform-API-only GPT Pro models only accept `high`.
    if crate::is_openai_api_only_pro_model(bare_model) {
        return Some("high");
    }

    // OpenAI reasoning models default to `medium` when no effort is sent.
    let is_openai_model = bare_model.starts_with("gpt-")
        || ["o1", "o3", "o4", "o5"]
            .iter()
            .any(|prefix| bare_model.starts_with(prefix));
    if provider.contains("openai") || provider.contains("codex") || is_openai_model {
        return Some("medium");
    }

    None
}

/// Ordered Antigravity effort suffixes encoded on sibling model IDs
/// (for example `gemini-4-neon-low`, `gemini-4-neon-medium`, `gemini-4-neon-high`,
/// `gemini-4-neon-xhigh`).
pub const ANTIGRAVITY_EFFORT_SUFFIXES: &[&str] = &["low", "medium", "high", "xhigh"];

/// Split an Antigravity effort-suffixed model ID into `(base_model, effort)`.
///
/// Strips an optional `antigravity:` prefix before matching `-low`, `-medium`,
/// `-high`, or `-xhigh`. Returns `None` for models without a recognized effort
/// suffix (such as `gemini-3-flash` or `gemini-4-carbon-disabled`).
pub fn split_antigravity_model_effort(model: &str) -> Option<(&str, &'static str)> {
    let trimmed = crate::strip_own_model_prefix(model, "antigravity:");
    for &effort in ANTIGRAVITY_EFFORT_SUFFIXES {
        let suffix_len = 1 + effort.len();
        if trimmed.len() > suffix_len {
            let split_at = trimmed.len() - suffix_len;
            if trimmed.is_char_boundary(split_at)
                && trimmed.as_bytes()[split_at] == b'-'
                && trimmed[split_at + 1..].eq_ignore_ascii_case(effort)
            {
                let base = &trimmed[..split_at];
                if !base.is_empty() {
                    return Some((base, effort));
                }
            }
        }
    }
    None
}

/// Discover the ordered selectable reasoning efforts for an Antigravity model
/// from a catalog of available Antigravity model IDs.
///
/// Returns matching sibling effort suffixes in canonical order (`low`,
/// `medium`, `high`, `xhigh`) followed by `"swarm"`, or an empty list when the
/// model does not have multiple sibling effort variants.
pub fn antigravity_efforts_from_catalog<'a, I>(
    model: &str,
    available_model_ids: I,
) -> Vec<&'static str>
where
    I: IntoIterator<Item = &'a str>,
{
    let Some((base, current_effort)) = split_antigravity_model_effort(model) else {
        return Vec::new();
    };
    let mut found = [false; 4];
    for id in available_model_ids {
        if let Some((candidate_base, effort)) = split_antigravity_model_effort(id)
            && candidate_base.eq_ignore_ascii_case(base)
            && let Some(pos) = ANTIGRAVITY_EFFORT_SUFFIXES
                .iter()
                .position(|e| *e == effort)
        {
            found[pos] = true;
        }
    }
    if let Some(pos) = ANTIGRAVITY_EFFORT_SUFFIXES
        .iter()
        .position(|e| *e == current_effort)
    {
        found[pos] = true;
    }
    let mut efforts: Vec<&'static str> = ANTIGRAVITY_EFFORT_SUFFIXES
        .iter()
        .zip(found)
        .filter_map(|(&effort, present)| present.then_some(effort))
        .collect();
    if efforts.len() < 2 {
        return Vec::new();
    }
    efforts.push("swarm");
    efforts
}

/// Claude effort choices in picker order, including the local swarm mode.
pub fn anthropic_selectable_efforts(model: &str) -> Vec<&'static str> {
    let caps = crate::anthropic_reasoning_caps(model);
    if !caps.supports_reasoning_effort() {
        return Vec::new();
    }
    let mut efforts = Vec::new();
    if !crate::anthropic::anthropic_thinking_always_on(model) {
        efforts.push("none");
    }
    efforts.extend(["low", "medium", "high"]);
    if caps.xhigh_effort {
        efforts.push("xhigh");
    }
    if caps.max_effort {
        efforts.push("max");
    }
    efforts.push("swarm");
    efforts
}

/// Infer the selectable effort ladder for an Antigravity model when the live
/// catalog is not yet available (for example during remote TUI bootstrap).
fn inferred_antigravity_efforts(model: &str) -> Vec<&'static str> {
    let trimmed = crate::strip_own_model_prefix(model, "antigravity:");
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        // Default Antigravity fallback model is `gemini-4-neon-low`.
        return vec!["low", "medium", "high", "xhigh", "swarm"];
    }
    let Some((base, effort)) = split_antigravity_model_effort(trimmed) else {
        return Vec::new();
    };
    let base_lower = base.to_ascii_lowercase();
    if base_lower.starts_with("gpt-oss-") {
        // Antigravity only ships a single `-medium` tier for `gpt-oss-*`.
        return Vec::new();
    }
    if base_lower == "gemini-3.1-pro" {
        return vec!["low", "high", "swarm"];
    }
    if base_lower.ends_with("-tiered") {
        return vec!["high", "xhigh", "swarm"];
    }
    if base_lower == "gemini-4-neon" || base_lower == "gemini-4-hydrogen" || effort == "xhigh" {
        return vec!["low", "medium", "high", "xhigh", "swarm"];
    }
    vec!["low", "medium", "high", "swarm"]
}

/// Convert a provider-advertised OpenAI/OpenRouter effort into the canonical
/// static value used by the provider trait.
pub fn canonical_reasoning_effort(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "none" => Some("none"),
        "minimal" => Some("minimal"),
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        "persistent" => Some("persistent"),
        _ => None,
    }
}

/// Explicit provider efforts for a native OpenAI route, if known. Account
/// catalog metadata wins except for values the model is documented to reject.
pub fn openai_reasoning_efforts(
    model: &str,
    advertised: Option<&[String]>,
) -> Option<Vec<&'static str>> {
    let model = crate::model_id::canonical(model);
    let model = crate::model_id::slash_base(&model);
    let is_62 = ["gpt-6.2-astra", "gpt-6.2-sol"].iter().any(|family| {
        model == *family
            || model.strip_prefix(family).is_some_and(|suffix| {
                suffix.len() == 11 && suffix.bytes().all(|c| c == b'-' || c.is_ascii_digit())
            })
    });
    let mut levels = if let Some(advertised) = advertised {
        advertised
            .iter()
            .filter_map(|effort| canonical_reasoning_effort(effort))
            .filter(|effort| {
                *effort != "persistent" && (!is_62 || !matches!(*effort, "none" | "minimal"))
            })
            .collect()
    } else if crate::is_openai_api_only_pro_model(model) {
        if model.starts_with("gpt-5-pro") {
            vec!["high"]
        } else {
            vec!["medium", "high", "xhigh"]
        }
    } else if is_62 || supports_openai_persistent(model) {
        vec!["low", "medium", "high", "xhigh", "max"]
    } else {
        return None;
    };
    add_openai_persistent(model, &mut levels);
    Some(levels)
}

/// Rungs of the canonical effort ladder, weakest first, as `(level, glyph)`.
///
/// `none` and `minimal` keep their circle marks; low through max use the
/// Spark family (✧ ✦ ✶ ✷ ✹), each a single-cell glyph. The UI shows the
/// symbol alone where hover text is available and prefixes list rows with it.
/// Swarm modes are orchestration sentinels, not rungs, so they have no glyph.
const EFFORT_GLYPHS: &[(&str, &str)] = &[
    ("none", "⦸"),
    ("minimal", "○"),
    ("low", "✧"),
    ("medium", "✦"),
    ("high", "✶"),
    ("xhigh", "✷"),
    ("max", "✹"),
    ("persistent", "◷"),
];

/// Compact glyph for a reasoning level, or `None` for swarm modes and values
/// that are not rungs (callers keep their text label for those).
pub fn reasoning_effort_glyph(level: &str) -> Option<&'static str> {
    let level = level.trim();
    EFFORT_GLYPHS
        .iter()
        .find(|(rung, _)| rung.eq_ignore_ascii_case(level))
        .map(|(_, glyph)| *glyph)
}

/// Zero-based position of a level on the canonical ladder, for color ramps
/// that must read the same on every model. `None` for swarm modes.
pub fn reasoning_effort_rank(level: &str) -> Option<u8> {
    let level = level.trim();
    EFFORT_GLYPHS
        .iter()
        .position(|(rung, _)| rung.eq_ignore_ascii_case(level))
        .map(|index| index as u8)
}

/// The strongest rank in the ladder, the top of a color ramp.
pub const REASONING_EFFORT_MAX_RANK: u8 = EFFORT_GLYPHS.len() as u8 - 1;

/// Infer the selectable effort ladder when only provider/model identity is
/// available, such as in a remote TUI session.
pub fn inferred_reasoning_efforts(
    provider_name: Option<&str>,
    model_name: Option<&str>,
) -> Vec<&'static str> {
    let provider = provider_name.unwrap_or_default().to_ascii_lowercase();
    let model = model_name.unwrap_or_default().to_ascii_lowercase();

    if provider.contains("antigravity") {
        return inferred_antigravity_efforts(&model);
    }

    if provider.contains("openrouter") {
        return OPENROUTER_SELECTABLE_EFFORTS.to_vec();
    }

    if provider.contains("deepseek") || model.contains("deepseek") {
        return DEEPSEEK_SELECTABLE_EFFORTS.to_vec();
    }

    if provider.contains("z.ai") || provider == "zai" || model.starts_with("glm-") {
        return OPENAI_SELECTABLE_EFFORTS.to_vec();
    }

    let is_openai_model = model.starts_with("gpt-")
        || model.starts_with("o1")
        || model.starts_with("o3")
        || model.starts_with("o4")
        || model.starts_with("o5");
    if provider.contains("openai-compatible") {
        return if is_openai_model {
            OPENAI_SELECTABLE_EFFORTS.to_vec()
        } else {
            Vec::new()
        };
    }

    let is_anthropic = crate::anthropic::is_native_route(&provider)
        || (provider.is_empty() && model.starts_with("claude-"));
    if is_anthropic {
        return anthropic_selectable_efforts(&model);
    }

    let is_openai = provider.contains("openai") || provider.contains("codex") || is_openai_model;
    if is_openai {
        return openai_model_efforts(&model, None);
    }

    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_route_efforts_match_the_provider_without_the_swarm_sentinel() {
        for model in [
            "gpt-6.3-astra",
            "gpt-6.3-astra-2026-10-12",
            "gpt-6.3-astra[1m]",
        ] {
            let route = openai_reasoning_efforts(model, None).unwrap();
            assert_eq!(
                route,
                ["low", "medium", "high", "xhigh", "max", "persistent"]
            );
            let advertised = ["high".into(), "max".into(), "persistent".into()];
            assert_eq!(
                openai_reasoning_efforts(model, Some(&advertised)).unwrap(),
                ["high", "max", "persistent"]
            );
        }
        assert_eq!(openai_reasoning_efforts("gpt-other", None), None);
        assert_eq!(
            openai_reasoning_efforts("gpt-other", Some(&["persistent".into()])),
            Some(vec![])
        );
    }

    #[test]
    fn provider_ladders_preserve_distinct_max_semantics() {
        assert_eq!(
            inferred_reasoning_efforts(Some("openai"), Some("gpt-5.4")),
            OPENAI_SELECTABLE_EFFORTS
        );
        assert!(OPENAI_SELECTABLE_EFFORTS.contains(&"max"));
        assert!(OPENAI_SELECTABLE_EFFORTS.contains(&"minimal"));
        assert!(OPENROUTER_SELECTABLE_EFFORTS.contains(&"minimal"));
        assert!(!OPENROUTER_SELECTABLE_EFFORTS.contains(&"max"));
        assert!(DEEPSEEK_SELECTABLE_EFFORTS.contains(&"max"));
        assert_eq!(
            inferred_reasoning_efforts(Some("openai-compatible:custom"), Some("gpt-5.6")),
            OPENAI_SELECTABLE_EFFORTS,
            "direct OpenAI-compatible runtimes use the OpenAI reasoning_effort vocabulary"
        );
    }

    #[test]
    fn default_effort_reports_documented_provider_defaults() {
        assert_eq!(
            default_reasoning_effort(Some("openai"), Some("openai:gpt-6.3-astra-20261201")),
            Some("persistent")
        );
        assert_eq!(
            default_reasoning_effort(Some("OpenCode Go"), Some("opencode-go:deepseek-v4.1-flash")),
            Some("high"),
            "DeepSeek thinking mode defaults to high, not medium (#2127)"
        );
        assert_eq!(
            default_reasoning_effort(Some("deepseek"), Some("deepseek-v4-pro")),
            Some("high")
        );
        assert_eq!(
            default_reasoning_effort(Some("openai"), Some("gpt-5.4")),
            Some("medium")
        );
        assert_eq!(
            default_reasoning_effort(Some("openai"), Some("gpt-5-pro")),
            Some("high")
        );
        assert_eq!(
            default_reasoning_effort(Some("openrouter"), Some("deepseek/deepseek-v4-pro")),
            None,
            "OpenRouter upstream defaults are unknown"
        );
        assert_eq!(
            default_reasoning_effort(Some("anthropic"), Some("claude-sonnet-4-6")),
            None
        );
        assert_eq!(default_reasoning_effort(None, None), None);
    }

    #[test]
    fn zai_and_glm_identities_expose_openai_efforts() {
        assert_eq!(
            inferred_reasoning_efforts(Some("Z.AI"), Some("glm-5.3")),
            OPENAI_SELECTABLE_EFFORTS
        );
        assert_eq!(
            inferred_reasoning_efforts(Some("openai-compatible:zai"), Some("glm-5.3-flash")),
            OPENAI_SELECTABLE_EFFORTS
        );
    }

    #[test]
    fn claude_names_do_not_override_a_gateway() {
        let model = Some("claude-opus-5-6");
        for provider in [
            "openrouter",
            "copilot",
            "bedrock",
            "cursor",
            "openai-compatible:claude",
        ] {
            assert_eq!(
                default_reasoning_effort(Some(provider), model),
                default_reasoning_effort(Some(provider), Some("other-model")),
                "{provider}"
            );
            let levels = inferred_reasoning_efforts(Some(provider), model);
            assert!(!levels.contains(&"max"), "{provider}");
            if provider == "openrouter" {
                assert_eq!(levels, OPENROUTER_SELECTABLE_EFFORTS);
            }
        }
        assert_eq!(
            default_reasoning_effort(Some("claude-oauth@work"), model),
            Some("medium")
        );
    }

    #[test]
    fn anthropic_ladder_comes_from_model_capabilities() {
        for model in ["claude-opus-5-6", "claude-sonnet-5.6[1m]"] {
            assert_eq!(
                default_reasoning_effort(Some("claude-oauth"), Some(model)),
                Some("medium")
            );
            assert_eq!(
                anthropic_selectable_efforts(model),
                ["low", "medium", "high", "xhigh", "max", "swarm"]
            );
        }
        assert!(
            inferred_reasoning_efforts(Some("anthropic"), Some("claude-sonnet-4-6")).is_empty()
        );
    }

    /// The compact glyph is the whole effort display now: one mark per rung
    /// (⦸ ○, then the Spark family ✧ ✦ ✶ ✷ ✹), so the status line, the
    /// composer pill and the pickers cannot drift apart.
    #[test]
    fn effort_glyphs_follow_the_spark_ladder() {
        assert_eq!(reasoning_effort_glyph("none"), Some("⦸"));
        assert_eq!(reasoning_effort_glyph("minimal"), Some("○"));
        assert_eq!(reasoning_effort_glyph("low"), Some("✧"));
        assert_eq!(reasoning_effort_glyph("medium"), Some("✦"));
        assert_eq!(reasoning_effort_glyph("high"), Some("✶"));
        assert_eq!(reasoning_effort_glyph("xhigh"), Some("✷"));
        assert_eq!(reasoning_effort_glyph("max"), Some("✹"));
        // Case and stray whitespace come from provider echoes.
        assert_eq!(reasoning_effort_glyph(" High "), Some("✶"));
    }

    #[test]
    fn effort_glyphs_skip_modes_and_unknown_levels() {
        for mode in ["swarm", "swarm-deep", "default", "auto", "", "future"] {
            assert_eq!(
                reasoning_effort_glyph(mode),
                None,
                "{mode} is not a reasoning rung"
            );
        }
    }

    #[test]
    fn effort_ranks_order_the_ladder_for_color_ramps() {
        let ranks: Vec<u8> = ["none", "minimal", "low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .filter_map(reasoning_effort_rank)
            .collect();
        assert_eq!(ranks, vec![0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(reasoning_effort_rank("swarm"), None);
    }

    #[test]
    fn antigravity_splits_and_discovers_sibling_effort_ladders() {
        assert_eq!(
            split_antigravity_model_effort("gemini-4-neon-low"),
            Some(("gemini-4-neon", "low"))
        );
        assert_eq!(
            split_antigravity_model_effort("antigravity:gemini-4-neon-xhigh"),
            Some(("gemini-4-neon", "xhigh"))
        );
        assert_eq!(
            split_antigravity_model_effort("gemini-4-hydrogen-tiered-xhigh"),
            Some(("gemini-4-hydrogen-tiered", "xhigh"))
        );
        assert_eq!(
            split_antigravity_model_effort("claude-opus-5-5-medium"),
            Some(("claude-opus-5-5", "medium"))
        );
        assert_eq!(split_antigravity_model_effort("gemini-3-flash"), None);
        assert_eq!(
            split_antigravity_model_effort("gemini-4-carbon-disabled"),
            None
        );

        let catalog = [
            "gemini-4-neon-low",
            "gemini-4-neon-medium",
            "gemini-4-neon-high",
            "gemini-4-neon-xhigh",
            "gemini-4-hydrogen-tiered-high",
            "gemini-4-hydrogen-tiered-xhigh",
            "claude-opus-5-5-low",
            "claude-opus-5-5-medium",
            "claude-opus-5-5-high",
            "gpt-oss-120b-medium",
            "gemini-3-flash",
            "gemini-5-future-low",
            "gemini-5-future-xhigh",
        ];
        assert_eq!(
            antigravity_efforts_from_catalog("gemini-4-neon-low", catalog),
            vec!["low", "medium", "high", "xhigh", "swarm"]
        );
        assert_eq!(
            antigravity_efforts_from_catalog("gemini-4-hydrogen-tiered-high", catalog),
            vec!["high", "xhigh", "swarm"]
        );
        assert_eq!(
            antigravity_efforts_from_catalog("claude-opus-5-5-low", catalog),
            vec!["low", "medium", "high", "swarm"]
        );
        assert_eq!(
            antigravity_efforts_from_catalog("gemini-5-future-low", catalog),
            vec!["low", "xhigh", "swarm"]
        );
        assert!(antigravity_efforts_from_catalog("gpt-oss-120b-medium", catalog).is_empty());
        assert!(antigravity_efforts_from_catalog("gemini-3-flash", catalog).is_empty());

        // Provider inference checks Antigravity before Anthropic/OpenAI model prefixes.
        assert_eq!(
            inferred_reasoning_efforts(Some("antigravity"), Some("gemini-4-neon-low")),
            vec!["low", "medium", "high", "xhigh", "swarm"]
        );
        assert_eq!(
            inferred_reasoning_efforts(Some("antigravity"), Some("claude-opus-5-5-low")),
            vec!["low", "medium", "high", "swarm"]
        );
        assert_eq!(
            inferred_reasoning_efforts(Some("antigravity"), Some("gemini-3.1-pro-low")),
            vec!["low", "high", "swarm"]
        );
        assert!(
            inferred_reasoning_efforts(Some("antigravity"), Some("gpt-oss-120b-medium")).is_empty()
        );
        assert!(inferred_reasoning_efforts(Some("antigravity"), Some("gemini-3-flash")).is_empty());
    }
}

#[test]
fn persistent_effort_after_max() {
    assert_eq!(preferred_openai_effort(&["high"]), None);
    assert_eq!(preferred_openai_effort(&["low", "max"]), Some("low"));
    assert_eq!(
        preferred_openai_effort(&["low", "persistent"]),
        Some("persistent")
    );
    let levels = inferred_reasoning_efforts(Some("openai"), Some("gpt-6.3-astra"));
    assert_eq!(
        levels,
        [
            "low",
            "medium",
            "high",
            "xhigh",
            "max",
            "persistent",
            "swarm"
        ]
    );
    assert_eq!(
        openai_model_efforts("gpt-6.3-astra", Some(&["high".into()])),
        ["high", "persistent", "swarm"]
    );
}
