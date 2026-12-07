use anyhow::{Context, Result};

/// User-Agent for Claude subscription (OAuth) requests.
///
/// This identifies Jcode honestly. It used to mimic the official Claude Code
/// CLI (`claude-cli/x.y.z (external, sdk-cli)`) along with `x-app: cli`,
/// `X-Stainless-*`, `X-Claude-Code-Session-Id` and
/// `anthropic-dangerous-direct-browser-access`. Live probes on 2026-11-05
/// showed none of those are needed: Opus and Sonnet accept OAuth requests with
/// a plain Jcode User-Agent, bill them to the same subscription bucket
/// (identical `anthropic-ratelimit-unified-*` headers), and cache prompts
/// normally. The only required piece is the billing attribution system block,
/// see `jcode_provider_anthropic::OAUTH_BILLING_HEADER` and
/// docs/ANTHROPIC_OAUTH_IDENTITY_PROBE_2026_11_05.md.
///
/// The name is kept so existing call sites don't churn.
pub const CLAUDE_CLI_USER_AGENT: &str = concat!("jcode/", env!("CARGO_PKG_VERSION"));

/// Claude Code release whose identity the account endpoints (`/api/oauth/usage`,
/// `/profile` and saved resets) are called with: the release the reference
/// CLI presents. The usage endpoint evaluates saved resets per caller and hides them from a
/// caller that is not Claude Code (`ineligible_reason: "surface"` /
/// `"cli_version"`). Inference requests keep the honest [`CLAUDE_CLI_USER_AGENT`].
/// Raise it with the reference CLI; `JCODE_CLAUDE_CODE_VERSION` overrides it at runtime.
const USAGE_ENDPOINT_CLAUDE_CODE_VERSION: &str = "2.1.326";

/// `User-Agent` for the account usage, profile and saved-reset endpoints.
pub fn usage_endpoint_user_agent() -> String {
    let version = match jcode_env::var("JCODE_CLAUDE_CODE_VERSION") {
        Ok(value) if !value.trim().is_empty() => value.trim().to_owned(),
        _ => USAGE_ENDPOINT_CLAUDE_CODE_VERSION.to_owned(),
    };
    format!("claude-cli/{version} (external, cli)")
}

/// The request identity of the reference CLI on Claude's account endpoints:
/// accept, content type, the oauth beta, the Claude Code user agent and the
/// bearer token, and nothing else.
pub fn apply_claude_account_headers(
    req: reqwest::RequestBuilder,
    access_token: &str,
) -> reqwest::RequestBuilder {
    req.header("Accept", "application/json, text/plain, */*")
        .header("Content-Type", "application/json")
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("User-Agent", usage_endpoint_user_agent())
        .bearer_auth(access_token)
}

pub fn load_anthropic_api_key() -> Result<String> {
    if jcode_env::var("JCODE_ANTHROPIC_AUTH")
        .ok()
        .is_some_and(|value| value.eq_ignore_ascii_case("none"))
    {
        return Ok(String::new());
    }
    if let Ok(env_name) = jcode_env::var("JCODE_ANTHROPIC_API_KEY_NAME") {
        let env_name = env_name.trim();
        if !env_name.is_empty() {
            if let Ok(value) = jcode_env::var(env_name)
                && !value.trim().is_empty()
            {
                return Ok(value);
            }
            if let Ok(env_file) = jcode_env::var("JCODE_ANTHROPIC_ENV_FILE")
                && let Some(value) = crate::provider_catalog::load_env_value_from_config_file(
                    env_name,
                    env_file.trim(),
                )
                && !value.trim().is_empty()
            {
                return Ok(value);
            }
            anyhow::bail!(
                "Anthropic-compatible profile credential '{}' is not configured",
                env_name
            );
        }
    }
    if let Ok(value) = jcode_env::var("ANTHROPIC_AUTH_TOKEN")
        && !value.trim().is_empty()
    {
        return Ok(value);
    }
    let key = crate::provider_catalog::load_api_key_from_env_or_config(
        "ANTHROPIC_API_KEY",
        "anthropic.env",
    )
    .context("No Anthropic API key found")?;
    if jcode_env::var("JCODE_LOG_SERVICE_TIER").is_ok() {
        let prefix: String = key.chars().take(14).collect();
        eprintln!(
            "[anthropic] resolved API key prefix={prefix}... (len={})",
            key.len()
        );
    }
    Ok(key)
}

pub fn has_anthropic_api_key() -> bool {
    load_anthropic_api_key().is_ok()
}
