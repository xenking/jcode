use super::Value;

/// Whether a tool call opted in to receiving an oversized (truncated) result.
///
/// Read straight off the raw input rather than each tool's typed args, so every
/// tool honors the flag without having to declare it. Tools deserialize their
/// own args with `#[serde(default)]` fields and ignore unknown keys, so an extra
/// key here is inert for the tool itself.
///
/// Only a real JSON `true` counts. A string `"true"` is also accepted because
/// models routinely stringify booleans, but anything else (including `1`) is
/// treated as absent: accidentally spending the remaining context window should
/// take an unambiguous yes.
pub(super) fn accepts_large_output(input: &Value) -> bool {
    // The key is not in any schema (that would cost tokens on every request);
    // the refusal message names it.
    match input.get(jcode_tool_core::ACCEPT_LARGE_OUTPUT_KEY) {
        Some(Value::Bool(accepted)) => *accepted,
        Some(Value::String(raw)) => raw.trim().eq_ignore_ascii_case("true"),
        _ => false,
    }
}
