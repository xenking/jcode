use super::{Contract, Validators, builtin_definition};
use crate::tool::{Registry, Tool};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, BufRead};
use std::sync::Arc;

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

/// Invoked by scripts/replay-tool-schemas.py with only successful calls on stdin.
/// No tool bodies, hooks, network requests, or subprocesses are run.
#[tokio::test]
#[ignore = "requires an explicit read-only replay stream"]
async fn replay_tool_schema_history() {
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
