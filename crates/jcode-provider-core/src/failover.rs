use serde::{Deserialize, Serialize};

const PROVIDER_FAILOVER_PROMPT_PREFIX: &str = "[jcode-provider-failover]";

/// Preflight result shared across the worker's string-only inference boundary.
pub const MISSING_PROVIDER: &str = "No model provider configured for this request. Use `/login` to connect a provider or `/model` to select a configured model.";

/// Shared permission gate for automatic account/model switches. Explicit user
/// selections do not use this gate. Eligibility must be recomputed immediately
/// before applying a switch, not trusted from an earlier offer or countdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutomaticFailoverEligibility {
    pub automatic_consent: bool,
    pub source_pool_member: bool,
    pub target_pool_approved: bool,
}

impl AutomaticFailoverEligibility {
    pub fn denial_reason(self) -> Option<&'static str> {
        if !self.automatic_consent {
            Some("countdown auto-switch is disabled")
        } else if !self.source_pool_member {
            Some("source account is not in the auto-switch group")
        } else if !self.target_pool_approved {
            Some("target account is not eligible in the auto-switch group")
        } else {
            None
        }
    }

    pub fn allowed(self) -> bool {
        self.denial_reason().is_none()
    }
}

#[cfg(test)]
mod automatic_eligibility_tests {
    use super::AutomaticFailoverEligibility;

    #[test]
    fn every_permission_is_required_and_can_be_revoked() {
        for automatic_consent in [false, true] {
            for source_pool_member in [false, true] {
                for target_pool_approved in [false, true] {
                    let gate = AutomaticFailoverEligibility {
                        automatic_consent,
                        source_pool_member,
                        target_pool_approved,
                    };
                    assert_eq!(
                        gate.allowed(),
                        automatic_consent && source_pool_member && target_pool_approved
                    );
                    assert_eq!(gate.denial_reason().is_none(), gate.allowed());
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderFailoverPrompt {
    pub from_provider: String,
    pub from_label: String,
    pub to_provider: String,
    pub to_label: String,
    /// Exact pool-approved model request. Old prompts without a route require manual consent.
    #[serde(default)]
    pub target_route: Option<String>,
    pub reason: String,
    pub estimated_input_chars: usize,
    pub estimated_input_tokens: usize,
}

impl ProviderFailoverPrompt {
    pub fn to_error_message(&self) -> String {
        let payload = serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string());
        format!(
            "{PROVIDER_FAILOVER_PROMPT_PREFIX}{payload}\n{} is unavailable; switching to {} would resend about {} input tokens (~{} chars).",
            self.from_label, self.to_label, self.estimated_input_tokens, self.estimated_input_chars,
        )
    }
}

pub fn parse_failover_prompt_message(message: &str) -> Option<ProviderFailoverPrompt> {
    let line = message.lines().next()?.trim();
    let json = line.strip_prefix(PROVIDER_FAILOVER_PROMPT_PREFIX)?;
    let prompt: ProviderFailoverPrompt = serde_json::from_str(json).ok()?;
    // Check both the entire error chain and the decoded JSON reason. A
    // provider-switch offer would resend the original input.
    (crate::recovery::turn_stop(message).is_none()
        && crate::recovery::turn_stop(&prompt.reason).is_none())
    .then_some(prompt)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailoverDecision {
    None,
    RetryNextProvider,
    /// A different enrolled login may serve this model. The rejected login
    /// is still usable for other models and must not acquire a cooldown.
    RetryAlternateAccount,
    RetryAndMarkUnavailable,
}

impl FailoverDecision {
    pub fn should_failover(self) -> bool {
        !matches!(self, Self::None)
    }

    pub fn should_mark_provider_unavailable(self) -> bool {
        matches!(self, Self::RetryAndMarkUnavailable)
    }

    pub fn should_try_another_account(self) -> bool {
        matches!(
            self,
            Self::RetryAlternateAccount | Self::RetryAndMarkUnavailable
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::RetryNextProvider => "retry-next-provider",
            Self::RetryAlternateAccount => "retry-alternate-account",
            Self::RetryAndMarkUnavailable => "retry-and-mark-unavailable",
        }
    }
}

fn contains_independent_status_code(haystack: &str, code: &str) -> bool {
    let haystack_bytes = haystack.as_bytes();
    let code_len = code.len();

    haystack.match_indices(code).any(|(start, _)| {
        let before_ok = start == 0 || !haystack_bytes[start - 1].is_ascii_digit();
        let end = start + code_len;
        let after_ok = end == haystack_bytes.len() || !haystack_bytes[end].is_ascii_digit();
        before_ok && after_ok
    })
}

/// Only explicit plan/window or balance exhaustion bypasses the TUI countdown.
/// HTTP 429, rate limits, billing errors and generic quota errors are ambiguous.
pub fn is_definitive_usage_exhaustion(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    if crate::recovery::turn_stop_lowercase(&lower).is_some() {
        return false;
    }
    definitive_usage_exhaustion(&lower)
}

fn definitive_usage_exhaustion(lower: &str) -> bool {
    [
        "usage_limit_reached",
        "usage limit reached",
        "usage limit has been reached",
        "you have reached your usage limit",
        "you have reached your weekly limit",
        "usage exhausted",
        "selected serverless account has exhausted its usage quota",
        "quota exhausted",
        "quota has been exhausted",
        "quota_exhausted",
        "individual quota reached",
        "credits have run out",
        "credit balance is too low",
        "insufficient_quota",
        "insufficient credit",
        "weekly limit reached",
        "weekly limit has been reached",
        "weekly usage limit reached",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Details explicitly present in a provider's usage-limit error. A retry hint
/// is not a window reset and must not be reported as one.
#[derive(Debug, PartialEq, Eq)]
pub struct UsageLimitDetails {
    pub window: &'static str,
    pub reset: Option<String>,
}

pub fn usage_limit_details(message: &str) -> Option<UsageLimitDetails> {
    let prompt = parse_failover_prompt_message(message);
    let message = prompt.as_ref().map_or(message, |p| p.reason.as_str());
    let lower = message.to_ascii_lowercase();
    let is_limit = is_definitive_usage_exhaustion(message)
        || contains_independent_status_code(&lower, "429")
        || [
            "rate limit",
            "rate-limit",
            "rate_limit",
            "too many requests",
            "usage limit",
            "usage_limit",
            "quota",
            "exhausted window",
        ]
        .iter()
        .any(|needle| lower.contains(needle));
    if !is_limit {
        return None;
    }
    let window = if lower.contains("monthly") {
        "monthly"
    } else if lower.contains("weekly") {
        "weekly"
    } else if lower.contains("daily") {
        "daily"
    } else if lower.contains("hourly") {
        "hourly"
    } else {
        "unknown"
    };
    let utc_timestamp = |value: &str| -> Option<String> {
        let candidate = value.get(..20)?;
        let bytes = candidate.as_bytes();
        if bytes[4] == b'-'
            && bytes[7] == b'-'
            && bytes[10] == b' '
            && bytes[13] == b':'
            && &bytes[16..] == b" UTC"
            && [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15]
                .iter()
                .all(|&i| bytes[i].is_ascii_digit())
        {
            Some(candidate.to_string())
        } else {
            None
        }
    };
    let reset = ["resets at ", "reset at "]
        .iter()
        .find_map(|marker| {
            let pos = lower.find(marker)? + marker.len();
            let rest = &message[pos..];
            if let Some(timestamp) = utc_timestamp(rest) {
                return Some(timestamp);
            }
            let value = rest
                .split_whitespace()
                .next()?
                .trim_end_matches([',', '.', ';']);
            // Copy only timestamp-like values, never the remainder of a provider error.
            (value.len() <= 40
                && value.contains('-')
                && value.chars().all(|c| {
                    c.is_ascii_digit() || matches!(c, '-' | ':' | 'T' | 't' | 'Z' | 'z' | '+' | '.')
                }))
            .then(|| value.to_string())
        })
        .or_else(|| {
            // OpenAI formats a known reset as `Resets in 30d (2026-08-21 04:31 UTC)`.
            let pos = lower.find("resets in ")?;
            let rest = &message[pos..];
            let (_, timestamp) = rest.split_once('(')?;
            utc_timestamp(timestamp)
        });
    Some(UsageLimitDetails { window, reset })
}

/// A limit that clears within this long is a throttle (per-minute or
/// concurrency), not an exhausted allowance. The provider's own retry on the
/// same account serves it and keeps the prompt cache.
pub const TRANSIENT_LIMIT_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether `message` reports an account that cannot serve for a while, so a
/// retry on the same account is wasted: an exhausted usage allowance or
/// window (weekly, daily, hourly, 5h), a reset further out than
/// [`TRANSIENT_LIMIT_MAX_WAIT`] (by `retry_after` or a stated reset time), or
/// an explicit account or credential refusal. A plain rate limit or 429 that asks for a short
/// wait is not exhausted: the same account serves it after the provider's
/// retry. Neither is a bare 403: proxies, edges and network changes return it
/// for one request while the account itself is fine.
pub fn is_exhausted_account_limit(message: &str, retry_after: Option<std::time::Duration>) -> bool {
    let lower = message.to_ascii_lowercase();
    if is_definitive_usage_exhaustion(message)
        || is_account_refusal(&lower)
        || is_credential_rejecting_403(&lower)
    {
        return true;
    }
    let Some(details) = usage_limit_details(message) else {
        return false;
    };
    retry_after.is_some_and(|wait| wait > TRANSIENT_LIMIT_MAX_WAIT)
        || details.window != "unknown"
        || details.reset.is_some()
        || ["5h", "5-hour", "5 hour", "five hour", "five-hour"]
            .iter()
            .any(|needle| lower.contains(needle))
}

fn is_auth_or_access_failure(lower: &str) -> bool {
    is_account_refusal(lower)
        || ((lower.contains("forbidden")
            || lower.contains("access denied")
            || contains_independent_status_code(lower, "403"))
            && !jcode_tool_types::recovery::model_access_check_failed_lowercase(lower))
}

/// A 403 that names the credential as the problem, unlike a bare 403.
fn is_credential_rejecting_403(lower: &str) -> bool {
    contains_independent_status_code(lower, "403")
        && (crate::transport::should_refresh_oauth(403, lower)
            || crate::fallback_pick::error_looks_like_credential_failure(lower))
}

fn is_account_refusal(lower: &str) -> bool {
    [
        "account_deactivated",
        "account_disabled",
        "account_banned",
        "account_suspended",
        "account has been deactivated",
        "account has been disabled",
        "account has been banned",
        "account has been suspended",
        "account is deactivated",
        "account is disabled",
        "account is banned",
        "account is suspended",
        "account suspended",
        "account banned",
        "account disabled",
        "organization has been disabled",
        "not accessible by integration",
        "provider not configured",
        "credentials are not configured",
        "no credentials",
        "token exchange failed",
        "refresh token was previously rejected",
        "authentication failed",
        "unauthorized",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
        || crate::transport::has_rejected_oauth_grant(lower)
        || contains_independent_status_code(lower, "401")
}

/// An auth failure can justify rotating credentials, not silently choosing a different model.
/// `target` may be a bare model ID or a route spec such as `claude-oauth@work:claude-opus-5-5`.
pub fn automatic_failover_model_allowed(reason: &str, current_model: &str, target: &str) -> bool {
    if current_model.eq_ignore_ascii_case(target)
        || target
            .split_once(':')
            .is_some_and(|(_, model)| current_model.eq_ignore_ascii_case(model))
    {
        return true;
    }
    !crate::error_looks_like_credential_failure(reason)
        && !is_auth_or_access_failure(&reason.to_ascii_lowercase())
}

pub fn classify_failover_error_message(message: &str) -> FailoverDecision {
    let lower = message.to_ascii_lowercase();
    if crate::recovery::turn_stop_lowercase(&lower).is_some() {
        return FailoverDecision::None;
    }

    let request_size_or_context = [
        "context length",
        "context_length",
        "context window",
        "maximum context",
        "prompt is too long",
        "input is too long",
        "too many tokens",
        "max tokens",
        "token limit",
        "token_limit",
        "413 payload too large",
        "413 request entity too large",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
        || contains_independent_status_code(&lower, "413");
    if request_size_or_context {
        return FailoverDecision::RetryNextProvider;
    }

    let rate_or_quota = definitive_usage_exhaustion(&lower)
        || [
            "rate limit",
            "rate-limited",
            "too many requests",
            "quota",
            "credit balance",
            "credits have run out",
            "insufficient credit",
            "billing",
            "payment required",
            "usage tier",
            // Plan/usage-window exhaustion, e.g. OpenAI OAuth `usage_limit_reached`.
            "usage_limit",
            "usage limit",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
        || contains_independent_status_code(&lower, "429")
        || contains_independent_status_code(&lower, "402");
    if rate_or_quota {
        return FailoverDecision::RetryAndMarkUnavailable;
    }

    let forbidden = (lower.contains("forbidden")
        || contains_independent_status_code(&lower, "403"))
        && !jcode_tool_types::recovery::model_access_check_failed_lowercase(&lower);

    let provider_unavailable = [
        "provider unavailable",
        "provider not available",
        "provider is unavailable",
        "provider currently unavailable",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if provider_unavailable || is_account_refusal(&lower) || is_credential_rejecting_403(&lower) {
        return FailoverDecision::RetryAndMarkUnavailable;
    }

    if forbidden
        && !crate::transport::should_refresh_oauth(403, &lower)
        && !crate::fallback_pick::error_looks_like_credential_failure(&lower)
        && [
            "does not have access to this model",
            "does not have access to model",
            "do not have access to this model",
            "do not have access to model",
            "model access denied",
            "access denied for model",
            "model_not_in_account",
            "model_not_in_accessible_catalog",
            "model_not_found",
            "model_access_denied",
            "not supported when using codex with a chatgpt account",
        ]
        .iter()
        .any(|phrase| lower.contains(phrase))
    {
        return FailoverDecision::RetryAlternateAccount;
    }
    if forbidden || lower.contains("access denied") {
        return FailoverDecision::RetryAndMarkUnavailable;
    }

    FailoverDecision::None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_recovery_requires_confirmation_only_for_a_different_model() {
        let model = "claude-opus-5-5";
        for reason in [
            "Claude OAuth refresh token was previously rejected by Anthropic",
            "Claude token refresh failed: 503 Service Unavailable",
            "HTTP 401",
        ] {
            assert!(automatic_failover_model_allowed(
                reason,
                model,
                "claude-oauth@backup:claude-opus-5-5"
            ));
            assert!(!automatic_failover_model_allowed(
                reason,
                model,
                "claude-sonnet-4-6"
            ));
            assert!(!automatic_failover_model_allowed(
                reason,
                model,
                "openai-oauth@backup:gpt-6.1-sol"
            ));
        }
        assert!(automatic_failover_model_allowed(
            "HTTP 429: usage_limit_reached",
            model,
            "openai-oauth@backup:gpt-6.1-sol"
        ));
    }

    #[test]
    fn usage_limit_details_do_not_confuse_retry_hint_with_reset() {
        let details = usage_limit_details(
            "HTTP 429 weekly rate limit, resets at 2026-11-17T10:00:00Z. retry after 60 seconds",
        )
        .unwrap();
        assert_eq!(details.window, "weekly");
        assert_eq!(details.reset.as_deref(), Some("2026-11-17T10:00:00Z"));
        assert_eq!(
            usage_limit_details("429 too many requests, retry after 60 seconds")
                .unwrap()
                .reset,
            None
        );
        assert_eq!(usage_limit_details("Rate limited: The usage limit has been reached. Plan: team. Resets in 30d 4h 29m (2026-08-21 04:31 UTC).").unwrap().reset.as_deref(), Some("2026-08-21 04:31 UTC"));
        assert!(usage_limit_details("401 invalid token id 14290").is_none());
        assert!(usage_limit_details("insufficient_quota").is_some());
    }

    #[test]
    fn temporary_model_access_check_does_not_rotate_or_cool_down_the_account() {
        for message in [
            r#"OpenAI API error 403 Forbidden: {"error":{"message":"Unable to verify model access right now. Please retry."}}"#,
            "turn failed: HTTP 403: Could not verify model access. Try again later.",
        ] {
            assert_eq!(
                classify_failover_error_message(message),
                FailoverDecision::None
            );
        }
        for message in [
            "403 Forbidden: unable to verify credentials, please retry",
            "401 Unauthorized: could not verify model access",
            "403 Forbidden: account suspended, unable to verify model access",
            "429 Too Many Requests: unable to verify model access",
        ] {
            assert_eq!(
                classify_failover_error_message(message),
                FailoverDecision::RetryAndMarkUnavailable
            );
        }
    }

    #[test]
    fn a_bare_403_rotates_but_is_not_a_definitive_account_refusal() {
        for message in [
            r#"HTTP 403 Forbidden: {"error":{"type":"permission_error","message":"Access Forbidden"}}"#,
            "403 Forbidden",
            "Access denied",
        ] {
            assert!(!is_exhausted_account_limit(message, None), "{message}");
            assert_eq!(
                classify_failover_error_message(message),
                FailoverDecision::RetryAndMarkUnavailable,
                "{message}"
            );
            assert!(!automatic_failover_model_allowed(
                message,
                "claude-opus-5-5",
                "claude-sonnet-4-6"
            ));
        }
        for message in [
            "403 Forbidden: Your account has been disabled",
            "403 Forbidden: account suspended",
            "Your organization has been disabled",
            "Claude OAuth refresh token was previously rejected by Anthropic",
            "HTTP 401 Unauthorized",
            "403 Forbidden: Your credit balance is too low to access the Anthropic API",
            "403 Forbidden: authentication_error: invalid x-api-key",
            "403 Forbidden: invalid_token",
        ] {
            assert!(is_exhausted_account_limit(message, None), "{message}");
        }
    }

    #[test]
    fn denied_model_can_rotate_but_cannot_cool_the_login() {
        for detail in [
            "Your account does not have access to this model",
            "Your account does not have access to model gpt-future-2077",
            "model access denied",
            r#"{"error":{"code":"model_not_found"}}"#,
        ] {
            let message = format!("OpenAI API error 403 Forbidden: {detail}");
            let decision = classify_failover_error_message(&message);
            assert!(decision.should_try_another_account(), "{detail}");
            assert!(!decision.should_mark_provider_unavailable(), "{detail}");
            for cause in [
                "account suspended",
                "invalid_token",
                "401 unauthorized",
                "quota exhausted",
            ] {
                assert!(
                    classify_failover_error_message(&format!("{message}: {cause}"))
                        .should_mark_provider_unavailable()
                );
            }
            assert!(
                !classify_failover_error_message(&format!("hosted turn not replayable: {message}"))
                    .should_failover()
            );
        }
        assert!(
            !classify_failover_error_message("413 context length exceeded")
                .should_try_another_account()
        );
        assert!(
            classify_failover_error_message("403 Forbidden: account disabled for model requests")
                .should_mark_provider_unavailable()
        );
    }

    #[test]
    fn disabled_accounts_trigger_rotation_without_http_status() {
        for message in [
            "account_deactivated: contact support",
            "Your account has been banned",
            "Your account is suspended",
            "account_disabled",
            "account_suspended",
            "account banned",
            "Your organization has been disabled",
        ] {
            assert_eq!(
                classify_failover_error_message(message),
                FailoverDecision::RetryAndMarkUnavailable,
                "{message}"
            );
        }
        for message in [
            "content blocked by safety policy",
            "tool execution disabled",
        ] {
            assert_eq!(
                classify_failover_error_message(message),
                FailoverDecision::None
            );
        }
    }

    #[test]
    fn definitive_exhaustion_excludes_ambiguous_rate_limits() {
        for message in [
            "hosted turn not replayable: selected serverless account has exhausted its usage quota",
            "hosted turn outcome unknown: selected serverless account has exhausted its usage quota",
            "429 rate_limit_error: This request would exceed your account's rate limit. Please try again later.",
            "429 Too Many Requests",
            "quota exceeded",
            "billing error",
            "usage tier limit",
            "rate limit exceeded; retry in 60 seconds",
        ] {
            assert!(!is_definitive_usage_exhaustion(message), "{message}");
        }
        for message in [
            "turn failed (429 Too Many Requests): turn execution or persistence failed: selected serverless account has exhausted its usage quota (retry_after_secs=60)",
            "usage_limit_reached: The usage limit has been reached",
            "You have reached your usage limit",
            "You have reached your weekly limit",
            "OAuth usage exhausted",
            "429 quota exhausted",
            "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2h16m14s.",
            "\"reason\": \"QUOTA_EXHAUSTED\"",
            "credits have run out",
            "insufficient_quota",
            "Your credit balance is too low",
        ] {
            assert!(is_definitive_usage_exhaustion(message), "{message}");
        }
    }

    #[test]
    fn failover_prompt_roundtrips_from_error_message() {
        let prompt = ProviderFailoverPrompt {
            from_provider: "claude".to_string(),
            from_label: "Anthropic".to_string(),
            to_provider: "openai".to_string(),
            to_label: "OpenAI".to_string(),
            target_route: Some("openai-oauth@work:gpt-5.4".into()),
            reason: "rate limit".to_string(),
            estimated_input_chars: 1200,
            estimated_input_tokens: 300,
        };

        let parsed = parse_failover_prompt_message(&prompt.to_error_message()).expect("prompt");
        assert_eq!(parsed, prompt);
    }

    #[test]
    fn legacy_prompt_without_target_route_requires_manual_selection() {
        let wire = r#"[jcode-provider-failover]{"from_provider":"claude","from_label":"Anthropic","to_provider":"openai","to_label":"OpenAI","reason":"rate limit","estimated_input_chars":1200,"estimated_input_tokens":300}"#;
        let prompt = parse_failover_prompt_message(wire).expect("legacy prompt");
        assert_eq!(prompt.target_route, None);
    }

    #[test]
    fn classifier_marks_rate_limits_unavailable() {
        assert_eq!(
            classify_failover_error_message("429 Too Many Requests"),
            FailoverDecision::RetryAndMarkUnavailable
        );
    }

    #[test]
    fn classifier_marks_usage_limit_unavailable() {
        assert_eq!(
            classify_failover_error_message(
                "usage_limit_reached: The usage limit has been reached"
            ),
            FailoverDecision::RetryAndMarkUnavailable
        );
    }

    #[test]
    fn classifier_marks_cached_refresh_rejection_unavailable() {
        for message in [
            "Claude OAuth refresh token was previously rejected by Anthropic and cannot be refreshed. Run `jcode login --provider claude` to mint a fresh token.",
            "claude refresh token was previously rejected by the provider and cannot be refreshed. Run `jcode login`.",
            "Failed to load credentials: REFRESH TOKEN WAS PREVIOUSLY REJECTED by the provider",
            "OpenAI token refresh failed: refresh_token_reused",
        ] {
            assert_eq!(
                classify_failover_error_message(message),
                FailoverDecision::RetryAndMarkUnavailable,
                "cached permanent refresh rejection must permit account failover: {message}",
            );
        }
        // Generic refresh failures are not evidence of invalid credentials.
        for message in [
            "Claude token refresh failed: 503 Service Unavailable",
            "Claude token refresh failed: connection reset by peer",
            "Claude token refresh failed: request timed out",
        ] {
            assert_eq!(
                classify_failover_error_message(message),
                FailoverDecision::None,
                "transient refresh failure must not poison an account: {message}",
            );
        }
    }

    #[test]
    fn classifier_retries_context_errors_without_marking_unavailable() {
        assert_eq!(
            classify_failover_error_message("context length exceeded"),
            FailoverDecision::RetryNextProvider
        );
    }

    #[test]
    fn classifier_ignores_embedded_status_digits() {
        assert_eq!(
            classify_failover_error_message("model version 4130 failed"),
            FailoverDecision::None
        );
    }
}

#[cfg(test)]
mod exhausted_limit_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn throttles_that_clear_shortly_are_not_exhausted() {
        for message in [
            "429 Too Many Requests: rate limit exceeded",
            "Too many requests, please slow down",
            "429: concurrency limit reached, retry after 5 seconds",
        ] {
            assert!(
                !is_exhausted_account_limit(message, Some(Duration::from_secs(5))),
                "{message}"
            );
            assert!(!is_exhausted_account_limit(message, None), "{message}");
        }
    }

    #[test]
    fn spent_allowances_and_far_resets_are_exhausted() {
        for message in [
            "HTTP 429: usage_limit_reached",
            "Weekly rate limit exceeded",
            "429: 5h window spent, try later",
            "Rate limit: resets at 2099-01-01T00:00:00Z",
            "insufficient_quota: you exceeded your current quota",
            "HTTP 401 invalid token",
        ] {
            assert!(is_exhausted_account_limit(message, None), "{message}");
        }
        assert!(is_exhausted_account_limit(
            "429 too many requests",
            Some(Duration::from_secs(3_600))
        ));
        assert!(!is_exhausted_account_limit(
            "429 too many requests",
            Some(TRANSIENT_LIMIT_MAX_WAIT)
        ));
    }
}
