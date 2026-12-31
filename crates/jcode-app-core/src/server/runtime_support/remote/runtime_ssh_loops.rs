//! Daemon-owned turn-end continuation for every client. The persisted session
//! policy owns auto-poke and workflow follow-ups, including while disconnected.
//! Clients only control and display this state.
use crate::protocol::{ServerEvent, SessionFollowupPolicy};
use crate::{agent::Agent, todo};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
use tokio::sync::mpsc;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Workflow {
    kind: String,
    plan_only: bool,
    focus: Option<String>,
    active: bool,
}

const INTERRUPT_PAUSE_REARM_SECS: u64 = 5 * 60;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct LoopState {
    version: u32,
    poke_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    todo_reminders: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    todo_gate_digest: Option<bool>,
    rearm_on_user_turn: bool,
    user_prompt_since_pause: bool,
    paused_at_unix_secs: Option<u64>,
    paused_todo_fingerprint: Option<String>,
    workflow: Option<Workflow>,
    policy: todo::followup::FollowUpPolicy,
    turns: u64,
    last_notice: Option<String>,
    /// The user cancelled the last turn: no daemon continuation until the user
    /// sends something new.
    user_stopped: bool,
    /// When the model was last flagged for sync wait. The model-facing window
    /// restarts here so each flag needs a fresh bad stretch. The TUI row does
    /// not reset.
    sync_wait_flagged_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl Default for LoopState {
    fn default() -> Self {
        Self {
            version: 1,
            poke_enabled: false,
            todo_reminders: None,
            todo_gate_digest: None,
            rearm_on_user_turn: false,
            user_prompt_since_pause: false,
            paused_at_unix_secs: None,
            paused_todo_fingerprint: None,
            workflow: None,
            policy: todo::followup::FollowUpPolicy::new(false),
            turns: 0,
            last_notice: None,
            user_stopped: false,
            sync_wait_flagged_at: None,
        }
    }
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn todo_fingerprint(session_id: &str) -> Option<String> {
    let todos = match todo::load_todos(session_id) {
        Ok(todos) => todos,
        Err(error) => {
            crate::logging::warn(&format!(
                "Cannot load loop todo fingerprint for {session_id}: {error}"
            ));
            return None;
        }
    };
    match serde_json::to_string(&todos) {
        Ok(fingerprint) => Some(fingerprint),
        Err(error) => {
            crate::logging::warn(&format!(
                "Cannot serialize loop todo fingerprint for {session_id}: {error}"
            ));
            None
        }
    }
}

fn rearm_state(state: &mut LoopState) {
    state.rearm_on_user_turn = false;
    state.user_prompt_since_pause = false;
    state.paused_at_unix_secs = None;
    state.paused_todo_fingerprint = None;
    state.poke_enabled = true;
    state.policy = todo::followup::FollowUpPolicy::new(true);
    state.last_notice = None;
}

fn state_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn state_path_at(root: &Path, session_id: &str) -> Result<PathBuf> {
    if session_id.is_empty()
        || !session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        bail!("Invalid runtime session ID");
    }
    Ok(root.join("remote-loops").join(format!("{session_id}.json")))
}

fn state_path(session_id: &str) -> Result<PathBuf> {
    state_path_at(&crate::storage::jcode_dir()?, session_id)
}

fn with_state_file<T>(session_id: &str, action: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    super::run_blocking_io(|| {
        let _lock = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        let path = state_path(session_id)?;
        action(&path)
    })
}

fn read_state(path: &Path) -> Result<LoopState> {
    if !path.exists() {
        return Ok(LoopState::default());
    }
    let state: LoopState =
        crate::storage::read_json(path).context("Cannot read persisted remote loop state")?;
    state.validated_version()
}

impl LoopState {
    fn initial(enabled: bool) -> Self {
        Self {
            poke_enabled: enabled,
            policy: todo::followup::FollowUpPolicy::new(enabled),
            ..Default::default()
        }
    }

    fn validated_version(self) -> Result<Self> {
        if self.version != 1 {
            bail!("Unsupported remote loop state version {}", self.version);
        }
        Ok(self)
    }

    fn effective_policy(&self) -> SessionFollowupPolicy {
        let features = &crate::config::config().features;
        SessionFollowupPolicy {
            todo_reminders: self.todo_reminders.unwrap_or(features.todo_reminders),
            auto_poke: self.poke_enabled,
            todo_gate_digest: self.todo_gate_digest.unwrap_or(features.todo_gate_digest),
        }
    }
}

pub(crate) fn todo_reminders_enabled(session_id: &str) -> bool {
    state_path(session_id)
        .and_then(|path| read_state(&path))
        .is_ok_and(|state| state.effective_policy().todo_reminders)
}

pub(super) fn set_followup_policy(session_id: &str, policy: SessionFollowupPolicy) -> Result<()> {
    update_state(session_id, |state| {
        state.todo_reminders = Some(policy.todo_reminders);
        state.todo_gate_digest = Some(policy.todo_gate_digest);
        if state.poke_enabled != policy.auto_poke || state.rearm_on_user_turn {
            if policy.auto_poke {
                rearm_state(state);
            } else {
                state.poke_enabled = false;
                state.rearm_on_user_turn = false;
                state.user_prompt_since_pause = false;
                state.paused_at_unix_secs = None;
                state.paused_todo_fingerprint = None;
                state.policy.disable();
            }
            if let Some(workflow) = &mut state.workflow {
                workflow.active = policy.auto_poke;
            }
        }
        state
            .policy
            .set_gate_digest_enabled(policy.todo_gate_digest);
        Ok(())
    })?;
    if !policy.auto_poke {
        cancel_todo_reminders(session_id);
    } else if !policy.todo_gate_digest {
        crate::reminder_queue::remove_subject(session_id, "todo-review");
    }
    Ok(())
}

pub(super) fn followup_policy_command(
    session_id: &str,
    args: &[String],
) -> Result<(Value, String)> {
    let policy = match args {
        [] => return read_followup_policy_command(session_id),
        [policy] => {
            set_followup_policy(session_id, serde_json::from_str(policy)?)?;
            read_state(&state_path(session_id)?)?.effective_policy()
        }
        _ => bail!("Expected no arguments or one complete follow-up policy JSON object"),
    };
    Ok((serde_json::to_value(policy)?, String::new()))
}

pub(super) fn read_followup_policy_command(session_id: &str) -> Result<(Value, String)> {
    Ok((
        serde_json::to_value(followup_policy_snapshot(session_id)?)?,
        String::new(),
    ))
}

fn followup_policy_snapshot(session_id: &str) -> Result<SessionFollowupPolicy> {
    let _lock = state_lock().lock().unwrap_or_else(|p| p.into_inner());
    let path = state_path(session_id)?;
    // Match storage::read_json decoding without its recovery write.
    let state = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str::<LoopState>(&text)
            .or_else(|primary_error| {
                let Ok(backup) = std::fs::read_to_string(path.with_extension("bak")) else {
                    return Err(primary_error);
                };
                serde_json::from_str(&backup).map_err(|_| primary_error)
            })
            .context("Cannot read persisted remote loop state")?
            .validated_version()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => LoopState {
            poke_enabled: crate::config::config().features.auto_poke,
            ..LoopState::default()
        },
        Err(error) => return Err(error).context("Cannot read persisted remote loop state"),
    };
    Ok(state.effective_policy())
}

/// Initialize daemon continuation once for any session. Never re-arm an explicit
/// /poke off or reset completion gates when another client attaches.
pub(super) fn initialize_remote_session(session_id: &str, enabled: bool) -> Result<()> {
    with_state_file(session_id, |path| {
        if path.exists() {
            return Ok(());
        }
        crate::storage::write_json(path, &LoopState::initial(enabled))
    })
}

/// Cancel pauses daemon continuation until the next user prompt.
pub(in crate::server) fn set_user_stopped(session_id: &str, stopped: bool) {
    if stopped {
        cancel_todo_reminders(session_id);
    }
    // Keep stop and resume ordered without blocking unrelated client streams.
    let result = super::run_blocking_io(|| persist_user_stopped(session_id, stopped));
    if let Err(error) = result {
        crate::logging::warn(&format!(
            "Cannot record user stop for {session_id}: {error:#}"
        ));
    }
}

fn persist_user_stopped(session_id: &str, stopped: bool) -> Result<bool> {
    let _lock = state_lock().lock().unwrap_or_else(|p| p.into_inner());
    let path = state_path(session_id)?;
    let exists = path.exists();
    let mut state = if exists {
        read_state(&path)?
    } else {
        LoopState::initial(crate::config::config().features.auto_poke)
    };
    let changed = state.user_stopped != stopped;
    state.user_stopped = stopped;
    let prompt = !stopped && state.rearm_on_user_turn;
    let first_prompt = prompt && !state.user_prompt_since_pause;
    let rearmed = if prompt {
        state.user_prompt_since_pause = true;
        let fingerprint = todo_fingerprint(session_id);
        maybe_rearm_paused_state(
            session_id,
            &mut state,
            now_unix_secs(),
            fingerprint.as_deref(),
        )
        .is_some()
    } else {
        false
    };
    if !exists || changed || first_prompt || rearmed {
        crate::storage::write_json(&path, &state)?;
    }
    Ok(rearmed)
}

fn maybe_rearm_paused_state(
    session_id: &str,
    state: &mut LoopState,
    now_secs: u64,
    current_todo_fp: Option<&str>,
) -> Option<&'static str> {
    if !state.rearm_on_user_turn {
        return None;
    }
    let elapsed_ready = state
        .paused_at_unix_secs
        .is_some_and(|paused_at| now_secs.saturating_sub(paused_at) >= INTERRUPT_PAUSE_REARM_SECS);
    let todos_changed = state.paused_todo_fingerprint.as_deref() != current_todo_fp;
    let reason = if todos_changed {
        "todos_updated_after_interrupt"
    } else if elapsed_ready && state.user_prompt_since_pause {
        "pause_timeout_and_user_turn"
    } else {
        return None;
    };
    rearm_state(state);
    crate::logging::info(&format!(
        "AUTO_POKE_DECISION owner=daemon session={session_id} action=rearm reason={reason}"
    ));
    Some(reason)
}

fn update_state<T>(
    session_id: &str,
    action: impl FnOnce(&mut LoopState) -> Result<T>,
) -> Result<T> {
    with_state_file(session_id, |path| {
        let mut state = read_state(path)?;
        let value = action(&mut state)?;
        crate::storage::write_json(path, &state)?;
        Ok(value)
    })
}

pub(super) fn handles(command: &str) -> bool {
    matches!(command, "poke" | "improve" | "refactor" | "fix")
}

fn status_data(session_id: &str, state: &LoopState) -> Result<Value> {
    let todos = todo::load_todos(session_id)?;
    Ok(
        json!({"session_id": session_id, "poke_enabled": state.poke_enabled,
        "workflow": state.workflow, "turns": state.turns, "last_notice": state.last_notice,
        "todos": todos, "server_owned": true}),
    )
}

fn status_result(session_id: &str, state: &LoopState) -> Result<(Value, String)> {
    let data = status_data(session_id, state)?;
    Ok((data.clone(), serde_json::to_string_pretty(&data)?))
}

fn is_poke_restart(args: &[String]) -> bool {
    args.is_empty() || matches!(args, [action] if matches!(action.as_str(), "continue" | "resume"))
}

/// A busy session can arm continuation, but must not dispatch a second turn.
pub(super) fn control_for_turn(
    session_id: &str,
    command: &str,
    args: &[String],
    busy: bool,
) -> Result<Option<(Value, String)>> {
    if busy && command == "poke" && is_poke_restart(args) {
        return control(session_id, command, &["on".into()]);
    }
    control(session_id, command, args)
}

/// Status and stop do not need the Agent mutex. A user can disarm a loop while
/// its current model/tool turn is running. Stopping never cancels unrelated work.
pub(super) fn control(
    session_id: &str,
    command: &str,
    args: &[String],
) -> Result<Option<(Value, String)>> {
    if !matches!(command, "poke" | "improve" | "refactor") {
        return Ok(None);
    }
    let [action] = args else {
        return Ok(None);
    };
    if action == "status" {
        let _lock = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        return status_result(session_id, &read_state(&state_path(session_id)?)?).map(Some);
    }
    if command == "poke" && action == "on" {
        return update_state(session_id, |state| {
            state.rearm_on_user_turn = false;
            state.user_prompt_since_pause = false;
            state.paused_at_unix_secs = None;
            state.paused_todo_fingerprint = None;
            if !state.poke_enabled {
                state.poke_enabled = true;
                state.policy = todo::followup::FollowUpPolicy::new(true);
            }
            if let Some(workflow) = state.workflow.as_mut() {
                workflow.active = true;
            }
            let message =
                "Daemon auto-poke enabled. Continuation will be checked at the next turn boundary."
                    .to_string();
            state.last_notice = Some(message.clone());
            let data = status_data(session_id, state)?;
            Ok(Some((data, message)))
        });
    }
    if command == "poke" && action == "pause" {
        cancel_todo_reminders(session_id);
        return update_state(session_id, |state| {
            if state.poke_enabled {
                state.rearm_on_user_turn = true;
                state.user_prompt_since_pause = false;
                state.paused_at_unix_secs = Some(now_unix_secs());
                state.paused_todo_fingerprint = todo_fingerprint(session_id);
            }
            state.poke_enabled = false;
            if let Some(workflow) = state.workflow.as_mut() {
                workflow.active = false;
            }
            state.policy.disable();
            let message =
                "Paused /poke until your next message. The current turn is not cancelled."
                    .to_string();
            state.last_notice = Some(message.clone());
            let data = status_data(session_id, state)?;
            Ok(Some((data, message)))
        });
    }
    if !matches!(action.as_str(), "off" | "stop") {
        return Ok(None);
    }
    update_state(session_id, |state| {
        if command == "poke" {
            state.poke_enabled = false;
            state.rearm_on_user_turn = false;
            state.user_prompt_since_pause = false;
            state.paused_at_unix_secs = None;
            state.paused_todo_fingerprint = None;
            if let Some(workflow) = state.workflow.as_mut() {
                workflow.active = false;
            }
        } else if let Some(workflow) = state.workflow.as_mut().filter(|w| w.kind == command) {
            workflow.active = false;
        } else {
            return status_result(session_id, state).map(Some);
        }
        cancel_todo_reminders(session_id);
        // Workflow stop disarms its own continuation. Explicit poke mode can
        // still continue independent todos only when no workflow owns them.
        state.policy.disable();
        state.last_notice = Some(format!(
            "Stopped /{command} at the next turn boundary. The current turn is not cancelled."
        ));
        let data = status_data(session_id, state)?;
        Ok(Some((
            data,
            state.last_notice.as_deref().unwrap_or("").to_owned(),
        )))
    })
}

fn cancel_todo_reminders(session: &str) {
    for subject in ["todo", "todo-review"] {
        crate::reminder_queue::remove_subject(session, subject);
    }
}

fn launch_prompt(workflow: &Workflow, resume: bool) -> String {
    let aim = if workflow.kind == "refactor" {
        "behavior-preserving refactors, module boundaries, dead code and test isolation"
    } else {
        "high-leverage reliability, UX, tests and measurable performance improvements"
    };
    let focus = workflow
        .focus
        .as_deref()
        .unwrap_or("the repository's highest-leverage safe opportunities");
    let execution = if workflow.plan_only {
        "Plan only. Do not edit files, apply patches, or change git state. Stop after a ranked plan and rationale."
    } else {
        "Implement the strongest safe items and validate meaningful changes. Reassess after each batch. Stop at diminishing returns, do not invent busywork or perform speculative rewrites."
    };
    let review = if workflow.kind == "refactor" && !workflow.plan_only {
        " After a meaningful batch, get one independent read-only review, explicitly forbidding edits or git changes, then address valid findings."
    } else {
        ""
    };
    format!(
        "{} server-owned {} workflow in this session. Inspect the current code and git state. Focus: {focus}. Prioritize {aim}. Read existing todos before updating them into a ranked, scoped plan of 3-7 worthwhile items. {execution}{review} Preserve unrelated work and accurately maintain the todo state.",
        if resume {
            "Resume the persisted"
        } else {
            "Start a"
        },
        workflow.kind
    )
}

/// Structured execution, never arbitrary slash-prompt fallthrough. next_prompt
/// is a server-generated work item that the runtime dispatcher launches on the
/// remote Agent using its normal turn lifecycle after dropping the Agent lock.
pub(super) async fn execute(
    agent: &mut Agent,
    command: &str,
    args: &[String],
) -> Result<(Value, String)> {
    let session_id = agent.session_id().to_string();
    if let Some(result) = control(&session_id, command, args)? {
        return Ok(result);
    }
    if command == "fix" {
        if !args.is_empty() {
            bail!("Usage: /fix");
        }
        let data = agent.recover_runtime_context()?;
        let message = format!(
            "Recovered remote runtime context in session `{session_id}` without clearing history. Repaired {} missing tool outputs and reset provider resume/cache state. {}",
            data["repaired_tool_outputs"],
            data["compaction_message"].as_str().unwrap_or("")
        );
        return Ok((data, message));
    }
    if command == "poke" {
        if !is_poke_restart(args) {
            bail!("Usage: /poke [on|off|status|continue]");
        }
        return update_state(&session_id, |state| {
            state.poke_enabled = true;
            state.policy = todo::followup::FollowUpPolicy::new(true);
            state.last_notice = None;
            if let Some(workflow) = state.workflow.as_mut() {
                workflow.active = true;
            }
            let snapshot = snapshot(&session_id)?;
            let decision = state.policy.decide(&snapshot);
            apply_effects(&session_id, &decision.effects)?;
            let next_prompt = decision.follow_up.as_ref().map(|f| f.message.clone());
            state.last_notice = decision.follow_up.map(|f| f.notice).or(decision.notice);
            let mut data = status_data(&session_id, state)?;
            if let Some(prompt) = next_prompt {
                data["next_prompt"] = json!(prompt);
            }
            let message = state.last_notice.clone().unwrap_or_else(|| {
                "Remote poke enabled. No actionable todo continuation is needed.".into()
            });
            Ok((data, message))
        });
    }
    if !matches!(command, "improve" | "refactor") {
        bail!("Unsupported remote loop command: {command}");
    }
    let resume = args
        .first()
        .is_some_and(|a| matches!(a.as_str(), "resume" | "continue"));
    if args.len() > 1
        && args.first().is_some_and(|a| {
            matches!(
                a.as_str(),
                "status" | "stop" | "off" | "resume" | "continue"
            )
        })
    {
        bail!("Usage: /{command} [focus|plan [focus]|resume|status|stop]");
    }
    update_state(&session_id, |state| {
        if resume {
            let workflow = state
                .workflow
                .as_mut()
                .filter(|w| w.kind == command)
                .context("No persisted workflow of this kind to resume. Start one first.")?;
            workflow.active = true;
        } else {
            let plan_only = args.first().is_some_and(|a| a == "plan");
            let focus_args = if plan_only { &args[1..] } else { args };
            let focus = (!focus_args.is_empty()).then(|| focus_args.join(" "));
            state.workflow = Some(Workflow {
                kind: command.into(),
                plan_only,
                focus,
                active: true,
            });
        }
        let workflow = state
            .workflow
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Workflow was not initialized"))?;
        state.policy = todo::followup::FollowUpPolicy::new(!workflow.plan_only);
        let prompt = launch_prompt(workflow, resume);
        state.last_notice = Some(format!(
            "{} remote /{command}{} workflow.",
            if resume { "Resumed" } else { "Started" },
            if workflow.plan_only { " planning" } else { "" }
        ));
        let mut data = status_data(&session_id, state)?;
        data["next_prompt"] = json!(prompt);
        Ok((data, state.last_notice.as_deref().unwrap_or("").to_owned()))
    })
}

/// Only recent work counts, so an old slow stretch does not nag forever.
const SYNC_WAIT_WINDOW_SECS: i64 = 30 * 60;
/// Gaps longer than this between messages are idle time, not work.
const SYNC_WAIT_IDLE_GAP_MS: u64 = 10 * 60 * 1000;

/// Sync-wait sample over the recent window: tool time spent in waiting tools
/// against active wall time between messages.
pub(super) fn recent_sync_wait<'a>(
    messages: impl IntoIterator<Item = &'a crate::session::StoredMessage>,
    now: chrono::DateTime<chrono::Utc>,
    since: Option<chrono::DateTime<chrono::Utc>>,
) -> todo::sync_wait::SyncWaitSample {
    use crate::message::ContentBlock;
    let window_start = now - chrono::Duration::seconds(SYNC_WAIT_WINDOW_SECS);
    let cutoff = since.map_or(window_start, |since| since.max(window_start));
    let mut tool_names = std::collections::HashMap::new();
    let mut sample = todo::sync_wait::SyncWaitSample::default();
    let mut previous: Option<chrono::DateTime<chrono::Utc>> = None;
    for message in messages {
        for block in message.content.iter() {
            if let ContentBlock::ToolUse { id, name, .. } = block {
                tool_names.insert(id.clone(), name.clone());
            }
        }
        let Some(at) = message.timestamp else {
            continue;
        };
        if at < cutoff {
            previous = Some(at);
            continue;
        }
        if let Some(before) = previous {
            let gap = (at - before).num_milliseconds().max(0) as u64;
            let tool_ms = message.tool_duration_ms.unwrap_or(0);
            sample.active_ms += gap.min(SYNC_WAIT_IDLE_GAP_MS.max(tool_ms));
        }
        previous = Some(at);
        let waited = message.content.iter().any(|block| {
            matches!(block, ContentBlock::ToolResult { tool_use_id, .. }
                if tool_names.get(tool_use_id).is_some_and(|name| todo::sync_wait::is_sync_wait_tool(name)))
        });
        if waited {
            sample.sync_ms += message.tool_duration_ms.unwrap_or(0);
        }
    }
    sample
}

/// Independent of todo follow-ups: when recent work is dominated by tool
/// waits, queue a visible system note for the model and restart the window.
pub(super) fn maybe_flag_sync_wait(
    agent: &Agent,
    session_id: &str,
    snapshot: &todo::followup::TodoSnapshot,
    event_tx: &mpsc::UnboundedSender<ServerEvent>,
) -> Result<()> {
    let now = chrono::Utc::now();
    let imbalanced = todo::throughput::imbalance_nudge(&snapshot.todos).is_some();
    let flagged = with_state_file(session_id, |path| {
        let mut state = read_state(path)?;
        let sample = recent_sync_wait(agent.iter_messages_from(0), now, state.sync_wait_flagged_at);
        let note = todo::sync_wait::sync_wait_nudge(&sample, imbalanced);
        if note.is_some() {
            state.sync_wait_flagged_at = Some(now);
            crate::storage::write_json(path, &state)?;
        }
        Ok(note.map(|note| (note, sample)))
    })?;
    let Some((note, sample)) = flagged else {
        return Ok(());
    };
    let pct = sample.percent().unwrap_or(0);
    crate::server::client_writer::send_client_event_best_effort(
        event_tx,
        ServerEvent::Notification {
            from_session: "runtime".into(),
            from_name: Some("sync wait".into()),
            notification_type: crate::protocol::NotificationType::Message {
                scope: Some("runtime".into()),
                channel: None,
                tldr: None,
            },
            message: format!(
                "⏳ Sync wait flag injected: {pct}% of recent working time spent waiting on tools."
            ),
        },
        "sync wait notification",
    );
    agent.queue_soft_interrupt(
        note,
        Vec::new(),
        false,
        jcode_agent_runtime::SoftInterruptSource::System,
    );
    Ok(())
}

pub(super) fn snapshot(session_id: &str) -> Result<todo::followup::TodoSnapshot> {
    Ok(todo::store::load_snapshot(
        &crate::storage::jcode_dir()?,
        session_id,
    ))
}

/// `load_snapshot` already resolved durable `await_members` dependencies.
/// Live process-backed tasks extend that set and must never replace it, or a
/// todo waiting on a pending swarm await is poked as actionable.
pub(super) fn merge_live_background_tasks(
    snapshot: &mut todo::followup::TodoSnapshot,
    live: Vec<String>,
) {
    for id in live {
        if !snapshot.running_background_tasks.contains(&id) {
            snapshot.running_background_tasks.push(id);
        }
    }
}

/// A turn that ended with a background await in flight is waiting, not idle.
/// The await's wake re-enters this loop with fresh state.
#[cfg(test)]
pub(super) fn session_has_pending_await(session_id: &str) -> bool {
    super::pending_await_members_for_session(session_id)
        .iter()
        .any(|state| state.background && state.wake && state.is_pending())
}

/// Whether the turn that appended `messages[before..]` called any tool. A
/// shrunken transcript (compaction) is treated as progress, never as a stall.
/// A `user_response` call is the turn's reply, not work, so it does not count.
pub(super) fn turn_had_tool_calls<'a>(
    new: Option<impl IntoIterator<Item = &'a crate::session::StoredMessage>>,
) -> bool {
    let Some(new) = new else {
        return true;
    };
    new.into_iter().any(|message| {
        message.content.iter().any(|block| {
            matches!(block, crate::message::ContentBlock::ToolUse { name, .. }
                if name != jcode_session_types::assistant_text::USER_RESPONSE_TOOL)
        })
    })
}

pub(super) fn apply_effects(session_id: &str, effects: &todo::followup::TodoEffects) -> Result<()> {
    if effects.clear_gate_observations {
        todo::clear_gate_observations(session_id)?;
    }
    if effects.mark_long_session_review_delivered {
        todo::take_long_session_review_if_due(session_id)?;
    }
    Ok(())
}

fn next_followup_after_turn(
    state: &mut LoopState,
    snapshot: &todo::followup::TodoSnapshot,
    reload_continuation: bool,
    awaiting_delivery: impl FnOnce() -> bool,
) -> todo::followup::Decision {
    if state.user_stopped {
        return Default::default();
    }
    let suppression_notice = if state.rearm_on_user_turn && !state.poke_enabled {
        Some("auto-poke is paused. Use /poke to resume now.".into())
    } else if let Some(workflow) = &state.workflow {
        if !workflow.active {
            Some(format!(
                "/{} is stopped. Use /{} resume to continue.",
                workflow.kind, workflow.kind
            ))
        } else if workflow.plan_only {
            Some(format!("/{} is in plan-only mode.", workflow.kind))
        } else {
            None
        }
    } else if !state.poke_enabled {
        Some("auto-poke is off. Use /poke on to enable it.".into())
    } else {
        None
    }
    .map(|reason| format!("Auto-poke skipped: {reason}"));
    if reload_continuation || suppression_notice.is_some() {
        // These paths bypass the policy decision, but completion still ends
        // the notice cycle. A resumed turn itself must not dispatch a poke.
        if !snapshot
            .todos
            .iter()
            .any(todo::followup::is_incomplete_todo)
        {
            state.policy.clear_skip_notice();
            if suppression_notice.is_some() && state.last_notice == suppression_notice {
                state.last_notice = None;
            }
            return Default::default();
        }
        if reload_continuation {
            return Default::default();
        }
    }
    let decision = if let Some(notice) = suppression_notice {
        todo::followup::Decision {
            notice: (state.last_notice.as_deref() != Some(notice.as_str())).then_some(notice),
            ..Default::default()
        }
    } else {
        state
            .policy
            .decide_with_reminder_queue(snapshot, true, awaiting_delivery)
    };
    state.turns += u64::from(decision.follow_up.is_some());
    if let Some(notice) = decision
        .follow_up
        .as_ref()
        .map(|f| f.notice.clone())
        .or_else(|| decision.notice.clone())
    {
        state.last_notice = Some(notice);
    }
    decision
}

pub(super) fn decide_followup(
    session_id: &str,
    snapshot: &todo::followup::TodoSnapshot,
    reload: bool,
) -> Result<todo::followup::Decision> {
    let current_todo_fp = todo_fingerprint(session_id);
    update_state(session_id, |state| {
        maybe_rearm_paused_state(
            session_id,
            state,
            now_unix_secs(),
            current_todo_fp.as_deref(),
        );
        state
            .policy
            .set_gate_digest_enabled(state.effective_policy().todo_gate_digest);
        Ok(next_followup_after_turn(state, snapshot, reload, || {
            crate::reminder_queue::todo_awaits_delivery(session_id)
        }))
    })
}

pub(super) fn record_followup(session_id: &str, had_tool_calls: bool) -> Result<()> {
    update_state(session_id, |state| {
        state.policy.record_turn(had_tool_calls);
        Ok(())
    })
}

fn record_followup_error(state: &mut LoopState, error: &dyn std::fmt::Display) {
    if state.user_stopped || state.rearm_on_user_turn {
        return;
    }
    if let Some(workflow) = state.workflow.as_mut() {
        if !workflow.active {
            return;
        }
        workflow.active = false;
        state.last_notice = Some(format!(
            "Paused after runtime error: {error}. Use /{} resume after recovery.",
            workflow.kind
        ));
    } else if state.poke_enabled {
        state.last_notice = Some(format!(
            "Follow-up failed: {error}. Auto-poke remains enabled for the next successful turn."
        ));
    }
}

pub(super) fn pause_followups(session_id: &str, error: &anyhow::Error) -> Result<()> {
    update_state(session_id, |state| {
        record_followup_error(state, error);
        Ok(())
    })
}

#[cfg(test)]
#[path = "runtime_ssh_loops_tests.rs"]
mod tests;
