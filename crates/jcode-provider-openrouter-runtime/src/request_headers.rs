//! Per-host request headers for OpenAI-compatible coding endpoints (Kimi
//! coding agents, OpenCode Go/Zen session ids).

pub(crate) const KIMI_CODING_USER_AGENT: &str = "claude-cli/1.0.0";
pub(crate) const KIMI_CODING_X_APP: &str = "cli";

pub(crate) fn is_kimi_coding_api_base(api_base: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(api_base) else {
        return false;
    };
    matches!(url.host_str(), Some("api.kimi.com"))
        && url.path().trim_end_matches('/').starts_with("/coding")
}

pub(crate) fn is_coding_agent_api_base(api_base: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(api_base) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let path = url.path().trim_end_matches('/');
    is_kimi_coding_api_base(api_base)
        || host == "coding.dashscope.aliyuncs.com"
        || host == "coding-intl.dashscope.aliyuncs.com"
        || (host == "api.z.ai" && path.starts_with("/api/coding/paas"))
}

pub(crate) fn is_kimi_model_name(model: &str) -> bool {
    model.to_ascii_lowercase().contains("kimi")
}

pub(crate) fn should_send_kimi_coding_agent_headers(api_base: &str, model: Option<&str>) -> bool {
    is_coding_agent_api_base(api_base) || model.map(is_kimi_model_name).unwrap_or(false)
}

pub(crate) fn apply_kimi_coding_agent_headers(
    req: reqwest::RequestBuilder,
    api_base: &str,
    model: Option<&str>,
) -> reqwest::RequestBuilder {
    if should_send_kimi_coding_agent_headers(api_base, model) {
        req.header("User-Agent", KIMI_CODING_USER_AGENT)
            .header("x-app", KIMI_CODING_X_APP)
    } else {
        req
    }
}

/// Hosts that require the `x-opencode-session` header (issue #1167).
pub(crate) fn is_opencode_api_base(api_base: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(api_base) else {
        return false;
    };
    matches!(
        url.host_str(),
        Some(host) if host == "opencode.ai" || host.ends_with(".opencode.ai")
    )
}

pub(crate) fn new_conversation_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// OpenCode Go/Zen require a stable per-conversation `x-opencode-session`
/// header on inference requests (rejected from 2026-09-05 without it).
pub(crate) fn apply_opencode_session_header(
    req: reqwest::RequestBuilder,
    api_base: &str,
    conversation_id: &str,
) -> reqwest::RequestBuilder {
    if is_opencode_api_base(api_base) {
        req.header(OPENCODE_SESSION_HEADER, conversation_id)
    } else {
        req
    }
}

pub(crate) const OPENCODE_SESSION_HEADER: &str = "x-opencode-session";

/// Hugging Face's router keeps a conversation on the upstream that holds its
/// prompt cache only when it carries a stable UUID in this header.
pub(crate) const HF_SESSION_HEADER: &str = "X-HF-Session-Id";
/// OpenRouter's sticky routing key, honored from the first successful request.
pub(crate) const OPENROUTER_SESSION_HEADER: &str = "x-session-id";

fn session_affinity_header(api_base: &str) -> Option<&'static str> {
    let Ok(url) = reqwest::Url::parse(api_base) else {
        return None;
    };
    match url.host_str()? {
        "router.huggingface.co" => Some(HF_SESSION_HEADER),
        "openrouter.ai" => Some(OPENROUTER_SESSION_HEADER),
        host if host.ends_with(".openrouter.ai") => Some(OPENROUTER_SESSION_HEADER),
        _ => None,
    }
}

/// Routers spread one model over many hosts and replicas, each with its own
/// prompt cache. Without a conversation key, consecutive turns land on hosts
/// that saw an older prefix and read back only part of it.
pub(crate) fn apply_session_affinity_header(
    req: reqwest::RequestBuilder,
    api_base: &str,
    conversation_id: &str,
) -> reqwest::RequestBuilder {
    match session_affinity_header(api_base) {
        Some(header) => req.header(header, conversation_id),
        None => req,
    }
}

#[cfg(test)]
mod session_affinity_tests {
    use super::*;

    #[test]
    fn routers_with_per_host_caches_get_a_conversation_key() {
        for (api_base, header) in [
            ("https://router.huggingface.co/v1", Some(HF_SESSION_HEADER)),
            (
                "https://openrouter.ai/api/v1",
                Some(OPENROUTER_SESSION_HEADER),
            ),
            (
                "https://eu.openrouter.ai/api/v1",
                Some(OPENROUTER_SESSION_HEADER),
            ),
            ("https://api.deepseek.com/v1", None),
            ("https://opencode.ai/zen/go/v1", None),
            ("not a url", None),
        ] {
            assert_eq!(session_affinity_header(api_base), header, "{api_base}");
        }
        let conversation_id = new_conversation_id();
        let request = apply_session_affinity_header(
            reqwest::Client::new().post("https://router.huggingface.co/v1/chat/completions"),
            "https://router.huggingface.co/v1",
            &conversation_id,
        )
        .build()
        .unwrap();
        assert_eq!(
            request.headers()[HF_SESSION_HEADER].to_str().unwrap(),
            conversation_id
        );
        assert!(uuid::Uuid::parse_str(&conversation_id).is_ok());
    }
}
