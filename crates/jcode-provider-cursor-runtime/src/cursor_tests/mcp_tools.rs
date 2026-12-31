use super::*;

#[test]
fn test_encode_mcp_tools() {
    let tools = vec![
        ToolDefinition {
            name: "bash".to_string(),
            description: "Execute a shell command in bash".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "timeout": { "type": "integer" }
                },
                "required": ["command"]
            }),
            defer_loading: false,
        },
        ToolDefinition {
            name: "read_file".to_string(),
            description: "Read contents of a local file".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"]
            }),
            defer_loading: false,
        },
    ];

    let mcp_tools_bytes = wire::encode_mcp_tools(&tools).expect("encode_mcp_tools");
    assert!(!mcp_tools_bytes.is_empty());

    let mut definitions = Vec::new();
    for field in wire::iter_fields(&mcp_tools_bytes) {
        assert_eq!(field.field, 1);
        assert_eq!(field.wire, 2);

        let mut name = None;
        let mut desc = None;
        let mut schema_val = None;
        let mut provider_id = None;
        let mut tool_name = None;

        for def_field in wire::iter_fields(field.data) {
            match def_field.field {
                1 => name = std::str::from_utf8(def_field.data).ok().map(str::to_string),
                2 => desc = std::str::from_utf8(def_field.data).ok().map(str::to_string),
                3 => {
                    schema_val = wire::decode_google_protobuf_value(def_field.data, 0).ok();
                }
                4 => provider_id = std::str::from_utf8(def_field.data).ok().map(str::to_string),
                5 => tool_name = std::str::from_utf8(def_field.data).ok().map(str::to_string),
                _ => {}
            }
        }

        definitions.push((name, desc, schema_val, provider_id, tool_name));
    }

    assert_eq!(definitions.len(), 2);

    // Verify tool 1: bash
    let (name, desc, schema, prov, bare) = &definitions[0];
    assert_eq!(name.as_deref(), Some("cc_bash"));
    assert_eq!(desc.as_deref(), Some("Execute a shell command in bash"));
    assert_eq!(prov.as_deref(), Some("ccbridge"));
    assert_eq!(bare.as_deref(), Some("bash"));
    assert_eq!(schema.as_ref().unwrap()["type"], "object");
    assert_eq!(schema.as_ref().unwrap()["required"][0], "command");

    let (name, desc, schema, prov, bare) = &definitions[1];
    assert_eq!(name.as_deref(), Some("cc_read_file"));
    assert_eq!(desc.as_deref(), Some("Read contents of a local file"));
    assert_eq!(prov.as_deref(), Some("ccbridge"));
    assert_eq!(bare.as_deref(), Some("read_file"));
    assert_eq!(
        schema.as_ref().unwrap()["properties"]["path"]["type"],
        "string"
    );
}

#[test]
fn mcp_wire_names_are_cursor_safe_and_auxiliary_name_is_safe() {
    let tools = vec![ToolDefinition {
        name: "mcp__weather-server__get.weather".to_string(),
        description: "Read weather".to_string(),
        input_schema: serde_json::json!({"type": "object"}),
        defer_loading: false,
    }];
    let encoded = wire::encode_mcp_tools(&tools).expect("encode MCP tool");
    let definition = wire::iter_fields(&encoded)
        .next()
        .expect("MCP definition wrapper");
    let fields = wire::iter_fields(definition.data).collect::<Vec<_>>();
    let name = fields
        .iter()
        .find(|field| field.field == 1)
        .and_then(|field| std::str::from_utf8(field.data).ok())
        .unwrap();
    let registry_name = fields
        .iter()
        .find(|field| field.field == 5)
        .and_then(|field| std::str::from_utf8(field.data).ok())
        .unwrap();

    assert_eq!(name, "cc_mcp__weather-server__get_weather");
    assert_eq!(registry_name, "mcp__weather-server__get_weather");
    assert!(
        registry_name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    );
    assert!(
        name.chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    );
}

#[test]
fn auxiliary_tool_name_is_safe_for_non_mcp_definitions() {
    let tool = ToolDefinition {
        name: "custom tool.name".to_string(),
        description: "Custom tool".to_string(),
        input_schema: serde_json::json!({"type": "object"}),
        defer_loading: false,
    };
    let encoded = wire::encode_mcp_tool_definition(&tool).expect("encode tool");
    let fields = wire::iter_fields(&encoded).collect::<Vec<_>>();
    let auxiliary = fields
        .iter()
        .find(|field| field.field == 5)
        .and_then(|field| std::str::from_utf8(field.data).ok())
        .unwrap();

    assert_eq!(auxiliary, "custom_tool_name");
    assert!(
        auxiliary
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    );
}

#[test]
fn sanitized_mcp_aliases_resolve_to_the_registry_name() {
    let registry_name = "mcp__Mobile MCP__mobile_click.on_screen";
    let tools = vec![ToolDefinition {
        name: registry_name.to_string(),
        description: "Click".to_string(),
        input_schema: serde_json::json!({"type": "object"}),
        defer_loading: false,
    }];
    let wire_name = wire::mcp_wire_name(registry_name);
    let safe_bare_name = wire::mcp_bare_name(&wire_name);

    assert_eq!(
        agent_transport::resolve_native_tool_name(&wire_name, safe_bare_name, &tools),
        registry_name
    );
}

#[test]
fn colliding_and_overlong_mcp_names_get_unique_bounded_aliases() {
    let tools = vec![
        ToolDefinition {
            name: "mcp__server-a__tool.name".to_string(),
            description: "First".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            defer_loading: false,
        },
        ToolDefinition {
            name: "mcp__server_a__tool_name".to_string(),
            description: "Second".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            defer_loading: false,
        },
        ToolDefinition {
            name: format!("mcp__{}", "x".repeat(180)),
            description: "Long".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            defer_loading: false,
        },
    ];
    let aliases = wire::mcp_wire_aliases(&tools);
    let values = aliases.values().collect::<std::collections::HashSet<_>>();

    assert_eq!(aliases.len(), tools.len());
    assert_eq!(values.len(), tools.len());
    assert!(aliases.values().all(|alias| {
        alias.len() <= wire::MAX_CURSOR_TOOL_NAME_LEN
            && alias
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    }));
    for tool in &tools {
        let alias = aliases.get(&tool.name).unwrap();
        assert_eq!(
            agent_transport::resolve_native_tool_name(alias, wire::mcp_bare_name(alias), &tools,),
            tool.name
        );
    }
}

#[test]
fn eager_mcp_descriptors_keep_both_name_fields_cursor_safe() {
    let tools = (0..20)
        .map(|index| ToolDefinition {
            name: format!("mcp__Mobile MCP/{index}__click.on-screen"),
            description: "Click a target".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            defer_loading: false,
        })
        .collect::<Vec<_>>();
    let encoded = wire::encode_mcp_tools(&tools).expect("encode eager MCP tools");
    let is_cursor_safe = |name: &str| {
        !name.is_empty()
            && name.len() <= wire::MAX_CURSOR_TOOL_NAME_LEN
            && name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    };

    let definitions = wire::iter_fields(&encoded)
        .map(|wrapper| {
            wire::iter_fields(wrapper.data)
                .filter(|field| field.field == 1 || field.field == 5)
                .map(|field| std::str::from_utf8(field.data).expect("UTF-8 tool name"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(definitions.len(), 20);
    assert!(
        definitions
            .iter()
            .all(|fields| { fields.len() == 2 && fields.iter().all(|name| is_cursor_safe(name)) })
    );
}

#[test]
fn test_google_protobuf_value_roundtrip() {
    let test_values = vec![
        serde_json::Value::Null,
        serde_json::json!(true),
        serde_json::json!(false),
        serde_json::json!(12345),
        serde_json::json!(42.5),
        serde_json::json!("Hello, Cursor wire!"),
        serde_json::json!(["apple", "banana", 100, true, null]),
        serde_json::json!({
            "nested": {
                "inner_num": 99.25,
                "inner_str": "deep",
                "inner_list": [1, 2, 3]
            },
            "status": "active",
            "count": 7
        }),
    ];

    for original in test_values {
        let encoded = wire::encode_google_protobuf_value(&original, 0).expect("encode Value");
        let decoded = wire::decode_google_protobuf_value(&encoded, 0).expect("decode Value");

        if original.is_number() {
            assert_eq!(
                original.as_f64().unwrap(),
                decoded.as_f64().unwrap(),
                "Number equality failed"
            );
        } else {
            assert_eq!(original, decoded, "Roundtrip failed for {original:?}");
        }
    }
}

#[test]
fn test_google_protobuf_value_bounds() {
    let mut deep_val = serde_json::json!("deepest");
    for _ in 0..=35 {
        deep_val = serde_json::json!({ "child": deep_val });
    }

    let encode_err = wire::encode_google_protobuf_value(&deep_val, 0);
    assert!(
        encode_err.is_err(),
        "Exceeding MAX_VALUE_DEPTH must fail safely without stack overflow"
    );
    let err_str = encode_err.unwrap_err().to_string();
    assert!(
        err_str.contains("depth limit"),
        "Error must report depth limit, got: {err_str}"
    );

    let oversized_bytes = vec![0u8; wire::MAX_VALUE_BYTES + 1024];
    let decode_err = wire::decode_google_protobuf_value(&oversized_bytes, 0);
    assert!(
        decode_err.is_err(),
        "Exceeding MAX_VALUE_BYTES must fail safely"
    );
    assert!(
        decode_err
            .unwrap_err()
            .to_string()
            .contains("byte size limit")
    );
}

#[test]
fn test_decode_mcp_args_payload() {
    let name = "mcp_jcode__bash";
    let tool_call_id = "call_dummy_001";
    let provider_identifier = "jcode";
    let tool_name = "bash";

    // Construct args map with command="cargo test" and timeout=120
    let cmd_val_bytes =
        wire::encode_google_protobuf_value(&serde_json::json!("cargo test"), 0).unwrap();
    let mut entry1 = wire::field_str(1, "command");
    entry1.extend(wire::field_ld(2, &cmd_val_bytes));

    let timeout_val_bytes = wire::encode_google_protobuf_value(&serde_json::json!(120), 0).unwrap();
    let mut entry2 = wire::field_str(1, "timeout");
    entry2.extend(wire::field_ld(2, &timeout_val_bytes));

    let mut mcp_args_payload = wire::field_str(1, name);
    mcp_args_payload.extend(wire::field_ld(2, &entry1));
    mcp_args_payload.extend(wire::field_ld(2, &entry2));
    mcp_args_payload.extend(wire::field_str(3, tool_call_id));
    mcp_args_payload.extend(wire::field_str(4, provider_identifier));
    mcp_args_payload.extend(wire::field_str(5, tool_name));

    let mut exec_msg_bytes = wire::field_varint(1, 101);
    exec_msg_bytes.extend(wire::field_str(15, "exec_999"));
    exec_msg_bytes.extend(wire::field_ld(11, &mcp_args_payload));

    let decoded =
        wire::decode_exec_server_message(&exec_msg_bytes).expect("decode ExecServerMessage");
    assert_eq!(decoded.id, 101);
    assert_eq!(decoded.exec_id, "exec_999");

    match decoded.variant {
        wire::ExecServerMessageVariant::Mcp(args) => {
            assert_eq!(args.name, "mcp_jcode__bash");
            assert_eq!(args.tool_name, "bash");
            assert_eq!(args.tool_call_id, "call_dummy_001");
            assert_eq!(args.provider_identifier, "jcode");
            assert_eq!(args.args["command"], "cargo test");
            assert_eq!(args.args["timeout"], 120.0);
        }
        other => panic!("Expected Mcp variant, got: {other:?}"),
    }
}
