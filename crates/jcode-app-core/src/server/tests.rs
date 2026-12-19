#![cfg_attr(test, allow(clippy::await_holding_lock))]

use super::{
    FileAccess, Server, SessionInterruptQueues, SwarmMember, dispatch_background_task_completion,
    file_activity_scope_label, persist_swarm_state_snapshot, remove_session_entry,
};
use crate::agent::Agent;
use crate::bus::{
    BackgroundTaskCompleted, BackgroundTaskProgress, BackgroundTaskProgressEvent,
    BackgroundTaskProgressKind, BackgroundTaskProgressSource, BackgroundTaskStatus, FileOp,
    FileTouch,
};
use crate::message::{Message, Role, StreamEvent, ToolDefinition};
use crate::protocol::{NotificationType, ServerEvent};
use crate::provider::{EventStream, Provider};
use crate::tool::Registry;
use crate::tool::selfdev::ReloadContext;
use anyhow::Result;
use async_trait::async_trait;
use std::collections::HashMap;
use std::ffi::OsString;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock, broadcast, mpsc};
use tokio::time::timeout;

fn unwrap_test_turn_event(mut event: ServerEvent) -> ServerEvent {
    while let ServerEvent::TurnEvent { event: inner, .. } = event {
        event = *inner;
    }
    event
}

struct EnvGuard {
    prev_home: Option<OsString>,
    prev_runtime_dir: Option<OsString>,
    prev_socket: Option<OsString>,
}

pub(super) struct ScopedEnvVar {
    key: &'static str,
    prev: Option<OsString>,
}

fn file_access_with_summary(summary: Option<&str>) -> FileAccess {
    FileAccess {
        session_id: "session-peer".to_string(),
        op: FileOp::Edit,
        timestamp: Instant::now(),
        absolute_time: std::time::SystemTime::now(),
        intent: None,
        summary: summary.map(str::to_string),
        detail: None,
        added: 0,
        removed: 0,
    }
}

fn file_touch_with_summary(summary: Option<&str>) -> FileTouch {
    FileTouch {
        session_id: "session-current".to_string(),
        path: std::path::PathBuf::from("src/lib.rs"),
        op: FileOp::Edit,
        intent: None,
        summary: summary.map(str::to_string),
        detail: None,
        added: 0,
        removed: 0,
    }
}

#[test]
fn file_activity_scope_label_classifies_overlap() {
    let previous = file_access_with_summary(Some("edited lines 10-20"));
    let current = file_touch_with_summary(Some("edited lines 18-25"));
    assert_eq!(
        file_activity_scope_label(&previous, &current),
        "overlapping lines"
    );

    let current = file_touch_with_summary(Some("edited lines 30-40"));
    assert_eq!(
        file_activity_scope_label(&previous, &current),
        "same file, non-overlapping lines"
    );

    let current = file_touch_with_summary(None);
    assert_eq!(file_activity_scope_label(&previous, &current), "same file");
}

#[tokio::test]
async fn session_env_live_updates_cannot_recreate_destroyed_sessions() {
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::tempdir().expect("create temporary JCODE_HOME");
    let _home_guard = ScopedEnvVar::set("JCODE_HOME", home.path());
    let sid = "session-env-live-update-cleanup";
    let agent = test_agent(Arc::new(StreamingMockProvider::default())).await;
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(sid.to_owned(), agent.clone())]),
    ));
    let env = HashMap::from([("SESSION_SECRET".into(), "original".into())]);
    super::set_live_session_env(&sessions, sid, env.clone())
        .await
        .unwrap();
    assert_eq!(crate::session_env::session_env(sid), env);
    let (update, removed) = tokio::join!(
        super::set_live_session_env(&sessions, sid, env.clone()),
        remove_session_entry(&sessions, sid),
    );
    let _ = update;
    assert!(Arc::ptr_eq(&removed.unwrap(), &agent));
    assert!(crate::session_env::session_env(sid).is_empty());
    assert!(
        super::set_live_session_env(&sessions, sid, env)
            .await
            .is_err()
    );
    assert!(crate::session_env::session_env(sid).is_empty());
}

#[tokio::test]
async fn removing_server_session_clears_active_pid_marker() {
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::tempdir().expect("create temporary JCODE_HOME");
    let _home_guard = ScopedEnvVar::set("JCODE_HOME", home.path());
    let session_id = "session_marker_cleanup_test";
    crate::storage::register_active_pid(session_id, std::process::id());
    crate::session_env::set_session_env(
        session_id,
        HashMap::from([("LIFECYCLE_SECRET".into(), "cleanup-value".into())]),
    )
    .unwrap();

    let agent = test_agent(Arc::new(StreamingMockProvider::default())).await;
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.to_string(), agent.clone())]),
    ));
    let removed = remove_session_entry(&sessions, session_id).await;

    assert!(Arc::ptr_eq(&removed.unwrap(), &agent));
    assert!(crate::session_env::session_env(session_id).is_empty());
    assert!(!sessions.contains(session_id).await);
    assert!(
        !crate::storage::active_session_ids()
            .iter()
            .any(|id| id == session_id),
        "removing a live server session must also remove its presence marker"
    );
}

#[tokio::test]
async fn removing_server_session_preserves_successor_daemon_presence() {
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home_guard = ScopedEnvVar::set("JCODE_HOME", home.path());
    let agent = test_agent(Arc::new(StreamingMockProvider::default())).await;
    let id = agent.lock().await.session_id().to_owned();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(id.clone(), agent)]),
    ));
    crate::storage::register_active_pid(&id, std::process::id() + 1);
    assert!(remove_session_entry(&sessions, &id).await.is_some());
    assert!(super::another_daemon_owns_session(&id));
}

#[test]
fn private_server_retention_uses_a_smaller_debounced_budget() {
    let _lock = crate::storage::lock_test_env();
    let _threshold = jcode_env::EnvVarGuard::remove("JCODE_HEAP_RETENTION_TRIM_MB");
    let private = super::heap_retention_policy(true).unwrap();
    assert_eq!(private.threshold_bytes, 8 * 1024 * 1024);
    assert_eq!(private.check_interval, Duration::from_secs(20));
    assert_eq!(private.debounce, Duration::from_secs(15));

    let shared = super::heap_retention_policy(false).unwrap();
    assert_eq!(
        shared.threshold_bytes,
        crate::process_memory::DEFAULT_RETENTION_TRIM_THRESHOLD_BYTES
    );
    assert_eq!(shared.check_interval, Duration::from_secs(120));
    assert_eq!(shared.debounce, Duration::from_secs(60));
}

#[test]
fn private_server_retention_honors_explicit_thresholds_and_opt_out() {
    let _lock = crate::storage::lock_test_env();
    for temporary in [true, false] {
        for mb in [2, 64, 128] {
            let _threshold =
                jcode_env::EnvVarGuard::set("JCODE_HEAP_RETENTION_TRIM_MB", mb.to_string());
            let policy = super::heap_retention_policy(temporary).unwrap();
            assert_eq!(policy.threshold_bytes, mb * 1024 * 1024);
        }
        let _disabled = jcode_env::EnvVarGuard::set("JCODE_HEAP_RETENTION_TRIM_MB", "0");
        assert!(super::heap_retention_policy(temporary).is_none());
    }
}

#[test]
fn configured_server_name_normalizes_operator_labels() {
    assert_eq!(
        super::normalize_configured_server_name(" Mount Cloud/Fabian ").as_deref(),
        Some("mount-cloud-fabian")
    );
    assert_eq!(
        super::normalize_configured_server_name("john@example.com").as_deref(),
        Some("john-example.com")
    );
    assert_eq!(super::normalize_configured_server_name(" 🫥 "), None);
}

#[test]
fn server_identity_uses_configured_name() {
    let _guard = crate::storage::lock_test_env();
    let _server_name_guard = ScopedEnvVar::set("JCODE_SERVER_NAME", "env-name");
    let _server_display_name_guard = ScopedEnvVar::set("JCODE_SERVER_DISPLAY_NAME", "display-name");

    let server = Server::new_with_name(
        Arc::new(StreamingMockProvider::default()),
        Some("Mount Cloud/Fabian".to_string()),
    );

    assert_eq!(server.identity().name, "mount-cloud-fabian");
    assert!(
        server
            .identity()
            .id
            .starts_with("server_mount-cloud-fabian_")
    );
}

#[test]
fn server_identity_reads_name_from_env() {
    let _guard = crate::storage::lock_test_env();
    let _server_name_guard = ScopedEnvVar::set("JCODE_SERVER_NAME", "mount-cloud/john");
    let _server_display_name_guard = ScopedEnvVar::set("JCODE_SERVER_DISPLAY_NAME", "ignored");

    let server = Server::new_with_name(Arc::new(StreamingMockProvider::default()), None);

    assert_eq!(server.identity().name, "mount-cloud-john");
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        if let Some(value) = &self.prev_home {
            crate::env::set_var("JCODE_HOME", value);
        } else {
            crate::env::remove_var("JCODE_HOME");
        }
        if let Some(value) = &self.prev_runtime_dir {
            crate::env::set_var("JCODE_RUNTIME_DIR", value);
        } else {
            crate::env::remove_var("JCODE_RUNTIME_DIR");
        }
        if let Some(value) = &self.prev_socket {
            crate::env::set_var("JCODE_SOCKET", value);
        } else {
            crate::env::remove_var("JCODE_SOCKET");
        }
    }
}

impl ScopedEnvVar {
    pub(super) fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let prev = jcode_env::var_os(key);
        crate::env::set_var(key, value);
        // Config is cached with a recheck interval; config-backed env vars
        // such as JCODE_WAKE_MODE must be observed immediately.
        crate::config::invalidate_config_cache();
        Self { key, prev }
    }
}

impl Drop for ScopedEnvVar {
    fn drop(&mut self) {
        if let Some(value) = &self.prev {
            crate::env::set_var(self.key, value);
        } else {
            crate::env::remove_var(self.key);
        }
        crate::config::invalidate_config_cache();
    }
}

fn configure_test_env(root: &tempfile::TempDir) -> EnvGuard {
    let prev_home = jcode_env::var_os("JCODE_HOME");
    let prev_runtime_dir = jcode_env::var_os("JCODE_RUNTIME_DIR");
    let prev_socket = jcode_env::var_os("JCODE_SOCKET");
    let home_dir = root.path().join("home");
    let runtime_dir = root.path().join("runtime");
    std::fs::create_dir_all(&home_dir).expect("create home dir");
    std::fs::create_dir_all(&runtime_dir).expect("create runtime dir");
    crate::env::set_var("JCODE_HOME", &home_dir);
    crate::env::set_var("JCODE_RUNTIME_DIR", &runtime_dir);
    crate::env::remove_var("JCODE_SOCKET");
    EnvGuard {
        prev_home,
        prev_runtime_dir,
        prev_socket,
    }
}

/// Mark this process as the continuation of a reload exec, which keeps the pid.
fn simulate_reload_exec() {
    crate::reload_state::write_reload_state(
        "reload-test",
        "new-build",
        crate::reload_state::ReloadPhase::SocketReady,
        None,
    );
}

#[derive(Default, Clone)]
pub(super) struct StreamingMockProvider {
    responses: Arc<StdMutex<Vec<Vec<StreamEvent>>>>,
}

impl StreamingMockProvider {
    fn queue_response(&self, response: Vec<StreamEvent>) {
        self.responses
            .lock()
            .expect("streaming mock response queue lock")
            .push(response);
    }
}

#[async_trait]
impl Provider for StreamingMockProvider {
    async fn complete(
        &self,
        _messages: &[Message],
        _tools: &[ToolDefinition],
        _system: &str,
        _resume_session_id: Option<&str>,
    ) -> Result<EventStream> {
        let response = self
            .responses
            .lock()
            .expect("streaming mock response queue lock")
            .remove(0);
        Ok(Box::pin(tokio_stream::iter(response.into_iter().map(Ok))))
    }

    fn name(&self) -> &str {
        "test"
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

async fn test_agent(provider: Arc<dyn Provider>) -> Arc<Mutex<Agent>> {
    let registry = Registry::new(provider.clone()).await;
    Arc::new(Mutex::new(Agent::new(provider, registry)))
}

#[allow(clippy::type_complexity)]
fn empty_swarm_status_state() -> (
    Arc<RwLock<HashMap<String, std::collections::HashSet<String>>>>,
    Arc<RwLock<std::collections::VecDeque<super::SwarmEvent>>>,
    Arc<std::sync::atomic::AtomicU64>,
    broadcast::Sender<super::SwarmEvent>,
) {
    let (swarm_event_tx, _) = broadcast::channel(16);
    (
        Arc::new(RwLock::new(HashMap::new())),
        Arc::new(RwLock::new(std::collections::VecDeque::new())),
        Arc::new(std::sync::atomic::AtomicU64::new(0)),
        swarm_event_tx,
    )
}

fn attached_swarm_member(
    session_id: &str,
    event_tx: mpsc::UnboundedSender<ServerEvent>,
) -> SwarmMember {
    SwarmMember {
        session_id: session_id.to_string(),
        event_tx,
        event_txs: HashMap::new(),
        working_dir: None,
        swarm_id: None,
        swarm_enabled: false,
        status: "ready".to_string(),
        detail: None,
        friendly_name: Some("otter".to_string()),
        report_back_to_session_id: None,
        latest_completion_report: None,
        role: "agent".to_string(),
        joined_at: Instant::now(),
        last_status_change: Instant::now(),
        is_headless: false,
        output_tail: None,
        todo_progress: None,
        todo_items: Vec::new(),
        runtime: crate::protocol::SwarmMemberRuntime::default(),
        task_label: None,
    }
}

fn persisted_headless_member(
    session_id: &str,
    swarm_id: &str,
    status: &str,
    detail: &str,
) -> SwarmMember {
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    SwarmMember {
        session_id: session_id.to_string(),
        event_tx,
        event_txs: HashMap::new(),
        working_dir: None,
        swarm_id: Some(swarm_id.to_string()),
        swarm_enabled: true,
        status: status.to_string(),
        detail: Some(detail.to_string()),
        friendly_name: Some(session_id.to_string()),
        report_back_to_session_id: None,
        latest_completion_report: None,
        role: "agent".to_string(),
        joined_at: Instant::now(),
        last_status_change: Instant::now(),
        is_headless: true,
        output_tail: None,
        todo_progress: None,
        todo_items: Vec::new(),
        runtime: crate::protocol::SwarmMemberRuntime::default(),
        task_label: None,
    }
}

#[tokio::test]
async fn swarm_worker_report_reaches_idle_busy_and_reattached_root() {
    let _env_lock = crate::storage::lock_test_env();
    for (busy, detached) in [(false, false), (true, false), (false, true)] {
        let provider = Arc::new(StreamingMockProvider::default());
        provider.queue_response(vec![
            StreamEvent::TextDelta("Assigning the next chunk.".into()),
            StreamEvent::MessageEnd { stop_reason: None },
        ]);
        let agent = test_agent(provider).await;
        let session_id = agent.lock().await.session_id().to_string();
        let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
            HashMap::from([(session_id.clone(), agent.clone())]),
        ));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut member = attached_swarm_member(&session_id, tx.clone());
        if detached {
            let (closed_tx, _) = mpsc::unbounded_channel();
            member.event_tx = closed_tx;
            member.status = "stopped".into();
            member.detail = Some("client not attached after server restart".into());
        }
        let members = Arc::new(RwLock::new(HashMap::from([(session_id.clone(), member)])));
        let (swarms, history, counter, events) = empty_swarm_status_state();
        let report = crate::bus::SwarmWorkerReported {
            session_id: session_id.clone(),
            worker_session_id: "finished-worker".into(),
            notification: "Worker finished parser tests and is ready for more.".into(),
            meta: None,
        };
        let reservation = if busy { Some(agent.lock().await) } else { None };
        super::background_tasks::dispatch_swarm_worker_report(
            &report,
            &sessions,
            super::live_turn::LiveTurnSwarmContext::new(
                &members, &swarms, &history, &counter, &events,
            ),
        )
        .await;
        if busy || detached {
            assert!(rx.try_recv().is_err(), "root cannot consume its report yet");
        }
        drop(reservation);
        if detached {
            super::register_session_event_sender(&members, &session_id, "reattached", tx).await;
        }
        timeout(Duration::from_secs(5), async {
            while let Some(event) = rx.recv().await {
                if matches!(unwrap_test_turn_event(event), ServerEvent::Done { .. }) {
                    return;
                }
            }
            panic!("event stream closed before the report turn finished");
        })
        .await
        .expect("spawner should wake and finish a real tracked turn");
        let guard = agent.lock().await;
        assert_eq!(guard.iter_messages().filter(|message| {
            message.content.iter().any(|block| matches!(block,
                crate::message::ContentBlock::Text { text, .. } if text.contains(&report.notification)))
        }).count(), 1, "worker report must reach model context once, not just UI");
    }
}

fn worker_report_text(name: &str, report: &str) -> String {
    format!(
        "Agent {name} finished their work and is ready for more.\n\nLane plan: Phase 1 · {name}: 1/1 completed\n\nFinal response:\n{report}"
    )
}

fn report_meta(
    worker: &str,
    at: u64,
    outcome: crate::bus::WorkerOutcome,
    has_report: bool,
) -> crate::bus::WorkerReportMeta {
    crate::bus::WorkerReportMeta {
        worker_session_id: worker.into(),
        reported_at_ms: at,
        outcome,
        has_report,
        lane_open: false,
    }
}

fn ready_report(worker: &str, at: u64, text: &str) -> (crate::bus::WorkerReportMeta, String) {
    (
        report_meta(worker, at, crate::bus::WorkerOutcome::Ready, true),
        worker_report_text(worker, text),
    )
}

fn status_only_report(worker: &str, at: u64) -> (crate::bus::WorkerReportMeta, String) {
    (
        report_meta(worker, at, crate::bus::WorkerOutcome::Ready, false),
        worker_report_text(worker, "No report captured."),
    )
}

fn crashed_report(worker: &str, at: u64) -> (crate::bus::WorkerReportMeta, String) {
    (
        report_meta(worker, at, crate::bus::WorkerOutcome::Crashed, false),
        format!("Agent {worker} crashed while working.\n\nFinal response:\nNo report captured."),
    )
}

fn todo_with_status(status: &str) -> crate::todo::TodoItem {
    crate::todo::TodoItem {
        content: "Ship it".into(),
        status: status.into(),
        priority: "high".into(),
        id: "ship".into(),
        ..Default::default()
    }
}

struct ReplayedReports {
    rows: Vec<String>,
    replies: usize,
}

/// Replays queued worker-report wakes against an idle owner, then delivers
/// the same reports again the way a retry or a restart would.
async fn replay_queued_reports(
    todos: &[crate::todo::TodoItem],
    reports: &[(crate::bus::WorkerReportMeta, String)],
) -> ReplayedReports {
    let _env_lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().expect("create temporary JCODE_HOME");
    let _home_guard = ScopedEnvVar::set("JCODE_HOME", home.path());
    let provider = Arc::new(StreamingMockProvider::default());
    for _ in 0..reports.len() * 2 {
        provider.queue_response(vec![
            StreamEvent::TextDelta("Integrated.".into()),
            StreamEvent::MessageEnd { stop_reason: None },
        ]);
    }
    let agent = test_agent(provider).await;
    let session_id = agent.lock().await.session_id().to_string();
    crate::todo::save_todos(&session_id, todos).unwrap();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.clone(), agent.clone())]),
    ));
    let (tx, _rx) = mpsc::unbounded_channel();
    let members = Arc::new(RwLock::new(HashMap::from([(
        session_id.clone(),
        attached_swarm_member(&session_id, tx),
    )])));
    let (swarms, history, counter, events) = empty_swarm_status_state();
    let swarm = || {
        super::live_turn::LiveTurnSwarmContext::new(&members, &swarms, &history, &counter, &events)
    };
    for (meta, message) in reports {
        crate::wake_store::DeferredWake {
            session_id: session_id.clone(),
            input: crate::wake_store::WakeInput {
                message: message.clone(),
                images: Vec::new(),
                system_reminder: Some(crate::comm_format::WORKER_REPORTED_GUIDANCE.into()),
                display_role: Some(crate::session::StoredDisplayRole::AutomaticWake(
                    jcode_session_types::WakeKind::WorkerReported.into(),
                )),
                status_detail: None,
                report: Some(meta.clone()),
            },
        }
        .persist(&meta.delivery_id())
        .unwrap();
    }
    for (meta, _) in reports {
        super::live_turn::deferred_wake::resume_wake(&meta.delivery_id(), &sessions, swarm())
            .unwrap();
    }
    let retired = || async {
        timeout(Duration::from_secs(10), async {
            while reports.iter().any(|(meta, _)| {
                crate::wake_store::wake_path(&meta.delivery_id())
                    .unwrap()
                    .exists()
            }) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("every queued worker report must be retired");
        // A late duplicate turn would still be running; give it time to appear.
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    retired().await;
    let before = count_replies(&agent).await;
    for (meta, message) in reports {
        super::background_tasks::dispatch_swarm_worker_report(
            &crate::bus::SwarmWorkerReported {
                session_id: session_id.clone(),
                worker_session_id: meta.worker_session_id.clone(),
                notification: message.clone(),
                meta: Some(meta.clone()),
            },
            &sessions,
            swarm(),
        )
        .await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        count_replies(&agent).await,
        before,
        "a replayed report must not start another turn"
    );
    let guard = agent.lock().await;
    let rows = guard
        .iter_messages()
        .filter(|message| message.role == Role::User)
        .flat_map(|message| {
            message.content.iter().filter_map(|block| match block {
                crate::message::ContentBlock::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
        })
        .filter(|text| text.starts_with("Agent "))
        .collect();
    ReplayedReports {
        rows,
        replies: before,
    }
}

async fn count_replies(agent: &Arc<Mutex<Agent>>) -> usize {
    agent
        .lock()
        .await
        .iter_messages()
        .filter(|message| message.role == Role::Assistant)
        .count()
}

#[tokio::test]
async fn queued_reports_for_open_plan_share_one_turn_and_each_keep_their_row() {
    let markdown = "Findings\n\n---\n\nSecond section";
    let reports = [
        ready_report("fish", 1, "first fix"),
        ready_report("fox", 2, markdown),
        ready_report("hamster", 3, "third fix"),
    ];
    let replayed = replay_queued_reports(&[todo_with_status("in_progress")], &reports).await;
    assert_eq!(replayed.replies, 1, "open work answers once");
    assert_eq!(replayed.rows.len(), 3, "{:#?}", replayed.rows);
    assert!(replayed.rows.iter().any(|row| row.ends_with(markdown)));
}

#[tokio::test]
async fn closed_plan_still_answers_a_report_with_findings_but_not_a_status_ping() {
    let todos = [todo_with_status("completed")];
    let reports = [
        status_only_report("fish", 1),
        ready_report("shrimp", 2, "**ISSUES** one blocking defect"),
        status_only_report("fox", 3),
    ];
    let replayed = replay_queued_reports(&todos, &reports).await;
    assert_eq!(replayed.replies, 1, "the review with findings is read");
    assert_eq!(replayed.rows.len(), 3);

    let quiet = replay_queued_reports(&todos, &[status_only_report("fish", 4)]).await;
    assert_eq!((quiet.replies, quiet.rows.len()), (0, 1));

    let crashed = replay_queued_reports(&todos, &[crashed_report("otter", 5)]).await;
    assert_eq!((crashed.replies, crashed.rows.len()), (1, 1));
}

/// The frog incident: eleven different, non-empty reports from three workers,
/// each finished long before the owner's final answer, sat in the wake queue
/// while the owner worked one long turn. They must reach that turn at its safe
/// points, in generation order, and leave nothing to answer after its final.
#[tokio::test]
async fn reports_finished_during_a_long_turn_join_that_turn_instead_of_following_it() {
    let _env_lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().expect("create temporary JCODE_HOME");
    let _home_guard = ScopedEnvVar::set("JCODE_HOME", home.path());
    let provider = Arc::new(StreamingMockProvider::default());
    for _ in 0..11 {
        provider.queue_response(vec![
            StreamEvent::TextDelta("Duplicate answer.".into()),
            StreamEvent::MessageEnd { stop_reason: None },
        ]);
    }
    let agent = test_agent(provider).await;
    let (session_id, queue) = {
        let guard = agent.lock().await;
        (guard.session_id().to_string(), guard.soft_interrupt_queue())
    };
    crate::todo::save_todos(&session_id, &[todo_with_status("in_progress")]).unwrap();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.clone(), agent.clone())]),
    ));
    let (tx, _rx) = mpsc::unbounded_channel();
    let members = Arc::new(RwLock::new(HashMap::from([(
        session_id.clone(),
        attached_swarm_member(&session_id, tx),
    )])));
    let (swarms, history, counter, events) = empty_swarm_status_state();
    // (worker, finished at, length of its final response), as in the incident.
    let finished = [
        ("fox", 1, 905),
        ("fox", 2, 200),
        ("fox", 3, 408),
        ("hamster", 4, 154),
        ("fox", 5, 244),
        ("hamster", 6, 567),
        ("hamster", 7, 511),
        ("hamster", 8, 375),
        ("fish", 9, 300),
        ("fish", 10, 401),
        ("fish", 11, 26),
    ];
    let reports: Vec<_> = finished
        .iter()
        .map(|(worker, at, len)| ready_report(worker, *at, &"x".repeat(*len)))
        .collect();
    for (meta, message) in &reports {
        crate::wake_store::DeferredWake {
            session_id: session_id.clone(),
            input: crate::wake_store::WakeInput {
                message: message.clone(),
                images: Vec::new(),
                system_reminder: Some(crate::comm_format::WORKER_REPORTED_GUIDANCE.into()),
                display_role: Some(crate::session::StoredDisplayRole::AutomaticWake(
                    jcode_session_types::WakeKind::WorkerReported.into(),
                )),
                status_detail: None,
                report: Some(meta.clone()),
            },
        }
        .persist(&meta.delivery_id())
        .unwrap();
    }
    // The owner is mid-turn: the agent is reserved and its queue is bound.
    let turn = agent.clone().lock_owned().await;
    let _active = crate::turn_cancel_registry::register_active_turn(
        &session_id,
        jcode_agent_runtime::InterruptSignal::new(),
    );
    crate::incoming_message::bind(&session_id, &queue);
    for (meta, _) in &reports {
        super::live_turn::deferred_wake::resume_wake(
            &meta.delivery_id(),
            &sessions,
            super::live_turn::LiveTurnSwarmContext::new(
                &members, &swarms, &history, &counter, &events,
            ),
        )
        .unwrap();
    }
    timeout(Duration::from_secs(10), async {
        while queue.lock().unwrap().len() < reports.len() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("every finished report must be offered to the running turn");
    {
        let queued = queue.lock().unwrap();
        for (meta, message) in &reports {
            let id = meta.delivery_id();
            let item = queued
                .iter()
                .find(|item| item.client_id.as_deref() == Some(id.as_str()))
                .expect("queued under its report identity");
            assert_eq!(&item.content, message);
        }
    }
    // The turn drains its safe points, writing each report with its receipt,
    // then ends with its final answer.
    let mut turn = turn;
    for (meta, message) in &reports {
        turn.record_worker_report(message, &meta.delivery_id())
            .unwrap();
    }
    queue.lock().unwrap().clear();
    drop(turn);
    timeout(Duration::from_secs(10), async {
        while reports.iter().any(|(meta, _)| {
            crate::wake_store::wake_path(&meta.delivery_id())
                .unwrap()
                .exists()
        }) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("consumed reports must retire their wake files");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        count_replies(&agent).await,
        0,
        "nothing finished before the final answer may start another turn"
    );
}

/// The real drain, not a simulation: a report already offered to the owner's
/// queue is taken by the running turn at its own safe point, and the queued
/// wake then retires on that receipt without opening a second turn.
#[tokio::test]
async fn running_turn_drains_an_offered_report_and_the_wake_does_not_follow_it() {
    let _env_lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().expect("create temporary JCODE_HOME");
    let _home_guard = ScopedEnvVar::set("JCODE_HOME", home.path());
    let provider = Arc::new(StreamingMockProvider::default());
    for _ in 0..4 {
        provider.queue_response(vec![
            StreamEvent::TextDelta("Answer.".into()),
            StreamEvent::MessageEnd { stop_reason: None },
        ]);
    }
    let agent = test_agent(provider).await;
    let (session_id, queue) = {
        let guard = agent.lock().await;
        (guard.session_id().to_string(), guard.soft_interrupt_queue())
    };
    crate::todo::save_todos(&session_id, &[todo_with_status("in_progress")]).unwrap();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.clone(), agent.clone())]),
    ));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let members = Arc::new(RwLock::new(HashMap::from([(
        session_id.clone(),
        attached_swarm_member(&session_id, tx),
    )])));
    let (swarms, history, counter, events) = empty_swarm_status_state();
    let swarm = || {
        super::live_turn::LiveTurnSwarmContext::new(&members, &swarms, &history, &counter, &events)
    };
    let (meta, message) = ready_report("fox", 7, "found a regression");
    let id = meta.delivery_id();
    crate::wake_store::DeferredWake {
        session_id: session_id.clone(),
        input: crate::wake_store::WakeInput {
            message: message.clone(),
            images: Vec::new(),
            system_reminder: None,
            display_role: Some(crate::session::StoredDisplayRole::AutomaticWake(
                jcode_session_types::WakeKind::WorkerReported.into(),
            )),
            status_detail: None,
            report: Some(meta.clone()),
        },
    }
    .persist(&id)
    .unwrap();
    queue
        .lock()
        .unwrap()
        .push(crate::server::session_control::steering_message(
            message.clone(),
            Vec::new(),
            false,
            jcode_agent_runtime::SoftInterruptSource::AutomaticWake(
                jcode_session_types::WakeKind::WorkerReported,
            ),
            Some(id.clone()),
        ));
    crate::incoming_message::bind(&session_id, &queue);
    let turn = agent.clone().lock_owned().await;
    assert!(
        super::live_turn::spawn_tracked_live_turn_with_images(
            &session_id,
            turn,
            crate::wake_store::WakeInput {
                message: "Carry on.".into(),
                images: Vec::new(),
                system_reminder: None,
                display_role: None,
                status_detail: None,
                report: None,
            },
            swarm(),
        )
        .await
    );
    super::live_turn::deferred_wake::resume_wake(&id, &sessions, swarm()).unwrap();
    timeout(Duration::from_secs(10), async {
        while crate::wake_store::wake_path(&id).unwrap().exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the drained report must retire its wake");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let mut done = 0;
    while let Ok(event) = rx.try_recv() {
        if matches!(unwrap_test_turn_event(event), ServerEvent::Done { .. }) {
            done += 1;
        }
    }
    let guard = agent.lock().await;
    let receipt = format!("queued:{}", serde_json::to_string(&[&id]).unwrap());
    let rows = guard
        .iter_messages()
        .filter(|message| message.id == receipt)
        .count();
    assert_eq!(rows, 1, "the report is in the transcript exactly once");
    assert_eq!(done, 1, "one turn, none opened for the report after it");
}

#[tokio::test]
async fn swarm_worker_report_does_not_revive_cancelled_root() {
    let _env_lock = crate::storage::lock_test_env();
    let provider = Arc::new(StreamingMockProvider::default());
    let agent = test_agent(provider).await;
    let session_id = agent.lock().await.session_id().to_string();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.clone(), agent.clone())]),
    ));
    let (tx, mut rx) = mpsc::unbounded_channel();
    drop(crate::turn_activity::global().stop(&session_id).unwrap());
    let member = attached_swarm_member(&session_id, tx);
    let members = Arc::new(RwLock::new(HashMap::from([(session_id.clone(), member)])));
    let (swarms, history, counter, events) = empty_swarm_status_state();
    super::background_tasks::dispatch_swarm_worker_report(
        &crate::bus::SwarmWorkerReported {
            session_id: session_id.clone(),
            worker_session_id: "worker".into(),
            notification: "done".into(),
            meta: None,
        },
        &sessions,
        super::live_turn::LiveTurnSwarmContext::new(&members, &swarms, &history, &counter, &events),
    )
    .await;
    assert!(rx.try_recv().is_err());
    assert!(
        agent
            .lock()
            .await
            .soft_interrupt_queue()
            .lock()
            .unwrap()
            .is_empty()
    );
    assert_eq!(members.read().await[&session_id].status, "ready");
    crate::turn_activity::global().resume(&session_id).unwrap();
}

#[tokio::test]
async fn background_task_wake_runs_live_session_immediately_when_idle() {
    let _env_lock = crate::storage::lock_test_env();
    let provider = Arc::new(StreamingMockProvider::default());
    provider.queue_response(vec![
        StreamEvent::TextDelta("Build result processed.".to_string()),
        StreamEvent::MessageEnd { stop_reason: None },
    ]);
    let provider_dyn: Arc<dyn Provider> = provider.clone();
    let agent = test_agent(provider_dyn).await;
    let session_id = agent.lock().await.session_id().to_string();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.clone(), agent.clone())]),
    ));
    let soft_interrupt_queues: SessionInterruptQueues = Arc::new(RwLock::new(HashMap::new()));
    let (member_event_tx, mut member_event_rx) = mpsc::unbounded_channel();
    let swarm_members = Arc::new(RwLock::new(HashMap::from([(
        session_id.clone(),
        attached_swarm_member(&session_id, member_event_tx),
    )])));
    let task = BackgroundTaskCompleted {
        task_id: "bgwake".to_string(),
        tool_name: "selfdev-build".to_string(),
        display_name: None,
        session_id: session_id.clone(),
        status: BackgroundTaskStatus::Completed,
        exit_code: Some(0),
        output_preview: "done\n".to_string(),
        output_file: std::env::temp_dir().join("bgwake.output"),
        duration_secs: 1.4,
        notify: true,
        wake: true,
    };

    let (swarms_by_id, event_history, event_counter, swarm_event_tx) = empty_swarm_status_state();
    dispatch_background_task_completion(
        &task,
        &sessions,
        &soft_interrupt_queues,
        &swarm_members,
        &swarms_by_id,
        &event_history,
        &event_counter,
        &swarm_event_tx,
    )
    .await;

    let notification = timeout(Duration::from_secs(2), async {
        loop {
            match member_event_rx.recv().await.map(unwrap_test_turn_event) {
                Some(ServerEvent::Notification {
                    notification_type,
                    message,
                    ..
                }) => return (notification_type, message),
                Some(_) => continue,
                None => panic!("member stream closed before notification"),
            }
        }
    })
    .await
    .expect("background task notification should arrive promptly");

    match notification.0 {
        NotificationType::Message { scope, channel, .. } => {
            assert_eq!(scope.as_deref(), Some("background_task"));
            assert!(channel.is_none());
        }
        other => panic!("unexpected notification type: {other:?}"),
    }
    assert!(notification.1.contains("**Background task** `bgwake`"));

    let streamed = timeout(Duration::from_secs(2), async {
        loop {
            match member_event_rx.recv().await.map(unwrap_test_turn_event) {
                Some(ServerEvent::TextDelta { text })
                    if text.contains("Build result processed.") =>
                {
                    return text;
                }
                Some(_) => continue,
                None => panic!("member stream closed before wake ran"),
            }
        }
    })
    .await
    .expect("wake delivery should start streaming promptly");
    assert!(streamed.contains("Build result processed."));

    let guard = agent.lock().await;
    assert!(guard.iter_messages().any(|message| {
        message.role == Role::User
            && message
                .content_preview()
                .contains("**Background task** `bgwake`")
    }));
}

#[tokio::test]
async fn external_background_task_wake_emits_request_without_starting_turn() {
    let _env_lock = crate::storage::lock_test_env();
    let _wake_mode = ScopedEnvVar::set("JCODE_WAKE_MODE", "external");
    let provider = Arc::new(StreamingMockProvider::default());
    provider.queue_response(vec![
        StreamEvent::TextDelta("must not run".to_string()),
        StreamEvent::MessageEnd { stop_reason: None },
    ]);
    let provider_dyn: Arc<dyn Provider> = provider;
    let agent = test_agent(provider_dyn).await;
    let session_id = agent.lock().await.session_id().to_string();
    let initial_message_count = agent.lock().await.message_count();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.clone(), agent.clone())]),
    ));
    let soft_interrupt_queues: SessionInterruptQueues = Arc::new(RwLock::new(HashMap::new()));
    let (member_event_tx, mut member_event_rx) = mpsc::unbounded_channel();
    let swarm_members = Arc::new(RwLock::new(HashMap::from([(
        session_id.clone(),
        attached_swarm_member(&session_id, member_event_tx),
    )])));
    let task = BackgroundTaskCompleted {
        task_id: "external-wake".to_string(),
        tool_name: "bash".to_string(),
        display_name: None,
        session_id: session_id.clone(),
        status: BackgroundTaskStatus::Completed,
        exit_code: Some(0),
        output_preview: "done\n".to_string(),
        output_file: std::env::temp_dir().join("external-wake.output"),
        duration_secs: 0.1,
        notify: false,
        wake: true,
    };
    let (swarms_by_id, event_history, event_counter, swarm_event_tx) = empty_swarm_status_state();

    dispatch_background_task_completion(
        &task,
        &sessions,
        &soft_interrupt_queues,
        &swarm_members,
        &swarms_by_id,
        &event_history,
        &event_counter,
        &swarm_event_tx,
    )
    .await;

    let lifecycle = timeout(Duration::from_secs(2), member_event_rx.recv())
        .await
        .expect("silent lifecycle should arrive promptly")
        .expect("member event stream should remain open");
    assert!(matches!(lifecycle, ServerEvent::Notification {
        notification_type: crate::protocol::NotificationType::Message { scope: Some(scope), .. },
        ..
    } if scope == "background_activity"));

    let event = timeout(Duration::from_secs(2), member_event_rx.recv())
        .await
        .expect("external wake request should arrive promptly")
        .expect("member event stream should remain open");
    match event {
        ServerEvent::WakeRequested {
            session_id: event_session_id,
            reason,
            notification,
        } => {
            assert_eq!(event_session_id, session_id);
            assert_eq!(reason, "background_task_completed");
            assert!(notification.contains("**Background task** `external-wake`"));
        }
        other => panic!("unexpected external wake event: {other:?}"),
    }

    assert!(
        timeout(Duration::from_millis(100), member_event_rx.recv())
            .await
            .is_err(),
        "external mode must not stream an autonomous model turn"
    );
    assert_eq!(agent.lock().await.message_count(), initial_message_count);
    assert!(soft_interrupt_queues.read().await.is_empty());
}

#[tokio::test]
async fn requested_await_wake_drives_a_detached_interactive_session() {
    // Regression (review-hub, 2026-12-18): a coordinator started by an
    // automation detaches after its first prompt, then waits on its workers
    // with a background await_members. The await result needs no client: an
    // ordinary wake still refuses the detached session, the session's own
    // await result does not.
    let provider: Arc<dyn Provider> = Arc::new(StreamingMockProvider::default());
    let agent = test_agent(provider).await;
    let session_id = agent.lock().await.session_id().to_string();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.clone(), agent.clone())]),
    ));
    let (closed_tx, closed_rx) = mpsc::unbounded_channel();
    drop(closed_rx);
    let member = attached_swarm_member(&session_id, closed_tx);
    assert!(!member.is_headless);
    let swarm_members = Arc::new(RwLock::new(HashMap::from([(session_id.clone(), member)])));

    assert!(
        super::live_turn::idle_live_agent(&session_id, &sessions, &swarm_members)
            .await
            .is_none(),
        "an ordinary wake must not drive a detached interactive session"
    );
    assert!(
        super::live_turn::requested_wake_agent(&session_id, &sessions, &swarm_members)
            .await
            .is_some(),
        "the session's own await result must drive it"
    );

    let mut await_input = super::live_turn::wake_input("done", None);
    await_input.display_role = Some(crate::session::StoredDisplayRole::AutomaticWake(
        jcode_session_types::WakeKind::AwaitResolved.into(),
    ));
    assert!(super::live_turn::deferred_wake::is_requested(&await_input));
    assert!(!super::live_turn::deferred_wake::is_requested(
        &super::live_turn::wake_input("dm", None)
    ));
}

#[tokio::test]
async fn idle_live_agent_wakes_restored_headless_member_without_attachments() {
    // Regression: headless workers restored after a server restart carry a
    // closed placeholder event channel and no attachments. Wake used to refuse
    // them and fall back to a soft-interrupt queue an idle agent never drains,
    // so DM wakes silently did nothing.
    let provider: Arc<dyn Provider> = Arc::new(StreamingMockProvider::default());
    let agent = test_agent(provider).await;
    let session_id = agent.lock().await.session_id().to_string();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.clone(), agent.clone())]),
    ));
    let (closed_tx, closed_rx) = mpsc::unbounded_channel();
    drop(closed_rx);
    let mut member = attached_swarm_member(&session_id, closed_tx);
    member.is_headless = true;
    let swarm_members = Arc::new(RwLock::new(HashMap::from([(
        session_id.clone(),
        member.clone(),
    )])));
    assert!(
        super::live_turn::idle_live_agent(&session_id, &sessions, &swarm_members)
            .await
            .is_some(),
        "restored headless member must stay wakeable"
    );

    // A non-headless member with no live client is still not driven.
    member.is_headless = false;
    swarm_members
        .write()
        .await
        .insert(session_id.clone(), member);
    assert!(
        super::live_turn::idle_live_agent(&session_id, &sessions, &swarm_members)
            .await
            .is_none()
    );
}

#[tokio::test]
async fn idle_live_agent_reservation_blocks_a_second_wake_until_released() {
    // Regression for #1152: the idle check used to drop its try_lock guard
    // before the turn started, so two concurrent wakes could both succeed.
    let provider: Arc<dyn Provider> = Arc::new(StreamingMockProvider::default());
    let agent = test_agent(provider).await;
    let session_id = agent.lock().await.session_id().to_string();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.clone(), agent.clone())]),
    ));
    let (member_event_tx, _member_event_rx) = mpsc::unbounded_channel();
    let member = attached_swarm_member(&session_id, member_event_tx);
    let swarm_members = Arc::new(RwLock::new(HashMap::from([(session_id.clone(), member)])));

    let first = super::live_turn::idle_live_agent(&session_id, &sessions, &swarm_members).await;
    assert!(first.is_some(), "idle live session should be reservable");

    let second = super::live_turn::idle_live_agent(&session_id, &sessions, &swarm_members).await;
    assert!(
        second.is_none(),
        "second reservation must fail while the first guard is alive"
    );

    drop(first);
    let third = super::live_turn::idle_live_agent(&session_id, &sessions, &swarm_members).await;
    assert!(
        third.is_some(),
        "reservation is available again once released"
    );
}

#[tokio::test]
async fn idle_live_agent_waits_out_a_brief_non_turn_lock_holder() {
    // A freshly attached client takes the agent lock for bootstrap requests. A
    // wake in that window must still reserve the agent, because the fallback
    // soft interrupt is never drained by an idle agent.
    let provider: Arc<dyn Provider> = Arc::new(StreamingMockProvider::default());
    let agent = test_agent(provider).await;
    let session_id = agent.lock().await.session_id().to_string();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.clone(), agent.clone())]),
    ));
    let (member_event_tx, _member_event_rx) = mpsc::unbounded_channel();
    let member = attached_swarm_member(&session_id, member_event_tx);
    let swarm_members = Arc::new(RwLock::new(HashMap::from([(session_id.clone(), member)])));

    let holder = agent.clone().lock_owned().await;
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(holder);
    });
    let reserved = super::live_turn::idle_live_agent(&session_id, &sessions, &swarm_members).await;
    release.await.unwrap();
    assert!(
        reserved.is_some(),
        "a brief non-turn lock holder must not turn a wake into a lost soft interrupt"
    );
}

#[tokio::test]
async fn wake_turn_holds_reservation_until_terminal_status_is_published() {
    // Greptile review on #1166: releasing the guard before the terminal status
    // write let a newer wake's `running` be overwritten by this turn's `ready`.
    let provider = Arc::new(StreamingMockProvider::default());
    provider.queue_response(vec![
        StreamEvent::TextDelta("done".to_string()),
        StreamEvent::MessageEnd { stop_reason: None },
    ]);
    let provider_dyn: Arc<dyn Provider> = provider.clone();
    let agent = test_agent(provider_dyn).await;
    let session_id = {
        let mut agent = agent.lock().await;
        agent.set_debug(true);
        agent.session_id().to_string()
    };
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.clone(), agent.clone())]),
    ));
    let (member_event_tx, mut member_event_rx) = mpsc::unbounded_channel();
    let member = attached_swarm_member(&session_id, member_event_tx);
    let swarm_members = Arc::new(RwLock::new(HashMap::from([(session_id.clone(), member)])));
    let (swarms_by_id, event_history, event_counter, swarm_event_tx) = empty_swarm_status_state();
    let ctx = super::live_turn::LiveTurnSwarmContext::new(
        &swarm_members,
        &swarms_by_id,
        &event_history,
        &event_counter,
        &swarm_event_tx,
    );

    let started = super::live_turn::run_live_turn_if_idle(
        &session_id,
        "first wake",
        None,
        &sessions,
        ctx.clone(),
    )
    .await;
    assert!(started);

    // Wait for the terminal Done fanout.
    timeout(Duration::from_secs(2), async {
        loop {
            match member_event_rx.recv().await.map(unwrap_test_turn_event) {
                Some(ServerEvent::Done { .. }) => return,
                Some(_) => continue,
                None => panic!("member stream closed"),
            }
        }
    })
    .await
    .expect("wake turn should finish");

    // Whenever a second reservation succeeds, the first turn must already have
    // published its terminal status: the guard outlives the status update.
    let reacquired = timeout(Duration::from_secs(2), async {
        loop {
            if let Some(guard) =
                super::live_turn::idle_live_agent(&session_id, &sessions, &swarm_members).await
            {
                return guard;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("reservation should be released after the turn");
    let status = swarm_members
        .read()
        .await
        .get(&session_id)
        .map(|m| m.status.clone());
    assert_eq!(status.as_deref(), Some("ready"));
    drop(reacquired);
}

#[tokio::test]
async fn wake_turn_tracks_member_status_and_emits_terminal_done() {
    let provider = Arc::new(StreamingMockProvider::default());
    provider.queue_response(vec![
        StreamEvent::TextDelta("Wake turn finished.".to_string()),
        StreamEvent::MessageEnd { stop_reason: None },
    ]);
    let provider_dyn: Arc<dyn Provider> = provider.clone();
    let agent = test_agent(provider_dyn).await;
    let session_id = agent.lock().await.session_id().to_string();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.clone(), agent.clone())]),
    ));
    let (member_event_tx, mut member_event_rx) = mpsc::unbounded_channel();
    let mut member = attached_swarm_member(&session_id, member_event_tx);
    member.swarm_id = Some("test-swarm".to_string());
    let swarm_members = Arc::new(RwLock::new(HashMap::from([(session_id.clone(), member)])));
    let (swarms_by_id, event_history, event_counter, swarm_event_tx) = empty_swarm_status_state();
    {
        let mut swarms = swarms_by_id.write().await;
        swarms.insert(
            "test-swarm".to_string(),
            std::collections::HashSet::from([session_id.clone()]),
        );
    }

    let started = super::live_turn::run_live_turn_if_idle(
        &session_id,
        "DM from coordinator: please respond",
        Some("You received a direct swarm message.".to_string()),
        &sessions,
        super::live_turn::LiveTurnSwarmContext::new(
            &swarm_members,
            &swarms_by_id,
            &event_history,
            &event_counter,
            &swarm_event_tx,
        ),
    )
    .await;
    assert!(started, "idle live session should accept the wake turn");

    // Member status must flip to running while the wake turn streams.
    let observed_running = timeout(Duration::from_secs(2), async {
        loop {
            {
                let members = swarm_members.read().await;
                if members
                    .get(&session_id)
                    .is_some_and(|member| member.status == "running")
                {
                    return true;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or(false);

    // Attached clients must see a terminal Done event so the UI can settle.
    let saw_done = timeout(Duration::from_secs(2), async {
        loop {
            match member_event_rx.recv().await.map(unwrap_test_turn_event) {
                Some(ServerEvent::Done { .. }) => return true,
                Some(_) => continue,
                None => return false,
            }
        }
    })
    .await
    .expect("wake turn should emit a terminal event promptly");
    assert!(saw_done, "wake turn must emit Done to attached clients");
    assert!(
        agent.lock().await.iter_messages().any(|message| {
            message.has_context_display_role()
                && message.content.iter().any(|block| {
                    matches!(block, crate::message::ContentBlock::Text { text, .. }
                if text.contains("DM from coordinator: please respond"))
                })
        }),
        "a server wake must remain a notice, not a user prompt"
    );
    assert!(
        observed_running,
        "member status should be running while the wake turn streams"
    );

    // After completion the member returns to ready with a completion report.
    let (final_status, report) = timeout(Duration::from_secs(2), async {
        loop {
            {
                let members = swarm_members.read().await;
                if let Some(member) = members.get(&session_id)
                    && member.status == "ready"
                {
                    return (
                        member.status.clone(),
                        member.latest_completion_report.clone(),
                    );
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("member should return to ready after the wake turn");
    assert_eq!(final_status, "ready");
    assert!(
        report.is_some_and(|report| report.contains("Wake turn finished.")),
        "completion report should capture the wake turn's assistant text"
    );
}

#[tokio::test]
async fn background_task_notify_without_wake_does_not_queue_soft_interrupt() {
    let provider: Arc<dyn Provider> = Arc::new(StreamingMockProvider::default());
    let agent = test_agent(provider).await;
    let session_id = agent.lock().await.session_id().to_string();
    let queue = agent.lock().await.soft_interrupt_queue();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.clone(), agent.clone())]),
    ));
    let soft_interrupt_queues: SessionInterruptQueues = Arc::new(RwLock::new(HashMap::from([(
        session_id.clone(),
        queue.clone(),
    )])));
    let (member_event_tx, mut member_event_rx) = mpsc::unbounded_channel();
    let swarm_members = Arc::new(RwLock::new(HashMap::from([(
        session_id.clone(),
        attached_swarm_member(&session_id, member_event_tx),
    )])));
    let task = BackgroundTaskCompleted {
        task_id: "bgnotify".to_string(),
        tool_name: "bash".to_string(),
        display_name: None,
        session_id: session_id.clone(),
        status: BackgroundTaskStatus::Completed,
        exit_code: Some(0),
        output_preview: "ok\n".to_string(),
        output_file: std::env::temp_dir().join("bgnotify.output"),
        duration_secs: 0.7,
        notify: true,
        wake: false,
    };

    let (swarms_by_id, event_history, event_counter, swarm_event_tx) = empty_swarm_status_state();
    dispatch_background_task_completion(
        &task,
        &sessions,
        &soft_interrupt_queues,
        &swarm_members,
        &swarms_by_id,
        &event_history,
        &event_counter,
        &swarm_event_tx,
    )
    .await;

    let notification = timeout(Duration::from_secs(2), member_event_rx.recv())
        .await
        .expect("background task notification should arrive promptly")
        .expect("member stream should stay open");
    match notification {
        ServerEvent::Notification { message, .. } => {
            assert!(message.contains("**Background task** `bgnotify`"));
        }
        other => panic!("expected notification, got {other:?}"),
    }

    let pending = queue.lock().expect("queue lock");
    assert!(
        pending.is_empty(),
        "notify-only delivery should not wake the session"
    );
}

#[tokio::test]
async fn background_task_progress_notifies_attached_clients() {
    let provider: Arc<dyn Provider> = Arc::new(StreamingMockProvider::default());
    let agent = test_agent(provider).await;
    let session_id = agent.lock().await.session_id().to_string();
    let (member_event_tx, mut member_event_rx) = mpsc::unbounded_channel();
    let swarm_members = Arc::new(RwLock::new(HashMap::from([(
        session_id.clone(),
        attached_swarm_member(&session_id, member_event_tx),
    )])));
    let task = BackgroundTaskProgressEvent {
        task_id: "bgprogress".to_string(),
        tool_name: "bash".to_string(),
        display_name: None,
        session_id: session_id.clone(),
        progress: BackgroundTaskProgress {
            kind: BackgroundTaskProgressKind::Determinate,
            percent: Some(42.0),
            message: Some("Running tests".to_string()),
            current: Some(21),
            total: Some(50),
            unit: Some("tests".to_string()),
            eta_seconds: None,
            updated_at: chrono::Utc::now().to_rfc3339(),
            source: BackgroundTaskProgressSource::Reported,
        },
    };

    super::dispatch_background_task_progress(&task, &swarm_members).await;

    let notification = timeout(Duration::from_secs(2), member_event_rx.recv())
        .await
        .expect("background task progress notification should arrive promptly")
        .expect("member stream should stay open");
    match notification {
        ServerEvent::Notification {
            notification_type,
            message,
            ..
        } => {
            match notification_type {
                NotificationType::Message { scope, channel, .. } => {
                    assert_eq!(scope.as_deref(), Some("background_task"));
                    assert!(channel.is_none());
                }
                other => panic!("unexpected notification type: {other:?}"),
            }
            assert!(message.contains("**Background task progress** `bgprogress`"));
            assert!(message.contains("42%"), "message was: {message}");
        }
        other => panic!("expected notification, got {other:?}"),
    }
}

#[path = "runtime_support/recovery/startup_recovery_tests.rs"]
mod startup_recovery;

#[path = "coordination/workers/worker_budget_resume_tests.rs"]
mod worker_budget_resume;

#[path = "services/integrations/mobile_local_tests.rs"]
mod mobile_local;

#[tokio::test]
async fn wake_during_a_drain_waits_and_starts_once_after_release() {
    let _env_lock = crate::storage::lock_test_env();
    let provider = Arc::new(StreamingMockProvider::default());
    provider.queue_response(vec![
        StreamEvent::TextDelta("Woken.".into()),
        StreamEvent::MessageEnd { stop_reason: None },
    ]);
    let agent = test_agent(provider).await;
    let session_id = agent.lock().await.session_id().to_string();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([(session_id.clone(), agent.clone())]),
    ));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let members = Arc::new(RwLock::new(HashMap::from([(
        session_id.clone(),
        attached_swarm_member(&session_id, tx),
    )])));
    let (swarms, history, counter, events) = empty_swarm_status_state();

    // An update is draining: the wake must not start a turn the drain waits on.
    let hold = crate::turn_activity::global()
        .hold_new_turns_for(&[&session_id])
        .unwrap();
    let accepted = super::live_turn::run_live_turn_if_idle(
        &session_id,
        "wake me",
        None,
        &sessions,
        super::live_turn::LiveTurnSwarmContext::new(&members, &swarms, &history, &counter, &events),
    )
    .await;
    assert!(accepted, "the wake must be accepted during the drain");
    assert!(
        crate::turn_activity::global()
            .snapshot()
            .session(&session_id)
            .is_none_or(|session| !session.is_busy()),
        "a waiting wake must not look like a running turn"
    );

    drop(hold);
    timeout(Duration::from_secs(5), async {
        loop {
            if matches!(
                rx.recv().await.map(unwrap_test_turn_event),
                Some(ServerEvent::Done { .. })
            ) {
                break;
            }
        }
    })
    .await
    .expect("released wake must finish its turn");
    let woken = agent
        .lock()
        .await
        .iter_messages()
        .filter(|message| {
            message.content.iter().any(|block| {
                matches!(block,
                crate::message::ContentBlock::Text { text, .. } if text.contains("wake me"))
            })
        })
        .count();
    assert_eq!(woken, 1, "the wake is delivered exactly once");
}

#[path = "execution/turns/reminder_delivery_tests.rs"]
mod reminder_delivery_tests;

#[test]
fn only_shared_socket_daemon_or_explicit_opt_in_binds_gateway() {
    use super::gateway_owner;
    assert!(gateway_owner(false, true));
    assert!(!gateway_owner(false, false));
    assert!(gateway_owner(true, false));
}
