//! Every limit, from config, spawn request or parent grant, reaches the
//! worker unchanged: an omitted field adds no limit, a positive one is the
//! limit the worker runs under, and a zero refuses the first request.

use super::*;
use crate::message::{Message, StreamEvent, ToolDefinition};
use crate::protocol::SwarmMemberRuntime;
use crate::provider::{EventStream, Provider};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Field {
    Requests,
    Runtime,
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

const FIELDS: [Field; 6] = [
    Field::Requests,
    Field::Runtime,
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
        Field::Cost => "cost_usd_milli",
        Field::Context => "context_tokens",
        Field::Agents | Field::Depth => unreachable!("{field:?} is a spawn right"),
    }
}

fn limit_name(field: Field) -> &'static str {
    match field {
        Field::Requests => "limit: requests",
        Field::Runtime => "limit: runtime",
        Field::Cost => "limit: cost",
        Field::Context => "limit: context",
        Field::Agents | Field::Depth => unreachable!("{field:?} is a spawn right"),
    }
}

fn limit_of(limits: &SpawnLimits, field: Field) -> Option<u64> {
    match field {
        Field::Requests => limits.requests.map(u64::from),
        Field::Runtime => limits.runtime_secs,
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
        None,
        &prepared,
    )
    .await
}

/// The persisted grant, restored from disk, and the worker's first turn.
async fn first_turn(grant: SpawnGrant) -> (SpawnLimits, Result<String>, usize) {
    let calls = Arc::new(AtomicUsize::new(0));
    let provider: Arc<dyn Provider> = Arc::new(CountingProvider(Arc::clone(&calls)));
    let registry = crate::tool::Registry::new(provider.clone()).await;
    let mut worker = crate::agent::Agent::new(provider, registry);
    let persisted: SpawnGrant =
        serde_json::from_str(&serde_json::to_string(&grant).unwrap()).unwrap();
    worker
        .prepare_swarm_worker(
            None,
            None,
            crate::session::SwarmWorkerSetup {
                approval: None,
                speed: jcode_message_types::WorkerSpeedStatus {
                    requested: Default::default(),
                    effective: Default::default(),
                    reason: None,
                },
                speed_selection: None,
                profile: None,
                grant: Some(persisted),
            },
        )
        .unwrap();
    let id = worker.session_id().to_owned();
    worker.restore_session(&id).unwrap();
    let restored = Session::load(&id)
        .unwrap()
        .spawn_grant()
        .map(|grant| grant.limits)
        .unwrap_or_default();
    let turn = worker.run_once_capture("go").await;
    (restored, turn, calls.load(Ordering::SeqCst))
}

fn retryable(message: &str) -> bool {
    GrantError::RETRYABLE_MARKERS
        .iter()
        .any(|marker| message.contains(marker))
}

#[tokio::test]
async fn every_limit_keeps_omitted_zero_and_positive_apart_from_config_to_first_request() {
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
        Value::Omitted => None,
        Value::Zero => Some(0),
        Value::Positive => Some(positive(field)),
    };
    let granted = limit_of(&grant.limits, field);
    if granted != expected {
        return Some(format!("granted {granted:?}, expected {expected:?}"));
    }
    let (restored, turn, calls) = first_turn(grant).await;
    if limit_of(&restored, field) != expected {
        return Some(format!("restored {:?}", limit_of(&restored, field)));
    }
    match (value, turn) {
        (Value::Zero, Ok(_)) => Some(format!("zero allowed a turn ({calls} requests)")),
        (Value::Zero, Err(error)) if !format!("{error:#}").contains(limit_name(field)) => {
            Some(format!("zero refused for another reason: {error:#}"))
        }
        (Value::Zero, Err(_)) if calls > 0 => Some(format!("zero sent {calls} requests")),
        (Value::Zero, Err(_)) => None,
        (_, Err(error)) => Some(format!("turn failed: {error:#}")),
        (_, Ok(_)) if calls != 1 => Some(format!("{calls} requests")),
        (_, Ok(_)) => None,
    }
}
