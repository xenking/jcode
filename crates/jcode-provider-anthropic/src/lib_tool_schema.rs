use super::*;
use jcode_schema_dialect::keyword::{KeywordRole, keyword_role};

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

fn invalid_property_key(schema: &Value) -> Option<&str> {
    match schema {
        Value::Object(keywords) => keywords
            .iter()
            .find_map(|(keyword, value)| match keyword_role(keyword) {
                KeywordRole::SubschemaMap => {
                    let children = value.as_object()?;
                    if keyword == "properties"
                        && let Some(key) = children.keys().find(|key| {
                            !(1..=64).contains(&key.len())
                                || !key.bytes().all(|byte| is_name_byte(byte) || byte == b'.')
                        })
                    {
                        return Some(key.as_str());
                    }
                    children.values().find_map(invalid_property_key)
                }
                KeywordRole::Subschema | KeywordRole::SubschemaArray => invalid_property_key(value),
                KeywordRole::Data => None,
            }),
        Value::Array(children) => children.iter().find_map(invalid_property_key),
        _ => None,
    }
}

/// Normalize a tool schema for Anthropic's `input_schema`.
///
/// Anthropic accepts JSON Schema combinators inside object properties but
/// rejects `oneOf`/`anyOf`/`allOf` at the top level, and requires an object
/// schema with a `properties` map. The subset and the rewrites live in
/// `jcode-schema-dialect` so every provider shares one implementation and one
/// set of regression tests.
///
/// Widening a top-level combiner loses the per-branch constraint, which is
/// intended: runtime tool deserialization remains the authority on which
/// combination is actually valid.
pub(super) fn anthropic_input_schema(schema: &Value) -> Value {
    jcode_schema_dialect::normalize(schema, &jcode_schema_dialect::registry::ANTHROPIC)
}

/// Convert tool definitions to Anthropic API format.
///
/// OAuth renames a few tools to their Claude Code names (`bash` -> `Bash`).
/// Incompatible definitions are omitted from the wire catalog only. The MCP
/// registry still exposes their original names and schemas via `mcp`.
pub fn format_tools(tools: &[ToolDefinition], is_oauth: bool, cache_ttl_1h: bool) -> Vec<ApiTool> {
    let out = tools
        .iter()
        .filter_map(|tool| {
            let name = if is_oauth {
                map_tool_name_for_oauth(&tool.name)
            } else {
                tool.name.clone()
            };
            if !(1..=128).contains(&name.len()) || !name.bytes().all(is_name_byte) {
                jcode_logging::warn(&format!("[anthropic] Skipping invalid API tool name {name:?}"));
                return None;
            }
            let input_schema = anthropic_input_schema(&tool.input_schema);
            if let Some(key) = invalid_property_key(&input_schema) {
                jcode_logging::warn(&format!(
                    "[anthropic] Skipping direct API definition for {name:?}: unsupported property key {key:?}"
                ));
                return None;
            }
            Some(ApiTool {
                name,
                description: tool.description.clone(),
                input_schema,
                cache_control: None,
                defer_loading: tool.defer_loading,
            })
        })
        .collect();
    finish_tool_list(out, cache_ttl_1h)
}

/// Order eager tools before deferred ones and put the prompt-cache breakpoint
/// on the last eager tool.
///
/// Deferred tools stay out of the cached system-prompt prefix, so they must
/// neither carry `cache_control` (the API rejects that with a 400) nor sit
/// between cached tools, where adding or removing one would shift the prefix.
/// The API also requires at least one non-deferred tool, so a list of only
/// deferred tools is sent eagerly instead.
pub(super) fn finish_tool_list(tools: Vec<ApiTool>, cache_ttl_1h: bool) -> Vec<ApiTool> {
    let (mut out, mut deferred): (Vec<ApiTool>, Vec<ApiTool>) =
        tools.into_iter().partition(|tool| !tool.defer_loading);
    if out.is_empty() {
        for tool in &mut deferred {
            tool.defer_loading = false;
        }
        std::mem::swap(&mut out, &mut deferred);
    }
    if let Some(last) = out.last_mut() {
        last.cache_control = Some(CacheControlParam::ephemeral(cache_ttl_1h));
    }
    out.extend(deferred);
    out
}
