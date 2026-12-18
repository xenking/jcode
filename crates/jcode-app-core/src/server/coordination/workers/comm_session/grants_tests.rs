//! Check each limit through spawn, reload and its enforcement boundary.

use super::*;
use crate::message::{Message, StreamEvent, ToolDefinition};
use crate::protocol::SwarmMemberRuntime;
use crate::provider::{EventStream, Provider};
use crate::tool::{ToolContext, ToolExecutionMode};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Field {
    Requests,
    Runtime,
    ToolCalls,
    Cost,
    Context,
    Agents,
    Depth,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Source {
    Level,
    Request,
    Parent,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Value {
    Omitted,
    Zero,
    Positive,
}

const FIELDS: [Field; 7] = [
    Field::Requests,
    Field::Runtime,
    Field::ToolCalls,
    Field::Cost,
    Field::Context,
    Field::Agents,
    Field::Depth,
];

/// The positive value each limit field is given, in grant units.
fn positive(field: Field) -> u64 {
    match field {
        Field::Requests => 7,
        Field::Runtime => 600,
        Field::ToolCalls => 8,
        Field::Cost => 7_000,
        Field::Context => 1_000_000,
        Field::Agents => 2,
        Field::Depth => 1,
    }
}

fn limit_key(field: Field) -> &'static str {
    match field {
        Field::Requests => "requests",
        Field::Runtime => "runtime_secs",
        Field::ToolCalls => "tool_calls",
        Field::Cost => "cost_usd_milli",
        Field::Context => "context_tokens",
        Field::Agents | Field::Depth => unreachable!("{field:?} is a spawn right"),
    }
}

fn limit_name(field: Field) -> &'static str {
    match field {
        Field::Requests => "limit: requests",
        Field::Runtime | Field::ToolCalls => limit_key(field),
        Field::Cost => "limit: cost",
        Field::Context => "limit: context",
        Field::Agents | Field::Depth => unreachable!("{field:?} is a spawn right"),
    }
}

fn limit_of(limits: &SpawnLimits, field: Field) -> Option<u64> {
    match field {
        Field::Requests => limits.requests.map(u64::from),
        Field::Runtime => limits.runtime_secs,
        Field::ToolCalls => limits.tool_calls,
        Field::Cost => limits.cost_usd_milli,
        Field::Context => limits.context_tokens,
        Field::Agents | Field::Depth => unreachable!("{field:?} is a spawn right"),
    }
}

/// One cell's inputs, each in the shape it arrives in: config as TOML, the
/// spawn request and the parent's persisted grant as JSON.
struct Inputs {
    config: String,
    request: serde_json::Value,
    parent: Option<serde_json::Value>,
}

fn inputs(field: Field, source: Source, value: Value) -> Inputs {
    let number = match value {
        Value::Omitted => None,
        Value::Zero => Some(0),
        Value::Positive => Some(positive(field)),
    };
    let mut nesting = "[nesting]\ndefault_depth = 3\n".to_owned();
    let mut level = String::new();
    let mut request = serde_json::json!({});
    // A parent that may delegate, with room for one more generation.
    let mut parent = serde_json::json!({"spawn": {"depth": 2, "max_agents": 5}});
    let is_right = matches!(field, Field::Agents | Field::Depth);
    match (source, number) {
        (_, None) if !is_right || source != Source::Parent => {}
        (Source::Level, Some(number)) => match field {
            Field::Cost => level = format!("cost_usd = {}\n", number as f64 / 1000.0),
            Field::Agents => level = format!("max_agents = {number}\n"),
            Field::Depth => nesting.push_str(&format!("max_depth = {}\n", number + 1)),
            _ => level = format!("{} = {number}\n", limit_key(field)),
        },
        (Source::Request, Some(number)) => match field {
            Field::Agents => {
                request["spawn"] = serde_json::json!({"depth": 1, "max_agents": number})
            }
            Field::Depth => {
                request["spawn"] = serde_json::json!({"depth": number, "max_agents": 2})
            }
            _ => request["limits"] = serde_json::json!({limit_key(field): number}),
        },
        (Source::Parent, number) => match field {
            Field::Agents => match number {
                None => parent = serde_json::json!({}),
                Some(number) => parent["spawn"]["max_agents"] = number.into(),
            },
            Field::Depth => match number {
                None => parent = serde_json::json!({}),
                Some(number) => parent["spawn"]["depth"] = number.into(),
            },
            _ => parent["limits"] = serde_json::json!({limit_key(field): number.unwrap()}),
        },
        (_, None) => unreachable!(),
    }
    if field == Field::Depth && source == Source::Level && value == Value::Zero {
        // max_depth 0: the root may not spawn at all.
        nesting = "[nesting]\ndefault_depth = 3\nmax_depth = 0\n".to_owned();
    }
    Inputs {
        config: format!("{nesting}[nesting.level.1]\n{level}"),
        request,
        parent: (source == Source::Parent).then_some(parent),
    }
}

#[derive(Clone, Default)]
struct CountingProvider(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl Provider for CountingProvider {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Box::pin(futures::stream::iter([
            Ok(StreamEvent::TextDelta("ok".into())),
            Ok(StreamEvent::MessageEnd {
                stop_reason: Some("end_turn".into()),
            }),
        ])))
    }
    fn name(&self) -> &str {
        "test"
    }
    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

fn member(session_id: &str) -> SwarmMember {
    let (event_tx, _) = tokio::sync::mpsc::unbounded_channel();
    SwarmMember {
        session_id: session_id.to_owned(),
        event_tx,
        event_txs: HashMap::new(),
        working_dir: None,
        swarm_id: Some("swarm".into()),
        swarm_enabled: true,
        status: "ready".into(),
        detail: None,
        friendly_name: None,
        report_back_to_session_id: None,
        latest_completion_report: None,
        role: "agent".into(),
        joined_at: std::time::Instant::now(),
        last_status_change: std::time::Instant::now(),
        is_headless: false,
        output_tail: None,
        todo_progress: None,
        todo_items: Vec::new(),
        runtime: SwarmMemberRuntime::default(),
        task_label: None,
    }
}

async fn admit_cell(inputs: &Inputs, provider: Arc<dyn Provider>) -> Result<Option<SpawnGrant>> {
    admit_cell_with_remote(inputs, provider, &HashMap::new()).await
}

async fn admit_cell_with_remote(
    inputs: &Inputs,
    provider: Arc<dyn Provider>,
    remote_seats: &HashMap<String, usize>,
) -> Result<Option<SpawnGrant>> {
    let config: AgentsConfig = toml::from_str(&inputs.config)?;
    let request: SpawnGrant = serde_json::from_value(inputs.request.clone())?;
    let mut members = HashMap::from([("root".to_owned(), member("root"))]);
    let requester = match &inputs.parent {
        None => "root",
        Some(parent) => {
            let mut lead = member("lead");
            lead.report_back_to_session_id = Some("root".into());
            lead.runtime.spawn_grant = Some(serde_json::from_value(parent.clone())?);
            members.insert("lead".into(), lead);
            "lead"
        }
    };
    let prepared = crate::server::premium_spawn::PreparedSwarmWorker {
        isolation: Default::default(),
        provider,
        model: "m".into(),
        provider_key: Some("test".into()),
        route_api_method: None,
        effort: None,
        speed: jcode_message_types::WorkerSpeedStatus {
            requested: Default::default(),
            effective: Default::default(),
            reason: None,
        },
        speed_selection: None,
        approval: None,
        profile: None,
        grant: None,
    };
    let members = RwLock::new(members);
    admit(
        requester,
        &members,
        &config,
        Some(request),
        None,
        &super::GrantTarget::from_prepared(&prepared),
        remote_seats,
    )
    .await
}

#[tokio::test]
async fn remote_seat_counts_against_the_parents_delegated_slots() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let inputs = Inputs {
        config: "[nesting]\ndefault_depth = 3\n[nesting.level.1]\n".into(),
        request: serde_json::json!({}),
        parent: Some(serde_json::json!({"spawn": {"depth": 2, "max_agents": 1}})),
    };
    let provider: Arc<dyn Provider> = Arc::new(CountingProvider::default());
    let baseline = admit_cell_with_remote(&inputs, Arc::clone(&provider), &HashMap::new()).await;
    assert!(baseline.is_ok(), "{baseline:?}");
    let remote = HashMap::from([("lead".to_owned(), 1usize)]);
    let refused = admit_cell_with_remote(&inputs, provider, &remote).await;
    assert!(
        refused.is_err(),
        "a live remote seat must consume the parent's only delegated slot"
    );
}

struct FirstTurn {
    limits: SpawnLimits,
    response: Result<String>,
    requests: usize,
    read: Option<Result<String>>,
}

async fn first_turn(grant: SpawnGrant, probe_tool: bool) -> FirstTurn {
    let calls = Arc::new(AtomicUsize::new(0));
    let provider: Arc<dyn Provider> = Arc::new(CountingProvider(Arc::clone(&calls)));
    let registry = crate::tool::Registry::new(provider.clone()).await;
    let mut worker = crate::agent::Agent::new(provider, registry.clone());
    let id = worker.session_id().to_owned();
    let persisted = jcode_base::worker_budget::register_spawn(&id, Some(&grant)).unwrap();
    worker
        .prepare_swarm_worker(
            None,
            None,
            crate::session::SwarmWorkerSetup {
                isolation: Default::default(),
                approval: None,
                speed: jcode_message_types::WorkerSpeedStatus {
                    requested: Default::default(),
                    effective: Default::default(),
                    reason: None,
                },
                speed_selection: None,
                profile: None,
                grant: persisted,
            },
        )
        .unwrap();
    worker.restore_session(&id).unwrap();
    let policy_limits = Session::load(&id)
        .unwrap()
        .spawn_grant()
        .map(|grant| grant.limits)
        .unwrap_or_default();
    assert_eq!(policy_limits.tool_calls, None);
    let restored = jcode_base::worker_budget::effective_limits(&id)
        .unwrap()
        .unwrap_or(policy_limits);
    let response = worker.run_once_capture("go").await;
    let read = if probe_tool {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("probe.txt"), "budget matrix fixture").unwrap();
        let context = ToolContext {
            session_id: id,
            message_id: "budget-matrix".into(),
            tool_call_id: "budget-matrix-read".into(),
            working_dir: Some(directory.path().to_owned()),
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: ToolExecutionMode::Direct,
        };
        Some(
            registry
                .execute(
                    "read",
                    serde_json::json!({"file_path": "probe.txt"}),
                    context,
                )
                .await
                .map(|result| result.output),
        )
    } else {
        None
    };
    FirstTurn {
        limits: restored,
        response,
        requests: calls.load(Ordering::SeqCst),
        read,
    }
}

fn retryable(message: &str) -> bool {
    GrantError::RETRYABLE_MARKERS
        .iter()
        .any(|marker| message.contains(marker))
}

#[tokio::test]
async fn live_owner_edit_controls_the_next_admission() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let members = std::sync::Arc::new(RwLock::new(HashMap::from([
        ("root".into(), member("root")),
        ("peer".into(), member("peer")),
    ])));
    let swarms = std::sync::Arc::new(RwLock::new(HashMap::new()));
    let provider: Arc<dyn Provider> = Arc::new(CountingProvider::default());
    let inputs = Inputs {
        config: String::new(),
        request: serde_json::json!({}),
        parent: None,
    };
    let mut edit: jcode_session_types::SpawnGrantEdit = serde_json::from_value(serde_json::json!({
        "rights": {"depth": 0, "max_agents": 1},
        "tool_calls": 12,
        "runtime_secs": 90
    }))
    .unwrap();
    assert!(
        super::super::owner_grant::set("root", "peer", edit.clone(), &members, &swarms)
            .await
            .is_err()
    );
    super::super::owner_grant::set("root", "root", edit.clone(), &members, &swarms)
        .await
        .unwrap();
    assert_eq!(
        admit_cell(&inputs, provider.clone())
            .await
            .unwrap_err()
            .downcast::<GrantError>()
            .unwrap(),
        GrantError::NoSpawnRight
    );

    edit.rights.depth = 1;
    edit.rights.models = vec!["test:m".into()];
    super::super::owner_grant::set("root", "root", edit.clone(), &members, &swarms)
        .await
        .unwrap();
    let child = admit_cell(&inputs, provider.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(child.limits.tool_calls, Some(12));
    assert_eq!(child.limits.runtime_secs, Some(90));

    edit.rights.models = vec!["test:other".into()];
    super::super::owner_grant::set("root", "root", edit, &members, &swarms)
        .await
        .unwrap();
    assert!(matches!(
        admit_cell(&inputs, provider)
            .await
            .unwrap_err()
            .downcast::<GrantError>(),
        Ok(GrantError::Model(_))
    ));
}

#[tokio::test]
async fn owner_model_edit_keeps_earlier_host_level_ceiling() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let edit = serde_json::from_value(serde_json::json!({
        "rights": {"depth": 1, "max_agents": 2, "models": ["test:m"]}
    }))
    .unwrap();
    jcode_base::worker_budget::set_spawn_grant("lead", edit, None).unwrap();
    let inputs = Inputs {
        config: r#"
[nesting]
max_depth = 2
default_depth = 2
[nesting.level.1]
models = ["test:cheap"]
[nesting.level.2]
models = ["test:cheap", "test:m"]
"#
        .into(),
        request: serde_json::json!({}),
        parent: Some(serde_json::json!({
            "spawn": {"depth": 1, "max_agents": 2, "models": ["test:cheap"]},
            "model_policy": {"route_allowlists": [["test:cheap"]]}
        })),
    };
    let admission = admit_cell(&inputs, Arc::new(CountingProvider::default())).await;
    assert!(matches!(
        admission.unwrap_err().downcast::<GrantError>(),
        Ok(GrantError::Model(_))
    ));
}

#[tokio::test]
async fn every_limit_keeps_omitted_zero_and_positive_apart_through_admission() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut wrong = Vec::new();
    for field in FIELDS {
        for source in [Source::Level, Source::Request, Source::Parent] {
            for value in [Value::Omitted, Value::Zero, Value::Positive] {
                let cell = format!("{field:?} {source:?} {value:?}");
                let inputs = inputs(field, source, value);
                let provider: Arc<dyn Provider> = Arc::new(CountingProvider::default());
                let admitted = admit_cell(&inputs, provider).await;
                if let Some(problem) = judge(field, source, value, admitted).await {
                    wrong.push(format!("{cell}: {problem}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong cells:\n{}", wrong.join("\n"));
}

/// None when the cell behaves as specified, else what went wrong.
async fn judge(
    field: Field,
    source: Source,
    value: Value,
    admitted: Result<Option<SpawnGrant>>,
) -> Option<String> {
    if matches!(field, Field::Agents | Field::Depth) {
        // A spawn right: omitted at the parent means no right to spawn,
        // omitted elsewhere adds nothing; zero refuses the spawn for good.
        let refused = value == Value::Zero || (source == Source::Parent && value == Value::Omitted);
        return match admitted {
            Err(error) if refused => {
                let message = format!("{error:#}");
                retryable(&message).then(|| format!("refused but retryable: {message}"))
            }
            Err(error) => Some(format!("refused: {error:#}")),
            Ok(_) if refused => Some("spawned".into()),
            Ok(grant) => {
                let rights = grant.and_then(|grant| grant.spawn);
                let expected = match (source, value) {
                    (Source::Request, Value::Positive) => Some(positive(field)),
                    _ => None,
                };
                let actual = rights.map(|rights| match field {
                    Field::Agents => u64::from(rights.max_agents),
                    _ => u64::from(rights.depth),
                });
                (actual != expected)
                    .then(|| format!("spawn right {actual:?}, expected {expected:?}"))
            }
        };
    }
    let grant = match admitted {
        Ok(grant) => grant.unwrap_or_default(),
        Err(error) => return Some(format!("spawn refused: {error:#}")),
    };
    let expected = match value {
        Value::Omitted => match field {
            Field::Runtime => Some(28_800),
            Field::ToolCalls => Some(600),
            _ => None,
        },
        Value::Zero => Some(0),
        Value::Positive => Some(positive(field)),
    };
    let granted = limit_of(&grant.limits, field);
    if granted != expected {
        return Some(format!("granted {granted:?}, expected {expected:?}"));
    }
    let native = matches!(field, Field::Runtime | Field::ToolCalls);
    let FirstTurn {
        limits,
        response,
        requests,
        read,
    } = first_turn(grant, native).await;
    if limit_of(&limits, field) != expected {
        return Some(format!("restored {:?}", limit_of(&limits, field)));
    }
    if let Some(read) = read {
        if response.is_err() || requests != 1 {
            return Some(format!(
                "provider could not report or ask: {response:?} ({requests} requests)"
            ));
        }
        return match (value, read) {
            (Value::Zero, Err(error)) => {
                let message = error.to_string();
                (!message.starts_with(&format!("worker_budget_exhausted: {} ", limit_key(field)))
                    || !message.contains("/0. Use swarm action=request_budget"))
                .then(|| format!("wrong zero-budget refusal: {message}"))
            }
            (Value::Zero, result) => Some(format!("wrong zero-budget tool outcome: {result:?}")),
            (_, Ok(output)) if output.contains("budget matrix fixture") => None,
            (_, result) => Some(format!("read not admitted: {result:?}")),
        };
    }
    match (value, response) {
        (Value::Zero, Ok(_)) => Some(format!("zero allowed a turn ({requests} requests)")),
        (Value::Zero, Err(error)) if !format!("{error:#}").contains(limit_name(field)) => {
            Some(format!("zero refused for another reason: {error:#}"))
        }
        (Value::Zero, Err(_)) if requests > 0 => Some(format!("zero sent {requests} requests")),
        (Value::Zero, Err(_)) => None,
        (_, Err(error)) => Some(format!("turn failed: {error:#}")),
        (_, Ok(_)) if requests != 1 => Some(format!("{requests} requests")),
        (_, Ok(_)) => None,
    }
}
