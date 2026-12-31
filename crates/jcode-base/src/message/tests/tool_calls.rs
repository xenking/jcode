use super::*;

#[test]
fn tool_call_intent_from_input_trims_optional_intent() {
    let input = serde_json::json!({
        "intent": "  Verify compact rendering  ",
        "command": "cargo test"
    });
    assert_eq!(
        ToolCall::intent_from_input(&input).as_deref(),
        Some("Verify compact rendering")
    );
    assert_eq!(
        ToolCall::intent_from_input(&serde_json::json!({"intent": "  "})),
        None
    );
}

#[test]
fn tool_call_normalizes_non_object_input_to_empty_object() {
    for input in [
        serde_json::Value::Null,
        serde_json::json!(20),
        serde_json::json!(false),
        serde_json::json!(["not", "an", "object"]),
        serde_json::json!("not an object"),
    ] {
        assert_eq!(
            ToolCall::normalize_input_to_object(input),
            serde_json::json!({})
        );
    }

    assert_eq!(
        ToolCall::normalize_input_to_object(serde_json::json!({"path":"README.md"})),
        serde_json::json!({"path":"README.md"})
    );
}

#[test]
fn tool_call_parses_empty_streamed_input_as_empty_object() {
    for raw in ["", "   "] {
        assert_eq!(
            ToolCall::parse_streamed_input_to_object(raw),
            serde_json::json!({}),
            "empty streamed input is a no-argument call: {raw:?}"
        );
    }

    assert_eq!(
        ToolCall::parse_streamed_input_to_object(r#"{"command":"echo ok"}"#),
        serde_json::json!({"command":"echo ok"})
    );
}

/// A model that streams `null` (or another non-object) for a tool's
/// arguments must get a validation error and schema correction, not a tool
/// run with silently empty arguments.
#[test]
fn tool_call_keeps_explicit_non_object_streamed_input_for_validation() {
    for (raw, kind) in [
        ("null", "null"),
        ("20", "number"),
        ("false", "boolean"),
        ("[]", "array"),
        ("\"oops\"", "string"),
    ] {
        let call = ToolCall {
            id: "call_non_object".to_string(),
            name: "bash".to_string(),
            input: ToolCall::parse_streamed_input_to_object(raw),
            intent: None,
            thought_signature: None,
        };
        let error = call
            .validation_error()
            .unwrap_or_else(|| panic!("{raw:?} must be rejected"));
        assert!(
            error.contains("arguments must be a JSON object") && error.contains(kind),
            "{raw:?}: {error}"
        );
    }
}

#[test]
fn tool_call_preserves_invalid_streamed_json_as_validation_error() {
    let input = ToolCall::parse_streamed_input_to_object("{");
    let call = ToolCall {
        id: "call_invalid_json".to_string(),
        name: "bash".to_string(),
        input,
        intent: None,
        thought_signature: None,
    };

    assert_eq!(
        call.validation_error().as_deref(),
        Some("Invalid tool call for 'bash': arguments must be a JSON object, got null.")
    );
}

#[test]
fn tool_call_validation_rejects_empty_name_and_non_object_input() {
    let empty_name = ToolCall {
        id: "call_1".to_string(),
        name: "".to_string(),
        input: serde_json::json!({}),
        intent: None,
        thought_signature: None,
    };
    assert_eq!(
        empty_name.validation_error().as_deref(),
        Some("Invalid tool call: tool name must not be empty.")
    );

    let primitive_args = ToolCall {
        id: "call_2".to_string(),
        name: "read".to_string(),
        input: serde_json::json!(20),
        intent: None,
        thought_signature: None,
    };
    assert_eq!(
        primitive_args.validation_error().as_deref(),
        Some("Invalid tool call for 'read': arguments must be a JSON object, got number.")
    );

    let valid = ToolCall {
        id: "call_3".to_string(),
        name: "read".to_string(),
        input: serde_json::json!({"path":"README.md"}),
        intent: None,
        thought_signature: None,
    };
    assert_eq!(valid.validation_error(), None);
}
