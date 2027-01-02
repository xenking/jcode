/// Whether a provider error is a deterministic rejection of an inline image
/// (a 400 `invalid_request_error` naming an image block: unsupported
/// `media_type`, undecodable data, dimension or animation limits). The same
/// history would be rejected on every retry, so the agent strips images and
/// retries once instead of leaving the session permanently broken (#1712).
pub fn is_image_rejection_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    if is_request_payload_too_large_error(&lower) {
        return false;
    }
    let names_image_block = lower.contains(".image.source")
        || lower.contains(".image.")
        || lower.contains("image.source")
        || lower.contains("could not process image")
        || lower.contains("invalid image")
        || lower.contains("does not represent a valid image")
        || lower.contains("unsupported image")
        || lower.contains("image_parse_error")
        || lower.contains("invalid_image");
    let is_client_rejection = lower.contains("invalid_request_error")
        || lower.contains("invalid_image")
        || lower.contains("image_parse_error")
        || contains_independent_status_code(&lower, "400");
    names_image_block && is_client_rejection
}

fn has_explicit_context_marker(lower: &str) -> bool {
    lower.contains("context length")
        || lower.contains("context_length_exceeded")
        || lower.contains("prompt_too_large")
        || lower.contains("context is too large")
        || lower.contains("context window")
        || lower.contains("maximum context")
        || lower.contains("max context")
        || lower.contains("prompt is too long")
        || lower.contains("input is too long")
}

fn has_rate_limit_marker(lower: &str) -> bool {
    [
        "rate limit",
        "rate_limit",
        "too many requests",
        "tokens per min",
        "tokens/min",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
        || has_http_status(lower, "429")
}

// Match a leading status or the HTTP/API error wrappers used by providers,
// not incidental numbers such as "token limit exceeded by 413 tokens".
fn has_http_status(lower: &str, code: &str) -> bool {
    lower.match_indices(code).any(|(i, _)| {
        let prefix = lower[..i].trim_end();
        let suffix = &lower[i + code.len()..];
        (prefix.is_empty()
            || ["http", "api error", "api error (", "status", "status:"]
                .iter()
                .any(|p| prefix.ends_with(p)))
            && !suffix.starts_with(|c: char| c.is_ascii_alphanumeric())
    })
}

/// Whether token compaction is appropriate, rather than shrinking the serialized
/// body or waiting for a provider rate limit to reset.
pub fn is_context_limit_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    if has_rate_limit_marker(&lower) {
        return false;
    }
    if has_explicit_context_marker(&lower) {
        return true;
    }
    if has_payload_size_marker(&lower) {
        return false;
    }
    lower.contains("token limit")
        || lower.contains("too many tokens")
        || lower.contains("length limit")
        || lower.contains("maximum tokens")
        || (lower.contains("exceeded") && lower.contains("tokens"))
}

/// Whether a provider error indicates the *serialized request body* was too
/// large (HTTP 413), as distinct from exceeding the model's token context
/// window. Anthropic surfaces this as `request_too_large` / "Request exceeds the
/// maximum size" / "413 Payload Too Large"; OpenAI and gateways use similar
/// wording. This failure mode is dominated by inline base64 images, which the
/// token-budget accounting deliberately undercounts, so it needs a dedicated
/// byte-size recovery rather than ordinary context compaction.
pub fn is_request_payload_too_large_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    !has_explicit_context_marker(&lower)
        && !has_rate_limit_marker(&lower)
        && has_payload_size_marker(&lower)
}

fn has_payload_size_marker(lower: &str) -> bool {
    lower.contains("request_too_large")
        || lower.contains("request too large")
        || lower.contains("payload too large")
        || lower.contains("request entity too large")
        || lower.contains("request exceeds the maximum size")
        || lower.contains("exceeds the maximum size")
        || has_http_status(lower, "413")
        // Preserve status-only upstream errors without treating a count of 413
        // tokens as the HTTP status in an otherwise ordinary token-limit error.
        || (contains_independent_status_code(lower, "413") && !lower.contains("tokens"))
}

/// Whether `haystack` contains `code` as a standalone status code rather than as
/// a fragment of a longer number (so "413" matches but "4130"/"version 4131"
/// does not). Mirrors the failover classifier's guard.
fn contains_independent_status_code(haystack: &str, code: &str) -> bool {
    let bytes = haystack.as_bytes();
    haystack.match_indices(code).any(|(start, _)| {
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_digit();
        let end = start + code.len();
        let after_ok = end == bytes.len() || !bytes[end].is_ascii_digit();
        before_ok && after_ok
    })
}
