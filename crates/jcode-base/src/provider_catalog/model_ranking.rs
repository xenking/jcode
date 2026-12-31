use super::*;

/// A local Ollama login is not consent to use its remote `:cloud` or
/// `:<size>-cloud` routes. They remain selectable explicitly in the picker.
pub(crate) fn local_model_requires_selection(profile_id: &str, model: &str) -> bool {
    let ollama = profile_id.trim().eq_ignore_ascii_case(OLLAMA_PROFILE.id);
    if !ollama && !profile_id.trim().eq_ignore_ascii_case(LMSTUDIO_PROFILE.id) {
        return false;
    }
    model.chars().any(char::is_control)
        || (ollama
            && model
                .trim()
                .rsplit_once([':', '-'])
                .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case("cloud")))
}

pub fn newest_released_model_for_openai_compatible_profile(profile_id: &str) -> Option<String> {
    newest_eligible_profile_model(profile_id, None)
}

/// Custom endpoints own their defaults. A Muse subscription must never
/// silently opt into a Contributor model with a different content-use policy.
pub fn profile_uses_catalog_default(profile_id: &str) -> bool {
    openai_compatible_profile_by_id(profile_id).is_some_and(|profile| {
        profile.id != OPENAI_COMPAT_PROFILE.id && profile.id != "muse-subscription"
    })
}

/// Only configured defaults belong in the runtime's explicit model slot.
/// Built-in profiles resolve a provisional default from their own catalog.
pub fn profile_model_pin(profile: &ResolvedOpenAiCompatibleProfile) -> Option<String> {
    if profile_uses_catalog_default(&profile.id) {
        None
    } else {
        profile.default_model.clone()
    }
}

/// Intersect the endpoint's snapshot with the usable routes *before* ranking.
/// Otherwise an unavailable winner hides the next release and callers fall
/// back to the first (often oldest) row.
pub(crate) fn newest_eligible_profile_model(
    profile_id: &str,
    candidates: Option<&[&str]>,
) -> Option<String> {
    if !profile_uses_catalog_default(profile_id) {
        return None;
    }
    let profile = openai_compatible_profile_by_id(profile_id)?;
    let resolved = resolve_openai_compatible_profile_endpoint(profile, None);
    newest_released_model_for_resolved_openai_compatible_profile(profile_id, &resolved, candidates)
}

pub(super) fn newest_released_model_for_resolved_openai_compatible_profile(
    profile_id: &str,
    resolved: &ResolvedOpenAiCompatibleProfile,
    candidates: Option<&[&str]>,
) -> Option<String> {
    let mut cache = jcode_provider_openrouter::load_disk_cache_entry_for_namespace(&resolved.id)?;
    if cache
        .source_api_base
        .as_deref()
        .and_then(normalize_api_base)
        != normalize_api_base(&resolved.api_base)
    {
        return None;
    }
    if let Some(candidates) = candidates {
        let eligible: HashSet<_> = candidates.iter().copied().collect();
        cache
            .models
            .retain(|model| eligible.contains(model.id.trim()));
    }
    // Ranking is a pure function of the profile, its API base, and the cached
    // catalog, but costs ~8ms for OpenRouter's catalog. Every provider fork
    // (each client reconnect) resolves it, so remember the answer for this
    // exact catalog content. The key hashes the ranked inputs (ids and release
    // times), so two different catalogs never share an entry even if written
    // within the same second; the hash is ~100x cheaper than the ranking.
    type Key = (String, String, Option<String>, u64);
    static MEMO: std::sync::LazyLock<std::sync::Mutex<HashMap<Key, Option<String>>>> =
        std::sync::LazyLock::new(Default::default);
    let content_hash = {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for model in &cache.models {
            model.id.hash(&mut hasher);
            model.created.hash(&mut hasher);
        }
        hasher.finish()
    };
    let key: Key = (
        profile_id.to_string(),
        resolved.api_base.clone(),
        cache.source_api_base.clone(),
        content_hash,
    );
    if let Some(hit) = MEMO
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
    {
        return hit.clone();
    }
    let ranked = preferred_profile_catalog_model(profile_id, &cache.models);
    let mut memo = MEMO.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if memo.len() > 64 {
        memo.clear();
    }
    memo.insert(key, ranked.clone());
    ranked
}

/// Rank the models returned by this exact built-in profile. Both fresh HTTP
/// responses and source-checked disk snapshots use this policy.
pub fn preferred_profile_catalog_model(
    profile_id: &str,
    models: &[jcode_provider_openrouter::ModelInfo],
) -> Option<String> {
    if !profile_uses_catalog_default(profile_id) {
        return None;
    }

    // Proxies with a curated flagship order (OpenRouter carries Claude/GPT
    // under vendor prefixes) rank by quality first. Plain recency picks
    // whatever shipped last; live, that put OpenRouter on
    // `mistralai/mistral-large-4-0` over `anthropic/claude-opus-5.5`.
    let chat: Vec<_> = models
        .iter()
        .filter(|model| !local_model_requires_selection(profile_id, &model.id))
        .map(|model| (model.id.trim(), model.created))
        .filter(|(id, _)| !id.is_empty() && is_listable_model_name(id))
        .collect();
    // Local servers can omit every release date and have no bundled model
    // to anchor a version comparison. Never guess among multiple undated IDs.
    if matches!(profile_id, "ollama" | "lmstudio")
        && let [(id, None)] = chat.as_slice()
    {
        return Some((*id).to_owned());
    }
    let chat_ids: Vec<_> = chat.iter().map(|&(id, _)| id).collect();
    if let Some(flagship) = ranked_flagship_for_provider(profile_id, &chat_ids) {
        return Some(flagship);
    }

    let dated = chat
        .iter()
        .enumerate()
        .filter_map(|(index, &(id, created))| {
            let tier = openai_compatible_model_quality_tier(id);
            Some((tier, created?, std::cmp::Reverse(index), id))
        })
        .max_by_key(|(tier, created, reverse_index, _)| (*tier, *created, *reverse_index))
        .map(|(_, created, _, id)| (id, created));
    // Many compatible /models responses do not contain a release timestamp.
    // Follow an unambiguous numbered sibling, not catalog order or a number
    // from a different family (often a parameter count or context size).
    let anchor = dated
        .map(|(id, _)| id)
        .or_else(|| openai_compatible_profile_by_id(profile_id)?.default_model)?;
    // A bigger number must not override a known, earlier release date. Some
    // vendors stamp a whole batch alike, so allow numeric ties within a batch.
    let siblings = chat
        .into_iter()
        .filter(|&(_, date)| date.is_none() || date == dated.map(|(_, created)| created));
    newest_numbered_sibling(anchor, siblings)
        .or_else(|| dated.map(|(id, _)| id))
        .map(str::to_owned)
}

/// Only a terminal numeric release may change: glm-4.9 -> glm-4.10,
/// MiniMax-M2.7 -> MiniMax-M3. Keep the full prefix (including the vendor)
/// and return the endpoint's original wire spelling. Never strip a specialist
/// suffix to manufacture a match or treat a snapshot date as a version.
fn newest_numbered_sibling<'a>(
    anchor: &str,
    models: impl Iterator<Item = (&'a str, Option<u64>)>,
) -> Option<&'a str> {
    fn release(id: &str) -> Option<(&str, Vec<u32>)> {
        let prefix = id.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
        if prefix.is_empty() || prefix.len() == id.len() {
            return None;
        }
        let mut version = Vec::new();
        for part in id[prefix.len()..].split('.') {
            if part.len() > 3 {
                return None;
            }
            // A malformed component disqualifies the entire release, not just that part.
            let Ok(number) = part.parse::<u32>() else {
                return None;
            };
            version.push(number);
        }
        while version.last() == Some(&0) {
            version.pop();
        }
        Some((prefix, version))
    }
    let (family, _) = release(anchor)?;
    models
        .enumerate()
        .filter_map(|(index, (id, created))| {
            let (prefix, version) = release(id)?;
            prefix.eq_ignore_ascii_case(family).then_some((
                version,
                created.is_some(),
                std::cmp::Reverse(index),
                id,
            ))
        })
        .max()
        .map(|(_, _, _, id)| id)
}

/// Cheap/small/fast tier markers. A model id whose tokens include one of these
/// is a cheaper or smaller variant that must not become a profile's default
/// while a stronger sibling exists. Matched on whole tokens (split on
/// non-alphanumeric) so brand names like `minimax` are not mistaken for
/// `mini`/`max`.
const OPENAI_COMPAT_CHEAP_TIER_MARKERS: &[&str] = &[
    "mini",
    "nano",
    "lite",
    "small",
    "tiny",
    "flash",
    "instant",
    "air",
    "micro",
    "lightning",
    "haiku",
    "scout",
    "edge",
    "lowcost",
];

/// Flagship/strong tier markers. A model id whose tokens include one of these
/// advertises itself as a provider's top-tier or specialized-strong model.
const OPENAI_COMPAT_FLAGSHIP_TIER_MARKERS: &[&str] = &[
    "opus", "max", "ultra", "pro", "plus", "large", "coder", "code", "reasoner", "405b", "480b",
    "235b", "671b", "256b",
];

/// Coarse cross-vendor quality tier for an openai-compatible catalog model id
/// (higher is stronger): `2` = flagship-marked, `0` = cheap/small-marked, `1`
/// otherwise (a bare frontier id like `gpt-5.5` or `minimax-m2.7`).
///
/// This relies on the near-universal naming convention that cheaper variants
/// carry a size/speed marker (`mini`, `flash`, `air`, ...) and flagship variants
/// carry a top-tier marker (`max`, `pro`, `opus`, `coder`, ...). It is a coarse
/// heuristic only used to break the "newest model" tie sensibly; the user can
/// always override the selected model.
pub(super) fn openai_compatible_model_quality_tier(model_id: &str) -> u8 {
    let lower = model_id.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let has = |markers: &[&str]| markers.iter().any(|marker| tokens.contains(marker));
    // Flagship markers win when both are present (e.g. `qwen3-coder-30b`): a
    // strong-specialization signal outweighs a size token.
    if has(OPENAI_COMPAT_FLAGSHIP_TIER_MARKERS) {
        return 2;
    }
    if has(OPENAI_COMPAT_CHEAP_TIER_MARKERS) {
        return 0;
    }
    1
}

pub fn is_listable_model_name(model: &str) -> bool {
    jcode_provider_core::is_listable_model_name(model)
        && !model_name_is_likely_non_chat(model.trim())
}

/// Heuristic to keep obviously non-chat models (embeddings, speech, image,
/// rerankers, etc.) out of the chat model picker. OpenAI-compatible profiles
/// (e.g. NVIDIA NIM, FPT, Chutes, Groq) and Bedrock expose their *entire*
/// catalog, which otherwise floods the picker with hundreds of models that
/// can't be used for chat. The match is conservative and token-boundary aware
/// so it won't drop a legitimately named chat model.
fn model_name_is_likely_non_chat(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    // Strip any provider/path prefix so "01-ai/yi-large" -> matches on the full
    // string but boundary tokens still work across '/', '.', '-', '_' and ':'.
    let tokens: Vec<&str> = lower
        .split(|c: char| !(c.is_ascii_alphanumeric()))
        .filter(|t| !t.is_empty())
        .collect();

    const SUBSTRING_MARKERS: &[&str] = &[
        "embed",
        "embedding",
        "rerank",
        "reranker",
        "whisper",
        "speech",
        "tts",
        "stt",
        "transcribe",
        "voxtral",
        "moderation",
        "guard",
        "upscale",
        "outpaint",
        "nemoretriever",
        "riva-translate",
        "gpt-audio",
        "style-transfer",
        "video-detector",
        "dall-e",
    ];
    if SUBSTRING_MARKERS.iter().any(|m| lower.contains(m)) {
        return true;
    }

    const TOKEN_MARKERS: &[&str] = &[
        "vits",
        "pegasus",
        "asr",
        "ocr",
        "kie",
        "vad",
        "diffusion",
        "image",
        "vision",
        "bge",
        "gte",
        "e5",
        "nvclip",
        "orpheus",
        "lyria",
        "deplot",
        "parse",
        "gliner",
        "fuyu",
        "kosmos",
        "neva",
        "vila",
        "nvembed",
        "reward",
        "sora",
        "dalle",
        "realtime",
        "audio",
        "video",
    ];
    // Vision-language chat is legitimate, but a vision/chat marker must not
    // rescue an independently disqualifying media token (such as Sora).
    let vision_chat = tokens.contains(&"instruct")
        || tokens.contains(&"chat")
        || tokens.contains(&"vl")
        || tokens.contains(&"deepseek");
    tokens
        .iter()
        .any(|t| TOKEN_MARKERS.contains(t) && !(*t == "vision" && vision_chat))
}

#[cfg(test)]
mod listable_tests {
    use super::{is_listable_model_name, model_name_is_likely_non_chat};

    #[test]
    fn keeps_real_chat_models() {
        for model in [
            "claude-opus-4-8",
            "gpt-5.5",
            "gemini-3.1-pro",
            "MiniMax-M2.5",
            "Qwen/Qwen3-235B-A22B-Thinking-2507",
            "Llama-3.3-70B-Instruct",
            "Qwen2.5-VL-7B-Instruct",
            "01-ai/yi-large",
            "anthropic/claude-opus-4.8",
            "deepseek-chat",
            "deepseek-v4-flash-vision-exp",
            "deepseek/deepseek-v4-flash-vision-exp",
            "a6api:deepseek-future-vision-preview",
            "kimi-k2",
        ] {
            assert!(
                is_listable_model_name(model),
                "expected chat model to be listable: {model}"
            );
        }
    }

    #[test]
    fn drops_non_chat_models() {
        for model in [
            "amazon.titan-embed-text-v2:0",
            "cohere.embed-v4:0",
            "Vietnamese_Embedding",
            "text-embedding-3-large",
            "FPT.AI-whisper-large-v3-turbo",
            "FPT.AI-whisper-medium",
            "FPT.AI-VITs",
            "FPT.AI-KIE-v1.7",
            "twelvelabs.pegasus-1-2-v1:0",
            "whisper-large-v3",
            "voxtral-small",
            "BAAI/bge-reranker-v2-m3",
            "llama-guard-3-8b",
            "omni-moderation-latest",
            "baai/bge-m3",
            "multilingual-e5-large",
            "gte-qwen2-7b",
            "nvidia/nvclip",
            "canopylabs/orpheus-v1-english",
            "google/lyria-3-pro-preview",
            "google/deplot",
            "nvidia/nemoretriever-parse",
            "nvidia/riva-translate-4b-instruct",
            "us.stability.stable-fast-upscale-v1:0",
            "us.stability.stable-outpaint-v1:0",
            "adept/fuyu-8b",
            "microsoft/kosmos-2",
            "nvidia/gliner-pii",
            "openai/gpt-audio",
            "openai/gpt-audio-mini",
            "us.stability.stable-style-transfer-v1:0",
            "nvidia/nemotron-4-340b-reward",
            "nvidia/ai-synthetic-video-detector",
            "sora-2-pro",
            "openai/sora-2",
            "dall-e-3",
            "gpt-image-1",
            "gpt-4o-audio-preview",
            "gpt-4o-realtime-preview",
            "gpt-realtime",
            "sora-2-vision-chat",
            "deepseek-image-vision",
        ] {
            assert!(
                model_name_is_likely_non_chat(model),
                "expected non-chat model to be filtered: {model}"
            );
            assert!(!is_listable_model_name(model));
        }
    }

    #[test]
    fn empty_and_sentinels_filtered() {
        assert!(!is_listable_model_name(""));
        assert!(!is_listable_model_name("   "));
        assert!(!is_listable_model_name("copilot models"));
        assert!(!is_listable_model_name("openrouter models"));
    }
}

pub(crate) fn globally_preferred_model_rank(model: &str) -> (u8, usize) {
    let normalized = normalize_model_for_preference(model);
    let openai_default = normalize_model_for_preference(jcode_provider_core::DEFAULT_OPENAI_MODEL);
    let claude_default = normalize_model_for_preference(jcode_provider_core::DEFAULT_CLAUDE_MODEL);

    let generation = jcode_provider_core::model_generation_rank(model);
    let default_generation =
        jcode_provider_core::model_generation_rank(jcode_provider_core::DEFAULT_OPENAI_MODEL);
    let newer_gpt = model_routing_policy::parse_gpt_frontier_version(&normalized).is_some()
        && generation < default_generation;
    if newer_gpt || normalized == openai_default {
        return (0, generation);
    }
    // Previous OpenAI flagship profile, then the clean release id some catalogs
    // expose instead of jcode's Sol route. Both still outrank the Claude default.
    if normalized == "gpt-5.6-sol" {
        return (1, 0);
    }
    if normalized == "gpt-5.6" {
        return (1, 1);
    }
    let claude_default_generation =
        jcode_provider_core::model_generation_rank(jcode_provider_core::DEFAULT_CLAUDE_MODEL);
    if normalized == claude_default
        || (normalized.starts_with("claude-opus-") && generation < claude_default_generation)
    {
        return (2, generation);
    }
    if let Some(position) =
        normalized_preference_order(jcode_provider_core::models::PROXIED_CLAUDE_MODELS)
            .iter()
            .position(|candidate| *candidate == normalized)
    {
        return (3, position);
    }
    if let Some(position) = normalized_preference_order(jcode_provider_core::ALL_OPENAI_MODELS)
        .iter()
        .position(|candidate| *candidate == normalized)
    {
        return (4, position);
    }

    // Unknown provider families retain catalog order as the final fallback.
    (5, usize::MAX)
}

/// Pick the highest-ranked recognized candidate without reading a model catalog.
pub fn ranked_flagship_for_provider(provider_id: &str, models: &[&str]) -> Option<String> {
    let fallback;
    let provider_id = if let Some(id) = normalized_auth_provider_id(Some(provider_id)) {
        Some(id)
    } else {
        fallback = provider_id.trim().to_ascii_lowercase();
        Some(fallback.as_str())
    };
    let selectable;
    let models = if provider_id == Some("copilot") {
        selectable = models
            .iter()
            .copied()
            .filter(|id| is_selectable_copilot_model_id(id))
            .collect::<Vec<_>>();
        &selectable[..]
    } else {
        models
    };
    newest_frontier_release(provider_id, models).or_else(|| {
        let orders = provider_preferred_model_orders(provider_id);
        models
            .iter()
            .map(|model| (*model, preferred_model_rank(orders, model)))
            .filter(|(_, rank)| *rank != usize::MAX)
            .min_by_key(|(_, rank)| *rank)
            .map(|(model, _)| model.to_string())
    })
}

/// Curated flagship-first order for Bedrock-hosted models. Bedrock ids carry a
/// vendor prefix (`anthropic.claude-opus-4-...`, `us.anthropic.claude-...`) which
/// `normalize_model_for_preference` strips before matching,
/// so the bare canonical ids here line up with the live route ids. Claude Opus
/// is the flagship, then Sonnet, then Nova/Llama/Mistral, then Haiku/cheap.
const ALL_BEDROCK_MODELS: &[&str] = &[
    "claude-opus-4",
    "claude-sonnet-4",
    "claude-3-7-sonnet",
    "claude-3-5-sonnet",
    "amazon.nova-pro",
    "meta.llama3-1-405b-instruct",
    "mistral.mistral-large",
    "claude-3-5-haiku",
    "amazon.nova-lite",
    "amazon.nova-micro",
];

/// Curated flagship-first order for Antigravity OAuth.
/// `gemini-4-neon-low` is the default Antigravity model, ahead of higher-effort
/// Neon variants and legacy Gemini 3/2.5 models.
const ALL_ANTIGRAVITY_MODELS: &[&str] = &[
    "gemini-4-neon-low",
    "gemini-4-neon-medium",
    "gemini-4-neon-high",
    "gemini-4-neon-xhigh",
    "gemini-4-hydrogen-low",
    "gemini-4-hydrogen-medium",
    "gemini-4-hydrogen-high",
    "gemini-4-argon-low",
    "gemini-4-argon-medium",
    "gemini-4-argon-high",
];

/// Curated flagship-first order for Gemini (Code Assist OAuth + Gemini API).
/// `pro` is Gemini's flagship tier and `flash`/`lite` are the cheaper tiers, so
/// (unlike Claude/OpenAI) `pro` must NOT be treated as a non-flagship marker for
/// this family. Listed newest-and-strongest first.
const ALL_GEMINI_MODELS: &[&str] = &[
    "gemini-3.1-pro",
    "gemini-3-pro",
    "gemini-2.5-pro",
    "gemini-1.5-pro",
    "gemini-3-flash",
    "gemini-2.5-flash",
    "gemini-2.0-flash",
    "gemini-1.5-flash",
];

/// Curated flagship-first order for Grok (Grok Build subscription). Newer
/// bare `grok-N.M` releases auto-promote via [`frontier_families`]; `code`/
/// `fast` variants never do.
const ALL_GROK_MODELS: &[&str] = &["grok-4.7", "grok-4.6", "grok-4.5", "grok-code-fast-1"];

/// Flagship-first preference tiers used only to break ties when falling back to
/// an arbitrary matching route after a login. Each inner slice is one curated
/// family ordered best-first; earlier families outrank later ones. Returns an
/// empty slice for providers without a curated order (local OpenAI-compatible,
/// raw OpenRouter, ...), which preserves live-catalog order.
///
/// Copilot and Cursor proxy Claude/OpenAI models under their bare canonical ids
/// (`copilot:claude-opus-4-8`), so they share the same "catalog lists the cheap
/// model first" hazard as a direct login and get the combined Claude+OpenAI
/// order. The Claude/OpenAI subscription default bias mirrors jcode's global
/// default model. Bedrock/Azure/Gemini/Antigravity are native hosted catalogs
/// whose route lists are often ordered oldest-first, so they get an explicit
/// curated order too.
pub(crate) fn provider_preferred_model_orders(
    provider_id: Option<&str>,
) -> &'static [&'static [&'static str]] {
    match provider_id {
        Some("claude") | Some("claude-api") => &[jcode_provider_core::ALL_CLAUDE_MODELS],
        Some("openai") | Some("openai-api") => &[jcode_provider_core::ALL_OPENAI_MODELS],
        // OpenRouter also proxies both families (`anthropic/claude-opus-5.5`,
        // `openai/gpt-6-astra`); the vendor prefix is stripped before ranking.
        Some("cursor") => &[
            &[crate::provider_catalog::cursor::DEFAULT_MODEL],
            jcode_provider_core::models::PROXIED_CLAUDE_MODELS,
            jcode_provider_core::ALL_OPENAI_MODELS,
        ],
        Some("copilot") | Some("openrouter") => &[
            jcode_provider_core::models::PROXIED_CLAUDE_MODELS,
            jcode_provider_core::ALL_OPENAI_MODELS,
        ],
        Some("grok-build" | "xai") => &[ALL_GROK_MODELS],
        Some("bedrock") => &[ALL_BEDROCK_MODELS],
        // Azure hosts the OpenAI family.
        Some("azure-openai") => &[jcode_provider_core::ALL_OPENAI_MODELS],
        // Gemini (Code Assist OAuth) serves Gemini models; Antigravity defaults
        // to Gemini 4 Neon Low and falls back to the general Gemini order when
        // an account only exposes legacy Gemini 3/2.5 models.
        Some("gemini" | "gemini-api") => &[ALL_GEMINI_MODELS],
        Some("antigravity") => &[ALL_ANTIGRAVITY_MODELS, ALL_GEMINI_MODELS],
        _ => &[],
    }
}

/// Rank a (possibly date-suffixed) catalog model id against flagship-first
/// preference tiers. Lower is more preferred: an earlier family tier always
/// outranks a later one, and within a tier the curated position decides.
/// Unknown models sort last so they only win when nothing curated matches.
pub(crate) fn preferred_model_rank(orders: &[&'static [&'static str]], model: &str) -> usize {
    const TIER_STRIDE: usize = 10_000;
    let normalized = normalize_model_for_preference(model);
    for (tier, order) in orders.iter().enumerate() {
        if let Some(position) = normalized_preference_order(order)
            .iter()
            .position(|candidate| *candidate == normalized)
        {
            return tier * TIER_STRIDE + position;
        }
    }
    usize::MAX
}

/// `order` with every id passed through [`normalize_model_for_preference`],
/// memoized per curated list. Ranking a catalog compares every catalog model
/// against every curated id; re-normalizing the curated side each time made a
/// single OpenRouter catalog ranking cost ~80ms (it runs on every new session).
/// Curated orders are `&'static` constants, so the slice address identifies
/// them.
fn normalized_preference_order(order: &'static [&'static str]) -> std::sync::Arc<Vec<String>> {
    type OrderCache =
        std::sync::Mutex<std::collections::HashMap<(usize, usize), std::sync::Arc<Vec<String>>>>;
    static CACHE: std::sync::LazyLock<OrderCache> = std::sync::LazyLock::new(Default::default);
    let key = (order.as_ptr() as usize, order.len());
    if let Ok(cache) = CACHE.lock()
        && let Some(hit) = cache.get(&key)
    {
        return hit.clone();
    }
    let normalized = std::sync::Arc::new(
        order
            .iter()
            .map(|candidate| normalize_model_for_preference(candidate))
            .collect::<Vec<_>>(),
    );
    if let Ok(mut cache) = CACHE.lock() {
        cache.insert(key, normalized.clone());
    }
    normalized
}

/// Normalize a model id for flagship-preference comparison: lowercase, drop a
/// `[1m]` long-context suffix, strip a trailing 8-digit `-YYYYMMDD` date so live
/// dated ids (`claude-haiku-4-5-20251001`) match bare canonical ids
/// (`claude-haiku-4-5`), and strip hosted-vendor prefixes/suffixes so Bedrock and
/// proxy ids line up with the curated bare ids.
///
/// Examples:
///   `us.anthropic.claude-opus-4-20250514-v1:0` -> `claude-opus-4`
///   `anthropic.claude-3-5-sonnet-20241022-v2:0` -> `claude-3-5-sonnet`
///   `accounts/fireworks/models/qwen3-coder` -> `qwen3-coder`
///   `models/gemini-3-pro-preview` -> `gemini-3-pro`
pub(crate) fn normalize_model_for_preference(model: &str) -> String {
    let mut id = jcode_provider_core::model_id::canonical(model);

    // Drop a `/`-qualified path prefix (`accounts/x/models/y`, `models/gemini`).
    if let Some(idx) = id.rfind('/') {
        id = id[idx + 1..].to_string();
    }

    // Drop a trailing Bedrock version tag (`-v1:0`, `-v2:0`, `:0`).
    if let Some(idx) = id.find(":0") {
        id = id[..idx].to_string();
    }
    if let Some(stripped) = strip_trailing_bedrock_version(&id) {
        id = stripped;
    }

    id = jcode_provider_core::model_id::strip_date_suffix(&id).to_string();

    // Drop a trailing `-preview`/`-exp`/`-latest` marketing suffix so Gemini
    // preview ids match their canonical family entry.
    for suffix in ["-preview", "-exp", "-latest"] {
        if let Some(base) = id.strip_suffix(suffix) {
            id = base.to_string();
        }
    }

    // Drop a leading hosted-vendor segment (`anthropic.`, `us.anthropic.`,
    // `meta.`, `amazon.`, `mistral.`) so `anthropic.claude-opus-4` matches the
    // curated `claude-opus-4`. Keep `amazon.nova`/`meta.llama`/`mistral.` whole
    // because those families are listed with their vendor prefix in
    // `ALL_BEDROCK_MODELS`; only strip the region + the redundant `anthropic.`.
    id = strip_bedrock_region_prefix(&id);
    if let Some(rest) = id.strip_prefix("anthropic.") {
        id = rest.to_string();
    }

    // Copilot and OpenRouter spell Claude releases with dots
    // (`claude-opus-4.6`) while the curated catalog uses hyphens
    // (`claude-opus-4-6`). Without this, dotted ids never match the curated
    // order and Copilot/Desktop fall back to arbitrary catalog order.
    if id.starts_with("claude-") {
        id = id.replace('.', "-");
    }

    id
}

/// Strip a leading Bedrock region routing segment (`us.`, `eu.`, `apac.`,
/// `us-gov.`) from a model id.
fn strip_bedrock_region_prefix(id: &str) -> String {
    for region in ["us-gov.", "us.", "eu.", "apac.", "ap.", "global."] {
        if let Some(rest) = id.strip_prefix(region) {
            return rest.to_string();
        }
    }
    id.to_string()
}

/// Strip a trailing Bedrock version tag like `-v1`, `-v2` (after the `:0` has
/// already been removed). Returns `None` when there is no such tag.
fn strip_trailing_bedrock_version(id: &str) -> Option<String> {
    let (head, tail) = id.rsplit_once('-')?;
    let is_version_tag =
        tail.len() >= 2 && tail.starts_with('v') && tail[1..].chars().all(|c| c.is_ascii_digit());
    is_version_tag.then(|| head.to_string())
}

/// A parsed "frontier flagship" model id: its family prefix (e.g. `claude-opus`
/// or `gpt`) plus an ordered version vector parsed from the trailing numeric
/// components, used to compare releases within a family.
///
/// Only *pure* flagship ids parse successfully: ids carrying a cheaper or
/// specialized tier word (`mini`, `nano`, `haiku`, `flash`, `codex`, `pro`,
/// `chat`, ...) are rejected so a new cheap/specialized model never auto-promotes
/// over the flagship.
#[cfg(test)]
struct FrontierModel {
    family: String,
    version: Vec<u64>,
}

/// Tier/specialization words that disqualify an id from frontier auto-promotion
/// for the default (Claude/OpenAI-style) families. These mark cheaper or
/// non-default variants that must never outrank a clean flagship id purely
/// because they share a (possibly higher) version number.
///
/// NOTE: this list is used for families whose flagship id is *bare* (no tier
/// word), e.g. `claude-opus-4-8`, `gpt-5.5`. Families like Gemini, whose flagship
/// id contains a tier word (`gemini-3-pro`), use a family-specific rule instead
/// (see [`frontier_families`]).
const NON_FLAGSHIP_TIER_WORDS: &[&str] = &[
    "mini", "nano", "haiku", "flash", "lite", "small", "tiny", "instant", "codex", "pro", "chat",
    "audio", "realtime", "image", "tts", "embed", "search", "guard", "deep", "thinking",
];

/// One frontier-eligible family: the canonical id prefix to match (after
/// [`normalize_model_for_preference`]) and, optionally, a required flagship tier
/// token that must be present (e.g. Gemini's `pro`). When `flagship_token` is
/// `Some`, version parsing ignores that token and rejects any *other* trailing
/// word; when `None`, the id must be bare (Claude/OpenAI style) and is rejected
/// if it contains any [`NON_FLAGSHIP_TIER_WORDS`].
#[derive(Clone, Copy)]
struct FrontierFamily {
    prefix: &'static str,
    flagship_token: Option<&'static str>,
}

/// Family descriptors eligible for frontier auto-promotion per provider. Only the
/// strongest family per provider is listed (Claude Opus, GPT base, Gemini Pro) so
/// we never auto-promote a cheaper family/tier over the curated flagship.
fn frontier_families(provider_id: Option<&str>) -> &'static [FrontierFamily] {
    const FABLE: FrontierFamily = FrontierFamily {
        prefix: "claude-fable",
        flagship_token: None,
    };
    const CLAUDE: FrontierFamily = FrontierFamily {
        prefix: "claude-opus",
        flagship_token: None,
    };
    const GPT: FrontierFamily = FrontierFamily {
        prefix: "gpt",
        flagship_token: None,
    };
    const GEMINI_NEON: FrontierFamily = FrontierFamily {
        prefix: "gemini",
        flagship_token: Some("neon"),
    };
    const GEMINI: FrontierFamily = FrontierFamily {
        prefix: "gemini",
        flagship_token: Some("pro"),
    };
    const GROK: FrontierFamily = FrontierFamily {
        prefix: "grok",
        flagship_token: None,
    };
    const COMPOSER: FrontierFamily = FrontierFamily {
        prefix: "composer",
        flagship_token: None,
    };
    match provider_id {
        Some("claude") | Some("claude-api") => &[CLAUDE, FABLE],
        Some("openai") | Some("openai-api") | Some("azure-openai") => &[GPT],
        // Copilot/Cursor proxy both families under canonical ids.
        Some("cursor") => &[COMPOSER, CLAUDE, FABLE, GPT],
        Some("copilot") | Some("openrouter") => &[CLAUDE, FABLE, GPT],
        Some("grok-build" | "xai") => &[GROK],
        // Bedrock hosts Claude under `anthropic.claude-opus-...` (prefix stripped
        // by normalize), so the Claude family applies.
        Some("bedrock") => &[CLAUDE],
        Some("gemini" | "gemini-api") => &[GEMINI],
        Some("antigravity") => &[GEMINI_NEON, GEMINI],
        _ => &[],
    }
}

/// Parse a model version within one known frontier family. Curated defaults may
/// carry a quality-profile suffix such as `gpt-5.6-sol`; when `allow_suffix` is
/// true, the leading numeric release is still used as the promotion baseline.
/// Live promotion candidates remain strict, so cheap/specialized variants never
/// self-promote merely because they contain a higher version number.
fn parse_frontier_version_for_family(
    normalized_model: &str,
    family: FrontierFamily,
    allow_suffix: bool,
) -> Option<Vec<u64>> {
    if family.prefix == "gpt" && !allow_suffix {
        return model_routing_policy::parse_gpt_frontier_version(normalized_model);
    }
    let remainder = normalized_model
        .strip_prefix(family.prefix)?
        .strip_prefix(['-', '.'])?;

    match family.flagship_token {
        None => {
            // Bare-flagship family (Claude/OpenAI): reject any tier word, then
            // require a pure-numeric remainder after the prefix.
            if !allow_suffix
                && NON_FLAGSHIP_TIER_WORDS
                    .iter()
                    .any(|word| normalized_model.contains(word))
            {
                return None;
            }
            if !allow_suffix {
                return parse_version_components(remainder);
            }
            let mut version = Vec::new();
            for part in remainder.split(['.', '-']) {
                if part.is_empty() {
                    continue;
                }
                match part.parse::<u64>() {
                    Ok(number) => version.push(number),
                    Err(_) if !version.is_empty() => break,
                    Err(_) => return None,
                }
            }
            (!version.is_empty()).then_some(version)
        }
        Some(flagship_token) => {
            // Flagship-token family (Gemini): the id must contain the flagship
            // token and nothing else but version numbers + that token. Reject any
            // other word (e.g. `flash`, `lite`).
            if remainder.is_empty() {
                return None;
            }
            let mut version = Vec::new();
            let mut saw_flagship_token = false;
            for part in remainder.split(['.', '-']) {
                if part.is_empty() {
                    return None;
                }
                if part == flagship_token {
                    saw_flagship_token = true;
                    continue;
                }
                if allow_suffix
                    && saw_flagship_token
                    && matches!(part, "low" | "medium" | "high" | "xhigh")
                {
                    continue;
                }
                if !part.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                let number: u64 = part.parse().ok()?;
                version.push(number);
            }
            if !saw_flagship_token || version.is_empty() {
                return None;
            }
            Some(version)
        }
    }
}

use jcode_provider_core::model_routing_policy;

/// Parse a dash/dot-separated numeric version remainder (`4-8`, `5.5`) into a
/// component vector. Returns `None` if any component is non-numeric or empty.
fn parse_version_components(remainder: &str) -> Option<Vec<u64>> {
    if remainder.is_empty() {
        return None;
    }
    let mut version = Vec::new();
    for part in remainder.split(['.', '-']) {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        version.push(part.parse::<u64>().ok()?);
    }
    (!version.is_empty()).then_some(version)
}

/// Compare two version vectors component-wise (semver-like). Missing trailing
/// components are treated as 0 so `[5]` < `[5, 1]`.
fn version_cmp(a: &[u64], b: &[u64]) -> std::cmp::Ordering {
    let len = a.len().max(b.len());
    for i in 0..len {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        match av.cmp(&bv) {
            std::cmp::Ordering::Equal => continue,
            other => return other,
        }
    }
    std::cmp::Ordering::Equal
}

/// Auto-detect a new flagship among `models` that is
/// strictly newer than the curated baseline flagship for the same family, and is
/// not already the curated #1. Returns the chosen model id, or `None` when the
/// curated default is still the newest known flagship.
///
/// This is the new-release robustness layer: the day Anthropic ships
/// `claude-opus-4-9` or OpenAI ships `gpt-5.6`, the live catalog will carry it
/// and it auto-promotes to the post-login default without a code change, while
/// cheaper/specialized variants are excluded by [`parse_frontier_version_for_family`].
pub(crate) fn newest_frontier_release(
    provider_id: Option<&str>,
    models: &[&str],
) -> Option<String> {
    let families = frontier_families(provider_id);
    if families.is_empty() {
        return None;
    }

    // Only auto-promote within the strongest frontier family that is actually
    // present. This prevents a newer lower-priority Opus id from displacing an
    // available Fable default, while still allowing Opus promotion when Fable is
    // absent and GPT promotion when Sol is the active quality profile.
    let active_family = families.iter().copied().find(|family| {
        models.iter().any(|model| {
            let normalized = normalize_model_for_preference(model);
            parse_frontier_version_for_family(&normalized, *family, true).is_some()
        })
    })?;

    // Baseline: the strongest *available* curated release in the active family.
    // If the preferred profile (for example Sol 5.6) is unavailable, a clean
    // model at that release may still promote over the next available fallback
    // (for example GPT 5.5). When no curated route is available at all, fall back
    // to the shipped catalog baseline so an old unknown id cannot self-promote.
    let orders = provider_preferred_model_orders(provider_id);
    let parse = |id: &str, allow_suffix| {
        parse_frontier_version_for_family(
            &normalize_model_for_preference(id),
            active_family,
            allow_suffix,
        )
    };
    let baseline = models
        .iter()
        .filter(|model| preferred_model_rank(orders, model) != usize::MAX)
        .filter_map(|model| parse(model, true))
        .max_by(|a, b| version_cmp(a, b))
        .or_else(|| {
            orders
                .iter()
                .flat_map(|order| order.iter())
                .filter_map(|id| parse(id, true))
                .max_by(|a, b| version_cmp(a, b))
        })?;

    let mut best: Option<(&str, Vec<u64>)> = None;
    for &model in models {
        if let Some(version) = parse(model, false)
            && version_cmp(&version, &baseline).is_gt()
            && best
                .as_ref()
                .is_none_or(|(_, previous)| version_cmp(&version, previous).is_gt())
        {
            best = Some((model, version));
        }
    }
    best.map(|(model, _)| model.to_string())
}

#[cfg(test)]
mod flagship_tests {
    use super::*;

    /// Parse a model id into a [`FrontierModel`] if it is a clean flagship id for one
    /// of `families`. Returns `None` for non-matching families, ids with a
    /// non-flagship tier word, or ids without a parseable version.
    fn parse_frontier_model(model: &str, families: &[FrontierFamily]) -> Option<FrontierModel> {
        let normalized = normalize_model_for_preference(model);
        // Try matching families from longest prefix first so `claude-opus` beats a
        // hypothetical `claude`, while families sharing a prefix (e.g. Gemini Neon
        // and Gemini Pro) can each test their flagship token.
        let mut matching: Vec<&FrontierFamily> = families
            .iter()
            .filter(|fam| normalized.starts_with(fam.prefix))
            .collect();
        matching.sort_by(|a, b| b.prefix.len().cmp(&a.prefix.len()));
        for family in matching {
            if let Some(version) = parse_frontier_version_for_family(&normalized, *family, false) {
                return Some(FrontierModel {
                    family: family.prefix.to_string(),
                    version,
                });
            }
        }
        None
    }

    #[test]
    fn specialized_gpt_suffixes_are_not_new_general_release_profiles() {
        let candidates = [
            "gpt-99-code",
            "gpt-100-coder",
            "gpt-101-embedding",
            "gpt-102-moderation",
            "gpt-72.2-aurora",
            "gpt-6.3-astra",
        ];
        for provider in [
            "openai",
            "openai-api",
            "azure-openai",
            "copilot",
            "openrouter",
        ] {
            assert_eq!(
                ranked_flagship_for_provider(provider, &candidates).as_deref(),
                Some("gpt-72.2-aurora"),
                "{provider}"
            );
        }
    }

    #[test]
    fn frontier_version_parsing_and_compare() {
        let fams = &[
            FrontierFamily {
                prefix: "claude-opus",
                flagship_token: None,
            },
            FrontierFamily {
                prefix: "gpt",
                flagship_token: None,
            },
        ];
        for malformed in [
            "gpt-invalid",
            "gpt-+42",
            "gpt-18446744073709551616",
            "gpt-5-18446744073709551616",
            "claude-opus99",
            "claude-opus-+99",
            "claude-opus-99--2",
        ] {
            assert!(
                parse_frontier_model(malformed, fams).is_none(),
                "{malformed}"
            );
        }
        let opus = parse_frontier_model("claude-opus-4-8", fams).expect("opus parses");
        assert_eq!(opus.family, "claude-opus");
        assert_eq!(opus.version, vec![4, 8]);
        let gpt = parse_frontier_model("gpt-5.5", fams).expect("gpt parses");
        assert_eq!(gpt.family, "gpt");
        assert_eq!(gpt.version, vec![5, 5]);
        assert_eq!(
            parse_frontier_model("claude-opus-4-9-20260101", fams)
                .expect("dated opus parses")
                .version,
            vec![4, 9]
        );
        assert!(parse_frontier_model("claude-haiku-5", fams).is_none());
        assert!(parse_frontier_model("gpt-6-mini", fams).is_none());
        assert!(parse_frontier_model("gpt-5-codex", fams).is_none());
        assert!(parse_frontier_model("claude-sonnet-5", fams).is_none());
        assert_eq!(version_cmp(&[4, 8], &[4, 9]), std::cmp::Ordering::Less);
        assert_eq!(version_cmp(&[5], &[5, 1]), std::cmp::Ordering::Less);
        assert_eq!(version_cmp(&[6], &[5, 9]), std::cmp::Ordering::Greater);
        assert_eq!(version_cmp(&[5, 5], &[5, 5]), std::cmp::Ordering::Equal);

        // Bedrock vendor-prefixed/versioned ids normalize to the bare Claude
        // family and parse as flagship.
        let bedrock = parse_frontier_model(
            "us.anthropic.claude-opus-4-20250514-v1:0",
            &[FrontierFamily {
                prefix: "claude-opus",
                flagship_token: None,
            }],
        )
        .expect("bedrock opus parses");
        assert_eq!(bedrock.version, vec![4]);

        // Gemini flagship token: `pro` is required and `flash`/`lite` are rejected.
        let gem_fams = &[FrontierFamily {
            prefix: "gemini",
            flagship_token: Some("pro"),
        }];
        let gpro = parse_frontier_model("gemini-3-pro-preview", gem_fams).expect("gemini pro");
        assert_eq!(gpro.family, "gemini");
        assert_eq!(gpro.version, vec![3]);
        assert_eq!(
            parse_frontier_model("gemini-3.1-pro", gem_fams)
                .expect("gemini 3.1 pro")
                .version,
            vec![3, 1]
        );
        assert!(
            parse_frontier_model("gemini-3-flash", gem_fams).is_none(),
            "gemini flash is the cheap tier and must not be a frontier flagship"
        );
        assert!(
            parse_frontier_model("gemini-2.5-flash-lite", gem_fams).is_none(),
            "gemini flash-lite must be rejected"
        );
    }

    #[test]
    fn normalize_model_for_preference_strips_hosted_prefixes_and_suffixes() {
        assert_eq!(
            normalize_model_for_preference("us.anthropic.claude-opus-4-20250514-v1:0"),
            "claude-opus-4"
        );
        assert_eq!(
            normalize_model_for_preference("anthropic.claude-3-5-sonnet-20241022-v2:0"),
            "claude-3-5-sonnet"
        );
        assert_eq!(
            normalize_model_for_preference("models/gemini-3-pro-preview"),
            "gemini-3-pro"
        );
        assert_eq!(
            normalize_model_for_preference("accounts/fireworks/models/qwen3-coder"),
            "qwen3-coder"
        );
        // Non-hosted ids are unchanged apart from canonicalization.
        assert_eq!(
            normalize_model_for_preference("claude-haiku-4-5-20251001"),
            "claude-haiku-4-5"
        );
        assert_eq!(normalize_model_for_preference("gpt-5.5"), "gpt-5.5");
    }
}

#[test]
fn shared_rankings_preserve_proxy_quality_order() {
    let opus = "claude-opus-5-5";
    let haiku = "claude-haiku-5-5";
    assert!(globally_preferred_model_rank(opus) < globally_preferred_model_rank(haiku));
    assert!(
        jcode_provider_core::model_generation_rank(opus)
            < jcode_provider_core::model_generation_rank(haiku)
    );
    assert!(!jcode_provider_core::ALL_CLAUDE_MODELS.contains(&opus));
}
