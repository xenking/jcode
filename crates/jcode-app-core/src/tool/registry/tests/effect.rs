use super::{Registry, Tool, ToolContext, ToolEffect, ToolExecutionMode, ToolOutput};
use anyhow::{Result, ensure};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::sync::Barrier;

#[derive(Default)]
struct Calls {
    active: usize,
    started: usize,
    overlaps: usize,
    barrier_overlaps: usize,
    exclusive: bool,
}

struct Probe {
    name: &'static str,
    effect: ToolEffect,
    calls: Arc<Mutex<Calls>>,
    read_pair: Arc<Barrier>,
}

#[async_trait]
impl Tool for Probe {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "Record tool overlap"
    }

    fn parameters_schema(&self) -> Value {
        json!({"type":"object"})
    }

    fn effect(&self, _: &Value, _: &ToolContext) -> ToolEffect {
        self.effect
    }

    async fn execute(&self, input: Value, _: ToolContext) -> Result<ToolOutput> {
        {
            let mut calls = self.calls.lock().unwrap();
            calls.started += 1;
            if calls.active > 0 {
                calls.overlaps += 1;
                if calls.exclusive || self.effect.group_exclusive() {
                    calls.barrier_overlaps += 1;
                }
            }
            calls.active += 1;
            calls.exclusive |= self.effect.group_exclusive();
        }
        if input["pair"] == true {
            self.read_pair.wait().await;
        } else {
            tokio::task::yield_now().await;
        }
        let mut calls = self.calls.lock().unwrap();
        calls.active -= 1;
        if self.effect.group_exclusive() {
            calls.exclusive = false;
        }
        Ok(ToolOutput::new("done"))
    }
}

fn context() -> ToolContext {
    ToolContext {
        session_id: format!("effect-test-{}", uuid::Uuid::new_v4()),
        message_id: "msg".into(),
        tool_call_id: "outer".into(),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: ToolExecutionMode::Direct,
    }
}

async fn check_composition(name: &str, input: Value) {
    let registry = Registry::empty();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let read_pair = Arc::new(Barrier::new(2));
    for (route, effect) in [
        ("read_probe", ToolEffect::WorkspaceRead),
        ("write_probe", ToolEffect::WorkspaceWrite),
        ("unknown_probe", ToolEffect::Unknown),
    ] {
        registry
            .register(
                route.into(),
                Arc::new(Probe {
                    name: route,
                    effect,
                    calls: calls.clone(),
                    read_pair: read_pair.clone(),
                }),
            )
            .await;
    }
    registry
        .register(
            "batch".into(),
            Arc::new(super::batch::BatchTool::new(registry.downgrade())),
        )
        .await;
    registry
        .register(
            "codemode".into(),
            Arc::new(super::codemode::CodemodeTool::new(registry.downgrade())),
        )
        .await;
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        registry.execute(name, input, context()),
    )
    .await
    .expect("the read and the unknown call must start together")
    .unwrap();
    let calls = calls.lock().unwrap();
    assert_eq!(calls.started, 6, "{output:?}");
    assert!(
        calls.overlaps > 0,
        "a read and an unknown call never overlapped"
    );
    assert_eq!(
        calls.barrier_overlaps, 0,
        "a workspace write overlapped another call"
    );
}

#[tokio::test]
async fn batch_runs_only_workspace_writes_alone() {
    check_composition(
        "batch",
        json!({"tool_calls": [
            {"tool": "read_probe", "intent": "read one", "parameters": {"pair": true}},
            {"tool": "unknown_probe", "intent": "unknown", "parameters": {"pair": true}},
            {"tool": "write_probe", "intent": "write one"},
            {"tool": "read_probe", "intent": "read two"},
            {"tool": "read_probe", "intent": "read three"},
            {"tool": "write_probe", "intent": "write two"}
        ]}),
    )
    .await;
}

#[tokio::test]
#[cfg(not(target_os = "freebsd"))]
async fn codemode_runs_only_workspace_writes_alone() {
    check_composition(
        "codemode",
        json!({"code": "return await Promise.all([
            tools.read_probe({pair: true}), tools.unknown_probe({pair: true}),
            tools.write_probe({}), tools.read_probe({}),
            tools.read_probe({}), tools.write_probe({})]);"}),
    )
    .await;
}

#[tokio::test]
async fn replay_uses_the_registered_effect_not_a_tool_name_allowlist() -> Result<()> {
    let registry = Registry::empty();
    let ctx = context();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let read_pair = Arc::new(Barrier::new(2));
    for (route, effect) in [
        ("read_probe", ToolEffect::WorkspaceRead),
        ("write_probe", ToolEffect::WorkspaceWrite),
        ("unknown_probe", ToolEffect::Unknown),
        ("network_probe", ToolEffect::NetworkRead),
    ] {
        registry
            .register(
                route.into(),
                Arc::new(Probe {
                    name: route,
                    effect,
                    calls: calls.clone(),
                    read_pair: read_pair.clone(),
                }),
            )
            .await;
        let result = registry.execute_replay(route, json!({}), ctx.clone()).await;
        ensure!(
            result.is_ok() == (route == "read_probe"),
            "{route}: {result:?}"
        );
    }
    assert_eq!(calls.lock().unwrap().started, 1);
    Ok(())
}
