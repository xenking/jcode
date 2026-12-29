#![allow(clippy::await_holding_lock)]
use super::*;
use crate::protocol::ServerEvent;
use tokio::sync::mpsc;

#[path = "runtime_ssh_loops_tests/notices.rs"]
mod notices;

/// Run inside the server turn task before releasing its processing guard. Never
/// recursively invokes turn_failover, and rereads durable state each turn so
/// stop/status work from another connection while a model/tool is busy.
async fn run_followups(
    agent: &mut Agent,
    event_tx: mpsc::UnboundedSender<ServerEvent>,
) -> Result<()> {
    let lease = agent.claim_server_turn()?;
    crate::server::turn_failover::run_reserved_followups(agent, &lease, event_tx, false).await
}
use crate::message::{ContentBlock, Message, Role, StreamEvent, ToolDefinition};
use crate::provider::{EventStream, Provider};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn open_snapshot() -> todo::followup::TodoSnapshot {
    todo::followup::TodoSnapshot {
        todos: vec![todo::TodoItem {
            id: "remote-task".into(),
            content: "finish remote work".into(),
            status: "pending".into(),
            priority: "high".into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn enabled_state() -> LoopState {
    LoopState {
        poke_enabled: true,
        policy: todo::followup::FollowUpPolicy::new(true),
        ..Default::default()
    }
}

fn next_followup(
    state: &mut LoopState,
    snapshot: &todo::followup::TodoSnapshot,
) -> todo::followup::Decision {
    next_followup_after_turn(state, snapshot, false, || false)
}

#[test]
fn reload_continuation_does_not_trigger_an_immediate_auto_poke() {
    let mut state = enabled_state();
    let snapshot = open_snapshot();
    assert!(
        next_followup_after_turn(&mut state, &snapshot, true, || false)
            .follow_up
            .is_none()
    );
    assert!(
        next_followup_after_turn(&mut state, &snapshot, false, || false)
            .follow_up
            .is_some()
    );
}

#[test]
fn persisted_policy_keeps_unchanged_todo_budget_across_reload() {
    let mut state = enabled_state();
    let snapshot = open_snapshot();
    for _ in 0..todo::followup::INCOMPLETE_TODO_MAX_ATTEMPTS {
        assert!(next_followup(&mut state, &snapshot).follow_up.is_some());
        state = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    }
    assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
    let mut progress = snapshot;
    progress.todos[0].content.push_str(" with new progress");
    assert!(next_followup(&mut state, &progress).follow_up.is_some());
}

#[test]
fn failed_followup_preserves_auto_poke_across_reload_and_respects_stop() {
    let mut state = enabled_state();
    let mut snapshot = open_snapshot();
    assert!(next_followup(&mut state, &snapshot).follow_up.is_some());
    record_followup_error(&mut state, &"502 Bad Gateway");
    state = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    assert!(state.poke_enabled);
    assert!(
        state
            .last_notice
            .as_deref()
            .unwrap()
            .contains("502 Bad Gateway")
    );
    snapshot.todos[0].content.push_str(" after recovery");
    assert!(next_followup(&mut state, &snapshot).follow_up.is_some());

    state.poke_enabled = false;
    state.policy.disable();
    state.last_notice = Some("Stopped".into());
    record_followup_error(&mut state, &"502 Bad Gateway");
    assert_eq!(state.last_notice.as_deref(), Some("Stopped"));
    assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
}

#[test]
fn failed_workflow_pauses_even_with_auto_poke_off() {
    let mut state = LoopState {
        workflow: Some(Workflow {
            kind: "refactor".into(),
            plan_only: false,
            focus: None,
            active: true,
        }),
        ..Default::default()
    };
    record_followup_error(&mut state, &"502 Bad Gateway");
    assert!(!state.workflow.as_ref().unwrap().active);
    assert!(state.last_notice.unwrap().contains("/refactor resume"));
}

#[test]
fn paused_plan_and_unregistered_sessions_never_continue() {
    let snapshot = open_snapshot();
    assert!(
        next_followup(&mut LoopState::default(), &snapshot)
            .follow_up
            .is_none()
    );
    for (active, plan_only) in [(false, false), (true, true)] {
        let mut state = enabled_state();
        state.workflow = Some(Workflow {
            kind: "improve".into(),
            active,
            plan_only,
            focus: None,
        });
        let decision = next_followup(&mut state, &snapshot);
        assert!(decision.follow_up.is_none());
        let reason = if active { "plan-only" } else { "stopped" };
        assert!(decision.notice.unwrap().contains(reason));
        assert!(
            next_followup(&mut state, &Default::default())
                .notice
                .is_none()
        );
    }
}

#[test]
fn delegated_work_waits_without_nagging_the_root_or_hiding_independent_work() {
    let mut snapshot = open_snapshot();
    let mut state = enabled_state();
    snapshot.todos[0].assigned_to = Some("worker".into());
    for _ in 0..5 {
        assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
    }
    let mut independent = open_snapshot().todos.remove(0);
    independent.content = "root work".into();
    snapshot.todos.push(independent);
    let message = next_followup(&mut state, &snapshot)
        .follow_up
        .unwrap()
        .message;
    assert!(message.contains("root work"));
    assert!(!message.contains("finish remote work"));
    snapshot.todos.pop();
    assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
}

#[test]
fn blockers_and_running_tasks_pause_continuation() {
    let mut snapshot = open_snapshot();
    let mut state = enabled_state();
    snapshot.todos[0].waiting_on = vec!["task-remote".into()];
    snapshot.running_background_tasks = vec!["task-remote".into()];
    for _ in 0..10 {
        assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
    }
    snapshot.running_background_tasks.clear();
    assert!(next_followup(&mut state, &snapshot).follow_up.is_some());
    snapshot.todos[0].requires_user_auth = Some(todo::TodoUserAuth {
        reason: "Owner must approve access".into(),
    });
    assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
    snapshot.todos[0].requires_user_auth = None;
    assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
    snapshot.goals = vec![todo::TodoGoal {
        cannot_complete: Some("Target host was decommissioned".into()),
        ..Default::default()
    }];
    assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
    snapshot.goals.clear();
    assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
}

#[test]
fn state_files_are_session_scoped_and_invalid_ids_cannot_escape() {
    let root = tempfile::tempdir().unwrap();
    let first = state_path_at(root.path(), "session_remote-a").unwrap();
    let second = state_path_at(root.path(), "session_remote-b").unwrap();
    crate::storage::write_json(&first, &enabled_state()).unwrap();
    assert!(read_state(&first).unwrap().poke_enabled);
    assert!(!read_state(&second).unwrap().poke_enabled);
    for bad in [
        "",
        "..",
        "../session",
        "/absolute",
        "session/name",
        "session\\name",
    ] {
        assert!(state_path_at(root.path(), bad).is_err(), "{bad}");
    }
    let corrupt = root.path().join("corrupt.json");
    std::fs::write(&corrupt, "not json").unwrap();
    assert!(read_state(&corrupt).is_err());
    let unsupported = root.path().join("future.json");
    let mut future = enabled_state();
    future.version = 99;
    crate::storage::write_json(&unsupported, &future).unwrap();
    assert!(read_state(&unsupported).is_err());
}

#[test]
fn launch_prompts_keep_plan_and_refactor_review_semantics() {
    for kind in ["improve", "refactor"] {
        let mut workflow = Workflow {
            kind: kind.into(),
            plan_only: true,
            focus: Some("parser".into()),
            active: true,
        };
        let prompt = launch_prompt(&workflow, false);
        assert!(prompt.contains("Do not edit files"));
        assert!(prompt.contains("parser"));
        workflow.plan_only = false;
        let prompt = launch_prompt(&workflow, true);
        assert!(prompt.contains("Resume the persisted"));
        assert!(prompt.contains("validate meaningful changes"));
        if kind == "refactor" {
            assert!(prompt.contains("independent read-only review"));
        }
    }
    assert!(!handles("improvement"));
    assert!(!handles("refactoring"));
    for command in ["poke", "improve", "refactor", "fix"] {
        assert!(handles(command));
    }
}

#[derive(Clone, Default)]
struct RecordingProvider {
    calls: Arc<AtomicUsize>,
    progress_session: Arc<std::sync::Mutex<Option<String>>>,
    progress_turns: usize,
}

#[async_trait::async_trait]
impl Provider for RecordingProvider {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call <= self.progress_turns
            && let Some(session_id) = self.progress_session.lock().unwrap().as_ref()
        {
            let mut snapshot = open_snapshot();
            snapshot.todos[0].content =
                format!("Complete remaining campaign work after step {call}");
            todo::save_todos(session_id, &snapshot.todos)?;
        }
        Ok(Box::pin(futures::stream::iter([
            Ok(StreamEvent::TextDelta(
                "A real remote model turn completed.".into(),
            )),
            Ok(StreamEvent::MessageEnd {
                stop_reason: Some("end_turn".into()),
            }),
        ])))
    }
    fn name(&self) -> &str {
        "remote-loop-test"
    }
    fn supports_compaction(&self) -> bool {
        false
    }
    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

struct RestoreHome(Option<std::ffi::OsString>);

#[derive(Clone, Default)]
struct TodoReminderProbe {
    calls: Arc<AtomicUsize>,
    reminders: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Provider for TodoReminderProbe {
    async fn complete(
        &self,
        messages: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        self.reminders.store(
            messages.iter().flat_map(|message| &message.content).filter(|block| {
                matches!(block, ContentBlock::Text { text, .. } if text.contains(todo::TODO_ADOPTION_NUDGE_MESSAGE))
            }).count(),
            Ordering::SeqCst,
        );
        let mut events = Vec::new();
        let first_call = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
        if first_call {
            for n in 0..=todo::TODO_ADOPTION_NUDGE_AFTER_TOOL_CALLS {
                events.extend([
                    Ok(StreamEvent::ToolUseStart {
                        id: format!("read-{n}"),
                        name: "read".into(),
                    }),
                    Ok(StreamEvent::ToolInputDelta(
                        json!({"file_path": format!("probe-{n}.txt")}).to_string(),
                    )),
                    Ok(StreamEvent::ToolUseEnd),
                ]);
            }
        } else {
            events.push(Ok(StreamEvent::TextDelta(
                "Checked the fixture files.".into(),
            )));
        }
        events.push(Ok(StreamEvent::MessageEnd {
            stop_reason: Some(if first_call { "tool_use" } else { "end_turn" }.into()),
        }));
        Ok(Box::pin(futures::stream::iter(events)))
    }

    fn name(&self) -> &str {
        "todo-reminder-test"
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

#[tokio::test]
async fn session_followup_policy_controls_model_visible_todo_reminder() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    crate::config::Config::invalidate_cache();
    for n in 0..=todo::TODO_ADOPTION_NUDGE_AFTER_TOOL_CALLS {
        std::fs::write(home.path().join(format!("probe-{n}.txt")), "fixture\n").unwrap();
    }
    for todo_reminders in [false, true] {
        let provider = TodoReminderProbe::default();
        let registry = crate::tool::Registry::new(Arc::new(provider.clone())).await;
        let mut agent = Agent::new_with_initial_working_dir(
            Arc::new(provider.clone()),
            registry,
            home.path().to_str(),
        );
        let id = agent.session_id().to_owned();
        let policy = SessionFollowupPolicy {
            todo_reminders,
            auto_poke: false,
            todo_gate_digest: false,
        };
        let (data, _) =
            followup_policy_command(&id, &[serde_json::to_string(&policy).unwrap()]).unwrap();
        assert_eq!(data, json!(policy));
        let (tx, mut rx) = mpsc::unbounded_channel();
        super::super::turn_failover::process_locked_message_with_server_failover(
            &mut agent,
            "Read the fixture files.",
            vec![],
            None,
            tx,
        )
        .await
        .unwrap();
        let mut injected = false;
        while let Ok(event) = rx.try_recv() {
            if matches!(event, ServerEvent::SoftInterruptInjected { content, .. } if content.contains(todo::TODO_ADOPTION_NUDGE_MESSAGE))
            {
                injected = true;
            }
        }
        assert_eq!(injected, todo_reminders);
        assert_eq!(
            provider.reminders.load(Ordering::SeqCst),
            usize::from(todo_reminders)
        );
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    }
}

#[test]
fn session_followup_policy_snapshot_never_writes_loop_state() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    crate::config::Config::invalidate_cache();

    let id = "session_readonly_policy";
    let path = state_path(id).unwrap();
    let defaults = &crate::config::config().features;
    assert_eq!(
        followup_policy_snapshot(id).unwrap(),
        SessionFollowupPolicy {
            todo_reminders: defaults.todo_reminders,
            auto_poke: defaults.auto_poke,
            todo_gate_digest: defaults.todo_gate_digest,
        }
    );
    assert!(!path.exists());

    let policy = SessionFollowupPolicy {
        todo_reminders: false,
        auto_poke: true,
        todo_gate_digest: true,
    };
    set_followup_policy(id, policy).unwrap();
    std::fs::rename(&path, path.with_extension("bak")).unwrap();
    std::fs::write(&path, "invalid json").unwrap();
    let observed = followup_policy_snapshot(id).unwrap();
    assert!(observed.auto_poke && observed.todo_gate_digest && !observed.todo_reminders);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "invalid json");

    std::fs::write(&path, [0xff]).unwrap();
    assert!(read_state(&path).is_err());
    assert!(followup_policy_snapshot(id).is_err());
    assert_eq!(std::fs::read(path).unwrap(), [0xff]);
}

struct RestoreRuntime(Option<std::ffi::OsString>);
impl Drop for RestoreRuntime {
    fn drop(&mut self) {
        if let Some(value) = &self.0 {
            crate::env::set_var("JCODE_RUNTIME_DIR", value);
        } else {
            crate::env::remove_var("JCODE_RUNTIME_DIR");
        }
    }
}
impl Drop for RestoreHome {
    fn drop(&mut self) {
        if let Some(home) = &self.0 {
            crate::env::set_var("JCODE_HOME", home);
        } else {
            crate::env::remove_var("JCODE_HOME");
        }
        crate::config::Config::invalidate_cache();
    }
}

#[tokio::test]
async fn delivered_reload_turn_does_not_launch_followup() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    crate::config::Config::invalidate_cache();
    let provider = RecordingProvider::default();
    let mut agent = Agent::new_with_initial_working_dir(
        Arc::new(provider.clone()),
        crate::tool::Registry::empty(),
        home.path().to_str(),
    );
    let id = agent.session_id().to_string();
    todo::save_todos(&id, &open_snapshot().todos).unwrap();
    initialize_remote_session(&id, true).unwrap();
    let notice = "Your session was interrupted by a server reload. Continue where you left off.";
    super::super::reload_recovery::persist_intent(
        "reload-test",
        &id,
        super::super::reload_recovery::ReloadRecoveryRole::Headless,
        crate::tool::selfdev::ReloadRecoveryDirective {
            reconnect_notice: None,
            continuation_message: notice.into(),
        },
        "test",
    )
    .unwrap();
    assert!(
        super::super::reload_recovery::mark_delivered_if_matching_continuation(&id, notice, "test")
            .unwrap()
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    super::super::turn_failover::process_locked_message_with_server_failover(
        &mut agent,
        "",
        vec![],
        Some(notice.into()),
        tx.clone(),
    )
    .await
    .unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(crate::server::reminders::deadline(&id), None);
    run_followups(&mut agent, tx).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert!(crate::server::reminders::deadline(&id).is_some());
}

#[test]
fn headless_startup_does_not_resume_a_lane_waiting_on_a_pending_await() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    let _restore_runtime = RestoreRuntime(jcode_env::var_os("JCODE_RUNTIME_DIR"));
    crate::env::set_var("JCODE_HOME", home.path());
    crate::env::set_var("JCODE_RUNTIME_DIR", runtime.path());
    let session = "headless-pending-await-test";
    let now = super::super::durable_state::now_unix_ms();
    let state = super::super::await_members_state::PersistedAwaitMembersState {
        key: format!("{session}-{now}"),
        session_id: session.into(),
        swarm_id: "swarm".into(),
        requested_ids: vec!["worker".into()],
        stopped_members: Vec::new(),
        target_status: vec!["completed".into()],
        mode: None,
        created_at_unix_ms: now,
        deadline_unix_ms: now + 60_000,
        background: true,
        notify: true,
        wake: true,
        final_response: None,
    };
    super::super::await_members_state::save_state(&state);
    let mut task = open_snapshot().todos.remove(0);
    task.waiting_on = vec![state.dependency_id()];
    todo::save_todos(session, &[task]).unwrap();
    assert!(super::super::worker_revive::has_open_lane(session));
    super::super::await_members_state::persist_final_response(&state, true, vec![], "done".into());
}

#[tokio::test]
async fn productive_remote_campaign_updates_one_pending_reminder() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    crate::config::Config::invalidate_cache();
    let calls = Arc::new(AtomicUsize::new(0));
    let progress_session = Arc::new(std::sync::Mutex::new(None));
    let mut agent = Agent::new_with_initial_working_dir(
        Arc::new(RecordingProvider {
            calls: Arc::clone(&calls),
            progress_session: Arc::clone(&progress_session),
            progress_turns: 40,
        }),
        crate::tool::Registry::empty(),
        home.path().to_str(),
    );
    let session_id = agent.session_id().to_string();
    *progress_session.lock().unwrap() = Some(session_id.clone());
    todo::save_todos(&session_id, &open_snapshot().todos).unwrap();
    initialize_remote_session(&session_id, true).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    drop(rx);
    run_followups(&mut agent, tx.clone()).await.unwrap();
    let deadline = crate::server::reminders::deadline(&session_id).expect("initial reminder");
    for i in 0..40 {
        let mut snapshot = open_snapshot();
        snapshot.todos[0].content.push_str(&format!(" step {i}"));
        todo::save_todos(&session_id, &snapshot.todos).unwrap();
        run_followups(&mut agent, tx.clone()).await.unwrap();
        assert_eq!(
            crate::server::reminders::deadline(&session_id),
            Some(deadline)
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn delegated_work_durable_await_survives_process_task_refresh() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    crate::config::Config::invalidate_cache();
    let provider = RecordingProvider::default();
    let mut agent = Agent::new_with_initial_working_dir(
        Arc::new(provider.clone()),
        crate::tool::Registry::empty(),
        home.path().to_str(),
    );
    let session = agent.session_id().to_owned();
    *provider.progress_session.lock().unwrap() = Some(session.clone());
    let key = format!("loop-{session}");
    let wait = todo::await_dependency::dependency_id(&key, 1);
    let path = crate::storage::runtime_dir()
        .join(todo::await_dependency::STATE_DIR)
        .join(format!("{key}.json"));
    crate::storage::write_json_fast(&path, &json!({"key":key,"session_id":session,"created_at_unix_ms":1,"deadline_unix_ms":u64::MAX,"background":true})).unwrap();
    let mut todos = open_snapshot().todos;
    todos[0].waiting_on = vec![wait];
    todo::save_todos(&session, &todos).unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    run_followups(&mut agent, tx.clone()).await.unwrap();
    assert_eq!(crate::server::reminders::deadline(&session), None);
    std::fs::remove_file(path).unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    run_followups(&mut agent, tx).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    assert!(crate::server::reminders::deadline(&session).is_some());
}

/// Mark the session's pending reminders delivered, as a flush does, and
/// return the digest text, or `None` when nothing changed since the last one.
fn deliver_reminders(session: &str) -> Option<String> {
    let (_, queue) = crate::reminder_queue::scan_queues()
        .into_iter()
        .find(|(id, _)| id == session)?;
    let now = queue.deadline();
    let pending = queue.prepare(session, now, None, |_| true);
    if !pending.needs_turn() {
        return None;
    }
    let (_, text, _) = pending.message_if_due(session).unwrap()?;
    pending.acknowledge(session, 900_000);
    Some(text)
}

#[tokio::test]
async fn user_cancel_drops_a_queued_todo_reminder() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    crate::config::Config::invalidate_cache();
    let provider = RecordingProvider::default();
    let mut agent = Agent::new_with_initial_working_dir(
        Arc::new(provider.clone()),
        crate::tool::Registry::empty(),
        home.path().to_str(),
    );
    let session = agent.session_id().to_owned();
    todo::save_todos(&session, &open_snapshot().todos).unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    run_followups(&mut agent, tx).await.unwrap();
    assert!(crate::server::reminders::deadline(&session).is_some());
    // A protocol Cancel stops continuation until the user writes again.
    set_user_stopped(&session, true);
    assert_eq!(deliver_reminders(&session), None);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn resolved_await_reminds_once_about_its_waiting_todo() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    crate::config::Config::invalidate_cache();
    let provider = RecordingProvider::default();
    let mut agent = Agent::new_with_initial_working_dir(
        Arc::new(provider.clone()),
        crate::tool::Registry::empty(),
        home.path().to_str(),
    );
    let session = agent.session_id().to_owned();
    let key = format!("loop-{session}");
    let wait = todo::await_dependency::dependency_id(&key, 1);
    let path = crate::storage::runtime_dir()
        .join(todo::await_dependency::STATE_DIR)
        .join(format!("{key}.json"));
    crate::storage::write_json_fast(&path, &json!({"key":key,"session_id":session,"created_at_unix_ms":1,"deadline_unix_ms":u64::MAX,"background":true})).unwrap();
    let mut todos = open_snapshot().todos;
    todos.push(todo::TodoItem {
        id: "after-await".into(),
        content: "wait on await".into(),
        status: "pending".into(),
        priority: "high".into(),
        waiting_on: vec![wait.clone()],
        ..Default::default()
    });
    todo::save_todos(&session, &todos).unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    run_followups(&mut agent, tx.clone()).await.unwrap();
    let first = deliver_reminders(&session).expect("independent work is reminded");
    assert!(first.contains("finish remote work"));
    assert!(!first.contains("wait on await"), "{first}");
    run_followups(&mut agent, tx.clone()).await.unwrap();
    assert_eq!(deliver_reminders(&session), None);

    std::fs::remove_file(path).unwrap();
    run_followups(&mut agent, tx.clone()).await.unwrap();
    let resolved = deliver_reminders(&session).expect("the resolved await's todo is reminded");
    assert!(
        resolved.contains(&format!(
            r#""wait on await" (waiting_on: {wait}, no longer running)"#
        )),
        "{resolved}"
    );
    for _ in 0..3 {
        run_followups(&mut agent, tx.clone()).await.unwrap();
        assert_eq!(
            deliver_reminders(&session),
            None,
            "sent once, not every turn"
        );
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ordinary_session_registers_followups_without_client_opt_in() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    crate::config::Config::invalidate_cache();
    let provider = RecordingProvider::default();
    let mut agent = Agent::new_with_initial_working_dir(
        Arc::new(provider.clone()),
        crate::tool::Registry::empty(),
        home.path().to_str(),
    );
    let session_id = agent.session_id().to_string();
    *provider.progress_session.lock().unwrap() = Some(session_id.clone());
    todo::save_todos(&session_id, &open_snapshot().todos).unwrap();
    assert!(!state_path(&session_id).unwrap().exists());
    let (tx, rx) = mpsc::unbounded_channel();
    // The daemon must continue with no observer attached and without a
    // client-specific subscription or an explicit /poke command.
    drop(rx);
    run_followups(&mut agent, tx.clone()).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let due = crate::server::reminders::deadline(&session_id)
        .expect("the daemon registers without an observer");
    let persisted = std::fs::read(state_path(&session_id).unwrap()).unwrap();
    initialize_remote_session(&session_id, true).unwrap();
    assert_eq!(
        std::fs::read(state_path(&session_id).unwrap()).unwrap(),
        persisted
    );
    run_followups(&mut agent, tx.clone()).await.unwrap();
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        0,
        "reattaching must not dispatch the pending reminder"
    );
    assert_eq!(crate::server::reminders::deadline(&session_id), Some(due));

    control(&session_id, "poke", &["off".into()])
        .unwrap()
        .unwrap();
    initialize_remote_session(&session_id, true).unwrap();
    assert!(
        !read_state(&state_path(&session_id).unwrap())
            .unwrap()
            .poke_enabled
    );
    run_followups(&mut agent, tx.clone()).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    assert_eq!(crate::server::reminders::deadline(&session_id), None);

    todo::save_todos(&session_id, &open_snapshot().todos).unwrap();
    assert!(
        control_for_turn(&session_id, "poke", &[], false)
            .unwrap()
            .is_none()
    );
    let (data, message) = control_for_turn(&session_id, "poke", &[], true)
        .unwrap()
        .unwrap();
    assert!(message.contains("next turn boundary"));
    assert_eq!(data["poke_enabled"], true);
    assert!(data.get("next_prompt").is_none());
    run_followups(&mut agent, tx).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    assert!(crate::server::reminders::deadline(&session_id).is_some());

    initialize_remote_session("remote-disabled", false).unwrap();
    initialize_remote_session("remote-disabled", true).unwrap();
    assert!(
        !read_state(&state_path("remote-disabled").unwrap())
            .unwrap()
            .poke_enabled
    );
}

#[tokio::test]
async fn legacy_related_directions_do_not_dispatch_a_review_across_daemon_reload() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    crate::config::Config::invalidate_cache();
    let provider = RecordingProvider::default();
    let mut agent = Agent::new_with_initial_working_dir(
        Arc::new(provider.clone()),
        crate::tool::Registry::empty(),
        home.path().to_str(),
    );
    let session = agent.session_id().to_owned();
    let mut s = open_snapshot();
    s.todos[0].status = "completed".into();
    s.plan.future_work.push(todo::FutureDirection {
        name: "Confirm target readback".into(),
        relevance: todo::IntentRelevance::Related,
        promoted_in: None,
    });
    todo::save_todos(&session, &s.todos).unwrap();
    todo::save_plan(&session, &s.plan).unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    initialize_remote_session(&session, true).unwrap();
    run_followups(&mut agent, tx.clone()).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    s.plan.title = Some("Updated".into());
    todo::save_plan(&session, &s.plan).unwrap();
    initialize_remote_session(&session, true).unwrap();
    run_followups(&mut agent, tx).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn undelivered_goal_continues_once_after_last_attempt_finishes() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    crate::config::Config::invalidate_cache();
    let provider = RecordingProvider::default();
    let mut agent = Agent::new_with_initial_working_dir(
        Arc::new(provider.clone()),
        crate::tool::Registry::empty(),
        home.path().to_str(),
    );
    let session = agent.session_id().to_owned();
    let mut s = open_snapshot();
    s.todos[0].status = "completed".into();
    todo::save_todos(&session, &s.todos).unwrap();
    todo::save_goals(
        &session,
        &[todo::TodoGoal {
            delivery_state: Some(todo::DeliveryState::Undelivered),
            verification_state: Some(todo::VerificationState::CheckedEndToEnd),
            ..Default::default()
        }],
    )
    .unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    drop(rx);
    run_followups(&mut agent, tx.clone()).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    initialize_remote_session(&session, true).unwrap();
    run_followups(&mut agent, tx).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn ordinary_session_respects_host_default_off_and_explicit_on() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    std::fs::write(
        home.path().join("config.toml"),
        "[features]\nauto_poke = false\n",
    )
    .unwrap();
    crate::config::Config::invalidate_cache();
    let provider = RecordingProvider::default();
    let mut agent = Agent::new_with_initial_working_dir(
        Arc::new(provider.clone()),
        crate::tool::Registry::empty(),
        home.path().to_str(),
    );
    let session_id = agent.session_id().to_string();
    *provider.progress_session.lock().unwrap() = Some(session_id.clone());
    todo::save_todos(&session_id, &open_snapshot().todos).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    run_followups(&mut agent, tx.clone()).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    assert!(
        !read_state(&state_path(&session_id).unwrap())
            .unwrap()
            .poke_enabled
    );
    assert!(
        matches!(rx.try_recv(), Ok(ServerEvent::Notification { message, .. }) if message.contains("Auto-poke skipped: auto-poke is off"))
    );
    assert_eq!(crate::server::reminders::deadline(&session_id), None);

    control(&session_id, "poke", &["on".into()])
        .unwrap()
        .unwrap();
    run_followups(&mut agent, tx.clone()).await.unwrap();
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    let deadline = crate::server::reminders::deadline(&session_id).expect("todo reminder");
    run_followups(&mut agent, tx).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        crate::server::reminders::deadline(&session_id),
        Some(deadline)
    );
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    ));
}

#[tokio::test]
async fn cancelled_session_does_not_restart_for_unfinished_todos() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    crate::config::Config::invalidate_cache();
    let provider = RecordingProvider::default();
    let mut agent = Agent::new_with_initial_working_dir(
        Arc::new(provider.clone()),
        crate::tool::Registry::empty(),
        home.path().to_str(),
    );
    let session_id = agent.session_id().to_string();
    *provider.progress_session.lock().unwrap() = Some(session_id.clone());
    todo::save_todos(&session_id, &open_snapshot().todos).unwrap();
    agent.request_graceful_shutdown();
    let (tx, mut rx) = mpsc::unbounded_channel();
    run_followups(&mut agent, tx).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        read_state(&state_path(&session_id).unwrap()).unwrap().turns,
        0
    );
    assert_eq!(crate::server::reminders::deadline(&session_id), None);
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    ));
}

#[tokio::test]
async fn remote_loop_runtime_executes_turns_persists_controls_and_recovers_actual_context() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    crate::config::Config::invalidate_cache();
    let provider = RecordingProvider {
        progress_turns: 1,
        ..Default::default()
    };
    let mut agent = Agent::new_with_initial_working_dir(
        Arc::new(provider.clone()),
        crate::tool::Registry::empty(),
        home.path().to_str(),
    );
    let session_id = agent.session_id().to_string();
    let (tx, _rx) = mpsc::unbounded_channel();
    *provider.progress_session.lock().unwrap() = Some(session_id.clone());
    control(&session_id, "poke", &["off".into()])
        .unwrap()
        .unwrap();
    todo::save_todos(&session_id, &open_snapshot().todos).unwrap();
    run_followups(&mut agent, tx.clone()).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    assert!(state_path(&session_id).unwrap().exists());

    let (start, _) = execute(&mut agent, "improve", &["parser reliability".into()])
        .await
        .unwrap();
    assert!(
        start["next_prompt"]
            .as_str()
            .unwrap()
            .contains("parser reliability")
    );
    super::super::turn_failover::process_locked_message_with_server_failover(
        &mut agent,
        start["next_prompt"].as_str().unwrap(),
        vec![],
        None,
        tx.clone(),
    )
    .await
    .unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert!(crate::server::reminders::deadline(&session_id).is_some());
    run_followups(&mut agent, tx.clone()).await.unwrap();
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        1,
        "pending reminders do not start model work at a turn boundary"
    );

    todo::save_todos(&session_id, &open_snapshot().todos).unwrap();
    // Busy-safe controls take only a session ID and work while Agent is locked.
    let agent_lock = tokio::sync::Mutex::new(agent);
    let mut guard = agent_lock.lock().await;
    let (status, _) = control(&session_id, "improve", &["status".into()])
        .unwrap()
        .unwrap();
    assert_eq!(status["workflow"]["focus"], "parser reliability");
    assert_eq!(status["todos"][0]["id"], "remote-task");
    control(&session_id, "improve", &["stop".into()])
        .unwrap()
        .unwrap();
    assert!(
        !read_state(&state_path(&session_id).unwrap())
            .unwrap()
            .workflow
            .unwrap()
            .active
    );
    run_followups(&mut guard, tx.clone()).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    let (resumed, _) = execute(&mut guard, "improve", &["resume".into()])
        .await
        .unwrap();
    assert!(
        resumed["next_prompt"]
            .as_str()
            .unwrap()
            .contains("parser reliability")
    );
    let (plan, _) = execute(
        &mut guard,
        "refactor",
        &["plan".into(), "boundaries".into()],
    )
    .await
    .unwrap();
    assert!(
        plan["next_prompt"]
            .as_str()
            .unwrap()
            .contains("Do not edit files")
    );
    run_followups(&mut guard, tx.clone()).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    // Stopping an unrelated workflow must not clobber the active refactor.
    control(&session_id, "improve", &["stop".into()])
        .unwrap()
        .unwrap();
    assert!(
        read_state(&state_path(&session_id).unwrap())
            .unwrap()
            .workflow
            .unwrap()
            .active
    );
    assert!(
        execute(
            &mut guard,
            "refactor",
            &["resume".into(), "unexpected".into()]
        )
        .await
        .is_err()
    );
    assert!(execute(&mut guard, "poke", &["typo".into()]).await.is_err());
    assert!(execute(&mut guard, "fix", &["wipe".into()]).await.is_err());

    guard.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "interrupted-call".into(),
            name: "bash".into(),
            input: json!({"command": "true"}),
            thought_signature: None,
        }],
    );
    let before = guard.message_count();
    let calls_before_fix = provider.calls.load(Ordering::SeqCst);
    let (fixed, _) = execute(&mut guard, "fix", &[]).await.unwrap();
    assert_eq!(fixed["session_id"], session_id);
    assert_eq!(fixed["repaired_tool_outputs"], 1);
    assert_eq!(fixed["history_preserved"], true);
    assert!(guard.message_count() >= before);
    assert_eq!(provider.calls.load(Ordering::SeqCst), calls_before_fix);
    let (fixed_again, _) = execute(&mut guard, "fix", &[]).await.unwrap();
    assert_eq!(fixed_again["repaired_tool_outputs"], 0);

    let other = "session_other_remote";
    let (other_status, _) = control(other, "poke", &["status".into()]).unwrap().unwrap();
    assert_eq!(other_status["poke_enabled"], false);
    assert!(!state_path(other).unwrap().exists(), "status is read-only");
}

#[test]
fn live_background_merge_keeps_running_await_dependencies() {
    let mut snapshot = open_snapshot();
    snapshot.todos[0].waiting_on = vec!["await-swarm-1".into()];
    snapshot.running_background_tasks = vec!["await-swarm-1".into()];
    merge_live_background_tasks(&mut snapshot, vec!["bg-other".into()]);
    assert!(
        snapshot
            .running_background_tasks
            .iter()
            .any(|id| id == "await-swarm-1")
    );
    let mut state = enabled_state();
    assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
}

fn assigned_snapshot(owner: &str) -> todo::followup::TodoSnapshot {
    let mut snapshot = open_snapshot();
    snapshot.session_id = "coordinator".into();
    snapshot.todos[0].assigned_to = Some(owner.into());
    snapshot
}

#[test]
fn todo_assigned_to_a_worker_is_never_poked_by_the_server_loop() {
    let mut state = enabled_state();
    let snapshot = assigned_snapshot("swarm-worker");
    for _ in 0..10 {
        assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
    }
    assert!(
        next_followup(&mut enabled_state(), &assigned_snapshot("coordinator"))
            .follow_up
            .is_some()
    );
}

#[test]
fn running_swarm_members_defer_the_server_loop_poke() {
    let mut state = enabled_state();
    let mut snapshot = open_snapshot();
    snapshot.running_swarm_members = vec!["worker".into()];
    for _ in 0..10 {
        assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
    }
    snapshot.running_swarm_members.clear();
    assert!(next_followup(&mut state, &snapshot).follow_up.is_some());
}

#[test]
fn server_loop_stops_after_a_poke_turn_without_tool_calls() {
    let mut state = enabled_state();
    let snapshot = open_snapshot();
    assert!(next_followup(&mut state, &snapshot).follow_up.is_some());
    state.policy.record_turn(false);
    // The record must survive the persisted state round trip.
    state = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    for _ in 0..5 {
        assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
    }
}

fn stored(content: Vec<ContentBlock>) -> crate::session::StoredMessage {
    crate::session::StoredMessage {
        author: None,
        memory: None,
        codemode: None,
        ask: None,
        attachment_data: None,
        id: "m".into(),
        role: Role::Assistant,
        content: content.into(),
        display_role: None,
        timestamp: None,
        tool_started_at_ms: None,
        tool_duration_ms: None,
        token_usage: None,
    }
}

#[test]
fn turn_tool_call_detection_only_looks_at_new_messages() {
    let text = || ContentBlock::Text {
        text: "nothing to do".into(),
        cache_control: None,
    };
    let tool = || ContentBlock::ToolUse {
        id: "t".into(),
        name: "bash".into(),
        input: json!({}),
        thought_signature: None,
    };
    let history = vec![stored(vec![tool()]), stored(vec![text()])];
    assert!(!turn_had_tool_calls(history.get(2..)), "no new messages");
    let mut with_text = history.clone();
    with_text.push(stored(vec![text()]));
    assert!(
        !turn_had_tool_calls(with_text.get(2..)),
        "old tool use ignored"
    );
    let mut with_tool = with_text.clone();
    with_tool.push(stored(vec![tool()]));
    assert!(turn_had_tool_calls(with_tool.get(2..)));
    assert!(
        turn_had_tool_calls(history.get(5..)),
        "compaction is progress"
    );
}

#[test]
fn user_cancel_suppresses_auto_poke_until_the_user_sends_something() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    initialize_remote_session("cancelled-session", true).unwrap();
    todo::save_todos("cancelled-session", &open_snapshot().todos).unwrap();
    let snapshot = || snapshot("cancelled-session").unwrap();
    let poked = |session: &str| {
        decide_followup(session, &snapshot(), false)
            .unwrap()
            .follow_up
            .is_some()
    };

    set_user_stopped("cancelled-session", true);
    assert!(
        !poked("cancelled-session"),
        "a cancelled turn must not be re-poked"
    );
    assert!(
        !poked("cancelled-session"),
        "the pause lasts until new user input"
    );
    set_user_stopped("cancelled-session", false);
    assert!(
        poked("cancelled-session"),
        "user input resumes continuation"
    );

    // A cancel on a session that never armed poke keeps the host default.
    set_user_stopped("fresh-session", true);
    set_user_stopped("fresh-session", false);
    assert_eq!(
        read_state(&state_path("fresh-session").unwrap())
            .unwrap()
            .poke_enabled,
        crate::config::config().features.auto_poke
    );
}

#[test]
fn poke_pause_rearms_on_next_user_turn_while_explicit_off_stays_off() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    let session_id = "session_escape_rearm_test";
    initialize_remote_session(session_id, true).unwrap();
    todo::save_todos(session_id, &open_snapshot().todos).unwrap();
    assert!(
        read_state(&state_path(session_id).unwrap())
            .unwrap()
            .poke_enabled
    );

    let (paused, _) = control(session_id, "poke", &["pause".into()])
        .unwrap()
        .unwrap();
    assert_eq!(paused["poke_enabled"], false);
    let state = read_state(&state_path(session_id).unwrap()).unwrap();
    let paused_at = state.paused_at_unix_secs.unwrap();
    let initial_fp = state.paused_todo_fingerprint.clone();
    assert!(!state.poke_enabled);
    assert!(state.rearm_on_user_turn);
    assert!(!state.user_prompt_since_pause);

    // Timeout alone without a user prompt does NOT re-arm.
    let mut no_prompt_state = state.clone();
    assert!(
        maybe_rearm_paused_state(
            session_id,
            &mut no_prompt_state,
            paused_at + INTERRUPT_PAUSE_REARM_SECS,
            initial_fp.as_deref()
        )
        .is_none()
    );
    assert!(!no_prompt_state.poke_enabled);

    // A user prompt alone before the 5-minute timeout does NOT re-arm yet,
    // but marks user_prompt_since_pause = true.
    assert!(!rearm_on_user_turn(session_id).unwrap());
    let mut state = read_state(&state_path(session_id).unwrap()).unwrap();
    assert!(!state.poke_enabled);
    assert!(state.user_prompt_since_pause);

    // Once 5 minutes have elapsed AND a user prompt has been sent, it re-arms.
    assert!(
        maybe_rearm_paused_state(
            session_id,
            &mut state,
            paused_at + 10,
            initial_fp.as_deref()
        )
        .is_none()
    );
    assert_eq!(
        maybe_rearm_paused_state(
            session_id,
            &mut state,
            paused_at + INTERRUPT_PAUSE_REARM_SECS,
            initial_fp.as_deref()
        ),
        Some("pause_timeout_and_user_turn")
    );
    assert!(state.poke_enabled);
    assert!(!state.rearm_on_user_turn);
    assert!(!state.user_prompt_since_pause);

    control(session_id, "poke", &["on".into()])
        .unwrap()
        .unwrap();
    let (stopped, _) = control(session_id, "poke", &["off".into()])
        .unwrap()
        .unwrap();
    assert_eq!(stopped["poke_enabled"], false);
    assert!(!rearm_on_user_turn(session_id).unwrap());
    let state = read_state(&state_path(session_id).unwrap()).unwrap();
    assert!(!state.poke_enabled);
    assert!(!state.rearm_on_user_turn);

    control(session_id, "poke", &["pause".into()])
        .unwrap()
        .unwrap();
    assert!(!rearm_on_user_turn(session_id).unwrap());
    assert!(
        !read_state(&state_path(session_id).unwrap())
            .unwrap()
            .poke_enabled
    );

    control(session_id, "poke", &["on".into()])
        .unwrap()
        .unwrap();
    control(session_id, "poke", &["pause".into()])
        .unwrap()
        .unwrap();
    let mut state = read_state(&state_path(session_id).unwrap()).unwrap();
    assert_eq!(
        maybe_rearm_paused_state(
            session_id,
            &mut state,
            paused_at + 1,
            Some("[{\"changed\":true}]")
        ),
        Some("todos_updated_after_interrupt")
    );
    assert!(state.poke_enabled);
}
