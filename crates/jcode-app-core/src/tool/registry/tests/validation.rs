use super::{Contract, Validators, builtin_definition, normalize_optional_nulls};
use crate::tool::{Registry, Tool, ToolContext, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, BufRead};
use std::sync::Arc;

#[path = "null_arguments.rs"]
mod null_arguments;

#[test]
fn null_normalization_preserves_required_nullable_and_opaque_values() {
    let schema = json!({
        "type":"object", "required":["required"], "properties": {
            "required":{"type":"string"},
            "enum":{"enum":["default"]},
            "nullable":{"anyOf":[{"type":"string"},{"type":"null"}]},
            "items":{"type":"array", "items":{"type":["object","null"], "properties":{
                "drop":{"type":"string"}, "keep":{"type":["string","null"]}
            }}},
            "opaque":{"type":"object"}
        }
    });
    let mut input = json!({"required":null, "enum":null, "nullable":null,
        "items":[null, {"drop":null, "keep":null}], "opaque":{"drop":null}});
    normalize_optional_nulls(&mut input, &schema);
    assert_eq!(
        input,
        json!({"required":null, "nullable":null,
        "items":[null, {"keep":null}], "opaque":{"drop":null}})
    );
}

struct ArgumentEcho {
    name: &'static str,
    schema: Value,
    remote: bool,
}

#[async_trait::async_trait]
impl Tool for ArgumentEcho {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "Echo exactly what reached dispatch"
    }
    fn parameters_schema(&self) -> Value {
        self.schema.clone()
    }
    fn mcp_identity(&self) -> Option<(&str, &str)> {
        self.remote.then_some(("fixture", self.name))
    }
    async fn execute(&self, input: Value, _: ToolContext) -> anyhow::Result<ToolOutput> {
        Ok(ToolOutput::new(input.to_string()))
    }
}

#[tokio::test]
async fn dispatch_keeps_todo_clear_values_and_remote_mcp_arguments() {
    let registry = Registry::new(Arc::new(crate::tool::tests::MockProvider)).await;
    let todo_schema = registry.tools.read().await["todo"].parameters_schema();
    let clear = json!({"name":"keep this", "waiting_on":null, "lane_dependencies":null,
        "requires_user_auth":null, "lane_speed":null, "lane_profile":null});
    let mut addition = clear.clone();
    addition["status"] = json!("pending");
    addition["priority"] = json!("high");
    addition["confidence"] = json!("plausible");
    let expected = json!({"add":[addition], "update":[clear]});
    let mut todo = expected.clone();
    todo["add"][0]["description"] = Value::Null;
    for (name, schema, remote, input, expected) in [
        ("todo", todo_schema, false, todo, expected),
        (
            "mcp__fixture__echo",
            json!({"type":"object", "properties":{"key":{"type":"string"}}}),
            true,
            json!({"key":null}),
            json!({"key":null}),
        ),
    ] {
        registry
            .register(
                name.into(),
                Arc::new(ArgumentEcho {
                    name,
                    schema,
                    remote,
                }),
            )
            .await;
        let ctx = ToolContext {
            session_id: "clear-argument-test".into(),
            message_id: "clear-argument-message".into(),
            tool_call_id: name.into(),
            working_dir: None,
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: crate::tool::ToolExecutionMode::Direct,
        };
        let output = registry.execute(name, input, ctx).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&output.output).unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn spawn_null_arguments_reach_the_spawn_command() {
    let registry = Registry::new(Arc::new(crate::tool::tests::MockProvider)).await;
    let error = registry
        .execute(
            "swarm",
            json!({"action":"spawn", "limits":null, "spawn":null, "model":null, "tools":null}),
            crate::tool::ToolContext {
                session_id: "null-spawn-test".into(),
                message_id: "null-spawn-message".into(),
                tool_call_id: "null-spawn-call".into(),
                working_dir: None,
                stdin_request_tx: None,
                graceful_shutdown_signal: None,
                execution_mode: crate::tool::ToolExecutionMode::Direct,
            },
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("label"), "{error:#}");
}

#[test]
fn schema_accepts_missing_intent_and_strict_nulls_but_rejects_wrong_types() {
    let validators = Validators::default();
    let schema = json!({
        "type":"object", "required":["path", "intent"], "additionalProperties": false,
        "properties": {
            "intent":{"type":"string"}, "path":{"type":"string"},
            "mode":{"type":"string", "enum":["short", "long"]},
            "options":{"type":"object", "properties":{"limit":{"type":"integer"}}}
        }
    });
    for good in [
        json!({"path":"f"}),
        json!({"intent":"Read f", "path":"f", "mode":null, "options":{"limit":null}}),
        json!({"path":"f", "accept_large_output":"true"}),
    ] {
        assert!(
            validators
                .check_status("read", schema.clone(), Contract::Builtin, &good)
                .unwrap()
        );
    }
    let bad = json!({"path":"f", "options":{"limit":"redacted-value"}});
    let error = validators
        .check("read", schema.clone(), Contract::Builtin, &bad)
        .unwrap_err()
        .to_string();
    assert!(error.contains("/options/limit") && error.contains("'type'"));
    assert!(!error.contains("redacted-value"));
    let extra = json!({"path":"f", "typo":true});
    assert!(
        validators
            .check("read", schema, Contract::Builtin, &extra)
            .is_err()
    );
}

#[test]
fn malformed_schema_fails_open_but_replacement_schema_is_used() {
    let validators = Validators::default();
    let input = json!({"count":"not an integer"});
    for _ in 0..2 {
        assert!(
            !validators
                .check_status("probe", json!({"type":19}), Contract::Builtin, &input)
                .unwrap()
        );
    }
    let replacement = json!({"type":"object", "properties":{"count":{"type":"integer"}}});
    assert!(
        validators
            .check("probe", replacement, Contract::Builtin, &input)
            .is_err()
    );
    assert_eq!(validators.0.lock().unwrap().len(), 2);
}

#[derive(Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
enum Record {
    Catalog {
        tools: Vec<(String, crate::mcp::McpToolDef)>,
    },
    Call {
        name: String,
        input: Value,
    },
}

async fn full_native_registry() -> Registry {
    use crate::tool::{codemode::CodemodeTool, mcp, tests::MockProvider};
    let provider: Arc<dyn crate::provider::Provider> = Arc::new(MockProvider);
    let registry = Registry::new(provider.clone()).await;
    registry.register_selfdev_tools().await;
    registry.register_ambient_tools().await;
    registry
        .register(
            "codemode".into(),
            Arc::new(CodemodeTool::new(registry.downgrade())),
        )
        .await;
    registry
        .register(
            "advisor".into(),
            Arc::new(crate::tool::advisor::AdvisorTool::new(provider)),
        )
        .await;
    let manager = Arc::new(tokio::sync::RwLock::new(
        crate::mcp::McpManager::with_config(Default::default()),
    ));
    let extra: [Arc<dyn Tool>; 3] = [
        Arc::new(mcp::McpManagementTool::new(manager.clone())),
        Arc::new(mcp::McpSearchTool::new(manager.clone())),
        Arc::new(mcp::McpCallTool::new(manager)),
    ];
    for tool in extra {
        registry.register(tool.name().into(), tool).await;
    }
    registry
}

/// Invoked by scripts/replay-tool-schemas.py with only successful calls on stdin.
/// No tool bodies, hooks, network requests, or subprocesses are run.
#[tokio::test]
#[ignore = "requires an explicit read-only replay stream"]
async fn replay_tool_schema_history() {
    let registry = full_native_registry().await;
    let mut schemas: HashMap<_, _> = registry
        .tools
        .read()
        .await
        .iter()
        .map(|(name, tool)| (name.clone(), builtin_definition(tool.as_ref(), name)))
        .collect();

    let validators = Validators::default();
    let mut total = 0_u64;
    let mut checked = 0_u64;
    let mut skipped = 0_u64;
    let mut before = 0_u64;
    let mut after = 0_u64;
    let mut tools = BTreeSet::new();
    let mut missing = BTreeMap::<String, u64>::new();
    let mut classes = BTreeMap::<(String, String, String, String), u64>::new();
    for line in io::stdin().lock().lines() {
        let line = line.expect("read replay input");
        let record: Record =
            serde_json::from_str(&line).unwrap_or_else(|_| panic!("invalid replay record"));
        match record {
            Record::Catalog { tools } => {
                for (name, (_, tool)) in crate::mcp::dispatch_names(&tools).into_iter().zip(tools) {
                    schemas.entry(name).or_insert_with(|| {
                        jcode_tool_core::ensure_intent_in_schema(tool.input_schema)
                    });
                }
            }
            Record::Call { name, input } => {
                total += 1;
                let name = Registry::resolve_tool_name(&name);
                let Some(schema) = schemas.get(name) else {
                    *missing.entry(name.to_owned()).or_default() += 1;
                    continue;
                };
                tools.insert(name.to_owned());
                for (pass, contract) in [
                    ("before", Contract::Advertised),
                    ("after", Contract::Builtin),
                ] {
                    match validators.check_status(name, schema.clone(), contract, &input) {
                        Ok(false) if pass == "after" => skipped += 1,
                        Ok(true) if pass == "after" => checked += 1,
                        Err(error) => {
                            if pass == "after" {
                                checked += 1;
                                after += 1;
                            } else {
                                before += 1;
                            }
                            *classes
                                .entry((
                                    pass.to_owned(),
                                    name.to_owned(),
                                    error.keyword,
                                    error.schema_pointer,
                                ))
                                .or_default() += 1;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    println!(
        "{}",
        json!({"calls":total, "checked":checked, "tools":tools.len(), "schema_compile_skips":skipped,
        "rejected_before":before, "rejected_after":after, "missing_schema":missing,
        "classes":classes.into_iter().map(|((pass, tool, rule, path), count)| json!({"pass":pass,"tool":tool,"rule":rule,"schema_pointer":path,"count":count})).collect::<Vec<_>>() })
    );
    assert_eq!(after, 0, "previously successful calls were rejected");
}

#[test]
fn numeric_bound_rejections_name_the_allowed_range() {
    let validators = Validators::default();
    let schema = json!({
        "type":"object", "properties": {
            "count":{"type":"integer", "minimum": 1, "maximum": 10},
            "ratio":{"type":"number", "exclusiveMinimum": 0},
            "name":{"type":"string", "maxLength": 3}
        }
    });
    for (input, bounds) in [
        (
            json!({"count": 0}),
            "allowed values are at least 1 and at most 10",
        ),
        (
            json!({"count": 11}),
            "allowed values are at least 1 and at most 10",
        ),
        (json!({"ratio": 0}), "allowed values are greater than 0"),
    ] {
        let error = validators
            .check("probe", schema.clone(), Contract::Builtin, &input)
            .unwrap_err()
            .to_string();
        assert!(error.contains(bounds), "{error}");
    }
    let error = validators
        .check("probe", schema, Contract::Builtin, &json!({"name": "long"}))
        .unwrap_err()
        .to_string();
    assert!(!error.contains("allowed values"), "{error}");
}
