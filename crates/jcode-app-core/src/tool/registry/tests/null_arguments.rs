use super::{builtin_definition, full_native_registry};
use crate::tool::{ToolContext, ToolExecutionMode};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn example(schema: &Value) -> Value {
    if let Some(value) = schema.get("const").or_else(|| schema["enum"].get(0)) {
        return value.clone();
    }
    if let Some(branch) = schema["oneOf"].get(0).or_else(|| schema["anyOf"].get(0)) {
        return example(branch);
    }
    match schema["type"]
        .as_str()
        .or_else(|| schema["type"][0].as_str())
    {
        Some("string") => json!("x".repeat(schema["minLength"].as_u64().unwrap_or(1) as usize)),
        Some("integer" | "number") => schema.get("minimum").cloned().unwrap_or(json!(1)),
        Some("boolean") => json!(false),
        Some("array") => json!(
            (0..schema["minItems"].as_u64().unwrap_or(0))
                .map(|_| example(&schema["items"]))
                .collect::<Vec<_>>()
        ),
        Some("object") | None => Value::Object(
            schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|key| {
                    let value = match key {
                        "confidence" => json!("plausible"),
                        "status" => json!("pending"),
                        "priority" => json!("high"),
                        _ => example(&schema["properties"][key]),
                    };
                    (key.to_owned(), value)
                })
                .collect(),
        ),
        _ => Value::Null,
    }
}

fn variants(schema: &Value, base: &Value) -> Vec<(String, Value)> {
    let mut cases = Vec::new();
    if let Some(properties) = schema["properties"].as_object() {
        for (key, property) in properties {
            if !schema["required"]
                .as_array()
                .is_some_and(|names| names.contains(&json!(key)))
            {
                let mut input = base.clone();
                input[key] = Value::Null;
                cases.push((format!("/{key}"), input));
            }
            let child = base.get(key).cloned().unwrap_or_else(|| example(property));
            for (path, nested) in variants(property, &child) {
                let mut input = base.clone();
                input[key] = nested;
                cases.push((format!("/{key}{path}"), input));
            }
        }
    }
    if let Some(item) = schema.get("items") {
        for (path, value) in variants(item, &example(item)) {
            let mut values =
                vec![example(item); schema["minItems"].as_u64().unwrap_or(1).max(1) as usize];
            values[0] = value;
            cases.push((format!("/0{path}"), json!(values)));
        }
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(branches) = schema[key].as_array() {
            for branch in branches {
                cases.extend(variants(branch, &example(branch)));
            }
        }
    }
    cases
}

fn fixture(name: &str, schema: &Value) -> Value {
    let mut base = example(schema);
    let action = match name {
        "ask" => "wait",
        "bg" | "desktop" | "mcp" => "list",
        "browser" | "desktop_selfdev" | "selfdev" | "side_panel" => "status",
        "gmail" => "search",
        "calendar" => "get",
        "swarm" => "spawn",
        _ => "",
    };
    if !action.is_empty() {
        base["action"] = json!(action);
    }
    match name {
        "bash" => base["command"] = json!(":"),
        "maintainer_feedback" => base["user_confirmed"] = json!(false),
        "macos_computer_use" => base["action"] = json!("find_element"),
        _ => {}
    }
    base
}

fn complete_action_fixture(name: &str, path: &str, input: &mut Value) {
    if name != "desktop" {
        return;
    }
    if path.starts_with("/condition/") {
        input["action"] = json!("wait_for");
        input["target"] = json!({"window_id":"missing", "session_id":"missing"});
        input["condition"]["kind"] = json!("session_idle");
        input["timeout_ms"] = json!(1);
    } else if path.starts_with("/destination/") {
        input["action"] = json!("open_session");
        input["session_id"] = json!("missing");
    } else if path.starts_with("/row/") {
        input["action"] = json!("reveal");
        input["target"] = json!({"window_id":"missing", "session_id":"missing"});
    }
}

#[test]
fn all_registered_optional_null_arguments() {
    const CHILD: &str = "JCODE_NULL_MATRIX_CHILD";
    if jcode_env::var_os(CHILD).is_some() {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(check_registered_tools());
    }
    let root = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tool::validation::tests::null_arguments::all_registered_optional_null_arguments",
            "--nocapture",
        ])
        .current_dir(root.path())
        .env_clear()
        .env(CHILD, "1")
        .env("HOME", root.path())
        .env("JCODE_HOME", root.path())
        .env("TMPDIR", root.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("tested optional null arguments"),
        "{stdout}\n{stderr}"
    );
    print!("{stdout}");
}

async fn check_registered_tools() {
    let registry = full_native_registry().await;
    let schemas: BTreeMap<_, _> = registry
        .tools
        .read()
        .await
        .iter()
        .map(|(name, tool)| (name.clone(), builtin_definition(tool.as_ref(), name)))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let desktop = dir.path().join("desktop");
    std::fs::create_dir_all(desktop.join("crates/jcode-desktop-ui")).unwrap();
    std::fs::write(
        desktop.join("Cargo.toml"),
        "[package]\nname = 'jcode-desktop'\n",
    )
    .unwrap();
    let mut ctx = ToolContext {
        session_id: "optional-null-matrix".into(),
        message_id: "matrix-message".into(),
        tool_call_id: "matrix-call".into(),
        working_dir: Some(dir.path().into()),
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: ToolExecutionMode::Direct,
    };
    let (_desktop_attachment, _desktop_requests) =
        crate::tool::interactive::attach_desktop(&ctx.session_id);
    crate::ambient_session::register_ambient_session(&ctx.session_id);
    crate::session_env::set_session_env(
        &ctx.session_id,
        [
            ("HTTP_PROXY".into(), "ftp://127.0.0.1".into()),
            ("HTTPS_PROXY".into(), "ftp://127.0.0.1".into()),
        ]
        .into(),
    )
    .unwrap();

    let mut count = 0;
    let mut failures = Vec::new();
    for (name, schema) in &schemas {
        ctx.working_dir = Some(
            if name == "desktop_selfdev" {
                &desktop
            } else {
                dir.path()
            }
            .into(),
        );
        let base = fixture(name, schema);
        for (path, mut input) in variants(schema, &base) {
            complete_action_fixture(name, &path, &mut input);
            count += 1;
            if let Err(error) = registry.execute(name, input, ctx.clone()).await {
                let type_error = error.downcast_ref::<serde_json::Error>().is_some()
                    || format!("{error:#}").contains("invalid type: null");
                if type_error
                    || error
                        .downcast_ref::<crate::tool::validation::Rejection>()
                        .is_some()
                {
                    failures.push(format!("{name}{path}: {error:#}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    println!(
        "tested optional null arguments: {count} cases across {} schemas",
        schemas.len()
    );
}
