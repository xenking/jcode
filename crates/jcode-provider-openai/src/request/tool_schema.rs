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
        "description": description,
        "strict": supports_strict,
        "parameters": parameters,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scriptcat_browsing_data_const_keeps_a_typed_nullable_branch() {
        let definition = ToolDefinition {
            name: "mcp__scriptcat__browsing_data".into(),
            description: concat!(
                "Clear browsing data. clear removes the data of the given types and runs only with confirm: true. ",
                "Types are cache, cacheStorage, cookies, downloads, fileSystems, formData, history, indexedDB, localStorage, serviceWorkers and webSQL; passwords are not managed and any other type is INVALID_REQUEST. ",
                "since is milliseconds since the epoch and limits the clearing to data from that time on; without it all time is cleared. ",
                "origins limits the clearing to those http or https origins (for example https://example.com) and is only valid together with cache, cacheStorage, cookies, fileSystems, indexedDB, localStorage, serviceWorkers and webSQL; combined with downloads, formData or history it is INVALID_REQUEST.\n\n",
                "Parameters by action — clear: confirm (must be true), origins, since, types (required)."
            ).into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["action", "intent"],
                "properties": {
                    "action": {"type": "string", "enum": ["clear"], "description": "Operation to perform: clear."},
                    "browser": {"type": "string", "description": "Name or instance ID prefix of the target browser. If not specified, the only online browser is used; if several browsers are online, list actions combine every online browser and tag each item with the browser it came from, while other actions return an error listing them."},
                    "confirm": {"const": true},
                    "intent": {"type": "string"},
                    "origins": {"type": "array", "minItems": 1, "items": {"type": "string"}},
                    "since": {"type": "integer", "minimum": 0},
                    "types": {"type": "array", "minItems": 1, "items": {"enum": [
                        "cache", "cacheStorage", "cookies", "downloads", "fileSystems", "formData",
                        "history", "indexedDB", "localStorage", "serviceWorkers", "webSQL"
                    ]}}
                }
            }),
            defer_loading: true,
        };

        let wire = build_tool(&definition);
        assert_eq!(wire["strict"], true);
        assert_eq!(
            wire["parameters"]["properties"]["confirm"],
            json!({"anyOf": [{"type": "boolean", "const": true}, {"type": "null"}]})
        );
    }
}
