//! A worker's runtime is one native meter that advances only while a turn runs.

use crate::message::{Message, StreamEvent, ToolDefinition};
use crate::provider::{EventStream, Provider};
use jcode_base::worker_budget;
use jcode_session_types::{SpawnGrant, SpawnLimits};
use std::sync::{Arc, Mutex};

/// Answers one turn, noting what the meter said while the turn was running.
#[derive(Clone, Default)]
struct ObservingProvider {
    session: Arc<Mutex<Option<String>>>,
    seen: Arc<Mutex<Vec<Option<worker_budget::RuntimeUse>>>>,
}

#[async_trait::async_trait]
impl Provider for ObservingProvider {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<EventStream> {
        let session = self.session.lock().unwrap().clone().expect("session id");
        self.seen
            .lock()
            .unwrap()
            .push(worker_budget::runtime_use(&session).unwrap());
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

fn grant(runtime_secs: u64) -> SpawnGrant {
    SpawnGrant {
        limits: SpawnLimits {
            runtime_secs: Some(runtime_secs),
            ..Default::default()
        },
        ..Default::default()
    }
}

async fn worker_with(
    provider: &ObservingProvider,
    grant: Option<SpawnGrant>,
) -> (crate::agent::Agent, String) {
    let dyn_provider: Arc<dyn Provider> = Arc::new(provider.clone());
    let registry = crate::tool::Registry::new(dyn_provider.clone()).await;
    let mut worker = crate::agent::Agent::new(dyn_provider, registry);
    let id = worker.session_id().to_owned();
    *provider.session.lock().unwrap() = Some(id.clone());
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
                grant,
            },
        )
        .unwrap();
    worker.restore_session(&id).unwrap();
    (worker, id)
}

/// The meter counts the turn and nothing around it.
#[tokio::test]
async fn runtime_advances_only_while_a_turn_runs() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let provider = ObservingProvider::default();
    let grant = grant(600);
    let (mut worker, id) = worker_with(&provider, Some(grant.clone())).await;
    worker_budget::register_spawn(&id, Some(&grant)).unwrap();
    assert!(!worker_budget::runtime_use(&id).unwrap().unwrap().running);

    worker.run_once_capture("go").await.unwrap();

    let seen = provider.seen.lock().unwrap().clone();
    assert!(
        seen.iter().flatten().all(|runtime| runtime.running),
        "the meter runs while the provider is called: {seen:?}"
    );
    assert!(!seen.is_empty());
    assert!(
        !worker_budget::runtime_use(&id).unwrap().unwrap().running,
        "the meter stops when the turn ends"
    );
}

/// A session from before the ledger used wall time from its creation. It joins
/// the native meter, so it can be granted more time like any other worker.
#[tokio::test]
async fn a_session_from_before_the_ledger_joins_the_native_meter() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let provider = ObservingProvider::default();
    let (mut worker, id) = worker_with(&provider, Some(grant(600))).await;
    assert_eq!(worker_budget::runtime_use(&id).unwrap(), None);

    worker.run_once_capture("go").await.unwrap();

    let runtime = worker_budget::runtime_use(&id)
        .unwrap()
        .expect("the turn adopted the session into the ledger");
    assert_eq!(runtime.limit_secs, Some(600));
    assert!(!runtime.running);
    let seen = provider.seen.lock().unwrap().clone();
    assert!(
        !seen.is_empty()
            && seen
                .iter()
                .all(|runtime| runtime.is_some_and(|r| r.running))
    );
}

/// A worker that only has the default budget carries no limits on its session.
/// The ledger alone says it is metered.
#[tokio::test]
async fn a_worker_with_only_a_default_budget_is_metered() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let provider = ObservingProvider::default();
    let mut default_budget = grant(600);
    default_budget.budget_only = true;
    let (mut worker, id) = worker_with(&provider, default_budget.persisted_policy()).await;
    worker_budget::register_spawn(&id, Some(&default_budget)).unwrap();
    assert_eq!(
        crate::session::Session::load(&id).unwrap().spawn_limits(),
        None
    );

    worker.run_once_capture("go").await.unwrap();

    let seen = provider.seen.lock().unwrap().clone();
    assert!(
        !seen.is_empty()
            && seen
                .iter()
                .all(|runtime| runtime.is_some_and(|r| r.running))
    );
    assert!(!worker_budget::runtime_use(&id).unwrap().unwrap().running);
}

/// The owner can add a runtime limit while a turn runs, so a worker whose
/// runtime is unlimited when the turn starts is metered from the start.
#[tokio::test]
async fn a_worker_with_unlimited_runtime_is_metered_for_a_later_limit() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let provider = ObservingProvider::default();
    let tool_calls_only = SpawnGrant {
        limits: SpawnLimits {
            tool_calls: Some(50),
            ..Default::default()
        },
        ..Default::default()
    };
    let (mut worker, id) = worker_with(&provider, None).await;
    worker_budget::register_spawn(&id, Some(&tool_calls_only)).unwrap();
    assert_eq!(
        worker_budget::runtime_use(&id).unwrap().unwrap().limit_secs,
        None
    );

    worker.run_once_capture("go").await.unwrap();

    let seen = provider.seen.lock().unwrap().clone();
    assert!(
        !seen.is_empty()
            && seen
                .iter()
                .all(|runtime| runtime.is_some_and(|r| r.running))
    );
}
