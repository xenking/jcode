//! Raw `exec` input on the Responses API wire. Codemode sends the script as a
//! free-form string instead of a JSON function argument, so the model returns
//! it in a `custom_tool_call` item and its result in `custom_tool_call_output`.

use jcode_message_types::{ToolDefinition, sanitize_tool_id};
use serde_json::Value;

const SCHEMA_KEY: &str = "x-jcode-openai-raw-exec";
const INPUT_KEY: &str = "__jcode_openai_raw_exec";

/// Mark `tool` so [`build_tool`](crate::request::build_tool) advertises it as a
/// free-form text tool.
pub fn use_raw_exec_input(tool: &mut ToolDefinition) {
    tool.input_schema[SCHEMA_KEY] = Value::Bool(true);
}

pub(crate) fn raw_exec_arguments(source: &str) -> String {
    serde_json::json!({"code": source, INPUT_KEY: true}).to_string()
}

fn source<'a>(name: &str, input: &'a Value) -> Option<&'a str> {
    if name == "exec" && input[INPUT_KEY].as_bool() == Some(true) {
        input["code"].as_str()
    } else {
        None
    }
}

/// The custom (free-form text) definition for a raw `exec` tool.
pub(crate) fn custom_tool(tool: &ToolDefinition) -> Option<Value> {
    (tool.name == "exec" && tool.input_schema[SCHEMA_KEY].as_bool() == Some(true)).then(|| {
        serde_json::json!({
            "type": "custom",
            "name": tool.name,
            "description": tool.description,
            "format": {"type": "text"},
        })
    })
}

/// One `ToolUse` item for the Responses input.
pub(crate) fn tool_call_item(name: &str, id: &str, input: &Value) -> Value {
    if let Some(source) = source(name, input) {
        return serde_json::json!({
            "type": "custom_tool_call",
            "name": name,
            "input": source,
            "call_id": sanitize_tool_id(id),
        });
    }
    let arguments = match serde_json::to_string(input) {
        Ok(arguments) => arguments,
        Err(_) => "{}".to_string(),
    };
    serde_json::json!({
        "type": "function_call",
        "name": name,
        "arguments": arguments,
        "call_id": sanitize_tool_id(id)
    })
}

/// Reordering puts each result immediately after its call. Match the ID as well
/// so a future normalization change cannot relabel an unrelated result.
pub(crate) fn relabel_outputs(ordered: &mut [Value]) {
    for index in 1..ordered.len() {
        let (preceding, rest) = ordered.split_at_mut(index);
        let call = &preceding[index - 1];
        let output = &mut rest[0];
        if call["type"] == "custom_tool_call"
            && call["name"] == "exec"
            && output["type"] == "function_call_output"
            && call["call_id"] == output["call_id"]
        {
            output["type"] = Value::String("custom_tool_call_output".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{raw_exec_arguments, use_raw_exec_input};
    use crate::request::{build_responses_input, build_tool};
    use jcode_message_types::{ContentBlock, Message as ChatMessage, Role, ToolDefinition};
    use serde_json::{Value, json};

    #[test]
    fn raw_exec_uses_matching_wire_types_without_changing_old_exec_history() {
        let mut definition = ToolDefinition::new("exec", "Run JS", json!({"type":"object"}));
        assert_eq!(build_tool(&definition)["type"], "function");
        use_raw_exec_input(&mut definition);
        assert_eq!(build_tool(&definition)["type"], "custom");

        let exec = |id: &str, input: Value| ChatMessage {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: id.into(),
                name: "exec".into(),
                input,
                thought_signature: None,
            }]
            .into(),
            timestamp: None,
            tool_duration_ms: None,
        };
        let source = "const s = \"éñ\";\nreturn s;";
        let raw = serde_json::from_str(&raw_exec_arguments(source)).unwrap();
        let wire = build_responses_input(&[
            exec("old", json!({"code": source})),
            ChatMessage::tool_result("old", "old result", false),
            exec("new", raw),
            ChatMessage::tool_result("new", "new result", false),
        ]);
        assert_eq!(wire[0]["type"], "function_call");
        assert_eq!(wire[1]["type"], "function_call_output");
        assert_eq!(wire[2]["type"], "custom_tool_call");
        assert_eq!(wire[2]["input"], source);
        assert_eq!(wire[3]["type"], "custom_tool_call_output");
        assert_eq!(wire[3]["output"], "new result");
    }
}
