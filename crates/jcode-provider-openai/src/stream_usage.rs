use jcode_message_types::StreamEvent;
use serde_json::Value;

fn extract_input_token_detail(usage: &Value, field: &str) -> Option<u64> {
    // Fall back per field: an empty/null Responses detail object should not
    // hide a value reported under the compatibility prompt_tokens_details key.
    ["input_tokens_details", "prompt_tokens_details"]
        .iter()
        .find_map(|key| usage.get(key)?.get(field)?.as_u64())
}

pub fn extract_long_cache_writes(response: &Value) -> Option<u64> {
    response
        .pointer("/usage/input_tokens_details/cache_write_tokens_details/ttl_12h_tokens")
        .and_then(Value::as_u64)
}

/// Extract provider counters without converting inclusive OpenAI input totals.
pub fn extract_usage_from_response(response: &Value) -> Option<StreamEvent> {
    let usage = response.get("usage")?;
    let input_tokens = usage.get("input_tokens").and_then(|v| v.as_u64());
    let output_tokens = usage.get("output_tokens").and_then(|v| v.as_u64());
    // OpenAI input_tokens is the total, including both cache-read and
    // cache-write subsets. Do not add these details to it or infer writes from
    // an uncached remainder: missing details mean unknown, not zero.
    let cache_read_input_tokens = extract_input_token_detail(usage, "cached_tokens");
    let cache_creation_input_tokens = extract_input_token_detail(usage, "cache_write_tokens")
        .or_else(|| {
            let writes = usage.pointer("/input_tokens_details/cache_write_tokens_details")?;
            Some(
                writes
                    .get("ttl_30m_tokens")?
                    .as_u64()?
                    .saturating_add(writes.get("ttl_12h_tokens")?.as_u64()?),
            )
        });
    if input_tokens.is_some()
        || output_tokens.is_some()
        || cache_read_input_tokens.is_some()
        || cache_creation_input_tokens.is_some()
    {
        Some(StreamEvent::TokenUsage {
            input_tokens,
            output_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
        })
    } else {
        None
    }
}

// Keep this explicitly allowlisted. Never log the response body: it can contain
// user text, tool arguments, encrypted reasoning, and provider-private fields.
pub(super) fn cache_response_evidence(response: &Value) -> Value {
    let identifier = |field: &str| {
        response.get(field).and_then(Value::as_str).filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-._/".contains(&c))
        })
    };
    let usage = response.get("usage");
    let diagnostic = response.get("prompt_cache_diagnostics");
    let allowed_diagnostic = |field: &str, allowed: &[&str]| {
        diagnostic
            .and_then(|value| value.get(field))
            .and_then(Value::as_str)
            .filter(|value| allowed.contains(value))
            .map(str::to_owned)
    };
    serde_json::json!({
        "response_id_hash": response.get("id").and_then(Value::as_str)
            .map(|id| jcode_provider_core::fingerprint::stable_hash_json(&Value::String(id.to_owned()))),
        "model": identifier("model"),
        "service_tier": identifier("service_tier"),
        "input_tokens": usage.and_then(|value| value.get("input_tokens")).and_then(Value::as_u64),
        "cached_tokens": usage.and_then(|value| extract_input_token_detail(value, "cached_tokens")),
        "cache_write_tokens": usage.and_then(|value| extract_input_token_detail(value, "cache_write_tokens")),
        "diagnostic_type": allowed_diagnostic("type", &["cache_hit", "cache_miss", "comparison_response_not_found", "unavailable"]),
        "diagnostic_reason": allowed_diagnostic("reason", &[
            "model_changed", "prompt_cache_key_changed", "service_tier_changed", "tools_changed",
            "text_format_changed", "reasoning_effort_changed", "verbosity_changed", "context_compacted", "input_changed",
        ]),
        "comparison_reusable_tokens": diagnostic.and_then(|value| value.get("comparison_reusable_tokens")).and_then(Value::as_u64),
        "cache_missed_tokens": diagnostic.and_then(|value| value.get("cache_missed_tokens")).and_then(Value::as_u64),
    })
}
