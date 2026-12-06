use super::raw_exec;
use jcode_message_types::ToolDefinition;
use jcode_provider_core::openai_schema::{
    openai_compatible_schema, schema_supports_strict, strict_normalize_schema,
};
use serde_json::Value;

pub fn build_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    tools
        .iter()
        .filter(|t| !t.defer_loading)
        .map(build_tool)
        .collect()
}

/// Build the Responses API definition for one tool.
pub fn build_tool(t: &ToolDefinition) -> Value {
    if let Some(tool) = raw_exec::custom_tool(t) {
        return tool;
    }
    let compatible_schema = openai_compatible_schema(&t.input_schema);
    let omission_hint = match t.name.as_str() {
        "bash" => Some(
            "Omit unused options. Foreground is the default; omit run_in_background unless true.",
        ),
        "bg" => Some(
            "Omit unused options and defaults. Include only the options for the selected action.",
        ),
        _ => None,
    };
    // Responses strict mode makes every property required. These built-ins
    // already validate and fill omitted options locally; keep the original
    // required fields while opting these two definitions out explicitly.
    let supports_strict = omission_hint.is_none() && schema_supports_strict(&compatible_schema);
    let description = omission_hint.map_or_else(
        || t.description.clone(),
        |hint| format!("{} {hint}", t.description),
    );
    let parameters = if supports_strict {
        strict_normalize_schema(&compatible_schema)
    } else {
        compatible_schema
    };
    serde_json::json!({
        "type": "function",
        "name": t.name,
        // Prompt-visible. Approximate token cost for this field:
        // t.description_token_estimate().
        "description": description,
        "strict": supports_strict,
        "parameters": parameters,
    })
}
