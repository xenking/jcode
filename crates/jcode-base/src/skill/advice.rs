//! Skill advice: a background judge proposes one skill the user can start,
//! and every pinned mode that declares `states` reports its current state.
//!
//! Nothing here touches model input. The per-session state lives in its own
//! file beside the session, so judge results, dismissals and mutes never wait
//! for the agent lock and never change a provider request. Callers load the
//! session's todos and pass them in as a [`TodoView`].

use super::SkillRegistry;
use anyhow::Result;
use jcode_protocol::SkillAdvice;
use jcode_task_types::TodoItem;
use std::path::PathBuf;

mod judge;
mod mode_state;
mod state;

pub use judge::TurnDigest;
use judge::{Candidate, PinnedMode, parse_verdict};
use state::AdviceState;

#[cfg(test)]
#[path = "advice_tests.rs"]
mod tests;

/// The session's todo list and plan title, as advice reads them.
#[derive(Debug, Clone, Default)]
pub struct TodoView {
    todos: Vec<TodoItem>,
    plan_title: String,
}

impl TodoView {
    pub fn new(todos: Vec<TodoItem>, plan_title: Option<String>) -> Self {
        Self {
            todos,
            plan_title: plan_title.unwrap_or_default(),
        }
    }

    /// Identity of the work in progress, so a dismissal lasts for this task
    /// only: the plan title plus the active phase.
    fn task(&self) -> String {
        mode_state::task_key(&self.plan_title, &self.todos)
    }

    /// What clients show for `state` with these todos.
    fn advise(&self, state: &AdviceState) -> SkillAdvice {
        state.snapshot(&self.todos)
    }
}

/// One due judge call: its prompts and what it needs to apply the reply.
#[derive(Debug, Clone)]
pub struct JudgeRequest {
    user: String,
    candidates: Vec<Candidate>,
    task: String,
}

impl JudgeRequest {
    pub fn system_prompt(&self) -> &'static str {
        judge::SYSTEM
    }

    pub fn user_prompt(&self) -> &str {
        &self.user
    }

    /// Apply the judge's reply. A malformed reply is an error and changes
    /// nothing.
    pub fn apply(&self, session_id: &str, reply: &str, min_confidence: f64) -> Result<()> {
        let verdict = parse_verdict(reply)?;
        update(session_id, |state| {
            state.apply_verdict(&verdict, &self.candidates, min_confidence, &self.task)
        })
    }
}

/// Count one completed user-driven turn and, when the judge is due and has
/// something to decide, return its request. `turns` builds the digest of
/// recent turns and runs only when the judge is due. `active` is never
/// proposed.
pub fn plan_judge(
    session_id: &str,
    every_turns: u32,
    todos: &TodoView,
    registry: &SkillRegistry,
    active: Option<&str>,
    turns: impl FnOnce() -> Vec<TurnDigest>,
) -> Result<Option<JudgeRequest>> {
    let task = todos.task();
    if !update(session_id, |state| state.note_turn(every_turns, &task))? {
        return Ok(None);
    }
    let Some(input) = load(session_id).judge_input(registry, &task, active) else {
        return Ok(None);
    };
    let input = input.with_turns(turns());
    Ok(Some(JudgeRequest {
        user: input.render(),
        candidates: input.into_candidates(),
        task,
    }))
}

/// Mirror the session's pinned modes with their declared states. Pinned
/// skills count as used, which resolves a suggestion the user just accepted.
pub fn record_pins(session_id: &str, registry: &SkillRegistry, pinned: &[String]) -> Result<()> {
    let modes = PinnedMode::from_registry(registry, pinned);
    update(session_id, |state| state.sync_pins(modes))
}

/// Record a skill loaded or invoked this session. It is never proposed.
pub fn record_used(session_id: &str, skill: &str) -> Result<()> {
    update(session_id, |state| state.mark_used(skill))
}

/// Accept the pending suggestion `id`. Returns the suggested skill name, or
/// `None` for an unknown or stale id, which changes nothing. The skill counts
/// as used and the suggestion is cleared.
pub fn accept(session_id: &str, id: &str) -> Result<Option<String>> {
    update(session_id, |state| state.accept(id))
}

/// Dismiss suggestion `id` for the current task, optionally muting the
/// session. Returns whether anything changed: a stale id with no mute does
/// not.
pub fn dismiss(session_id: &str, id: &str, mute: bool, todos: &TodoView) -> Result<bool> {
    let task = todos.task();
    update(session_id, |state| state.dismiss(id, mute, &task))
}

/// Mute or unmute suggestions for the rest of the session.
pub fn set_muted(session_id: &str, muted: bool) -> Result<()> {
    update(session_id, |state| state.set_muted(muted))
}

/// Client snapshot for a session.
pub fn snapshot(session_id: &str, todos: &TodoView) -> SkillAdvice {
    let state = load(session_id);
    if state == AdviceState::default() {
        return SkillAdvice::default();
    }
    todos.advise(&state)
}

fn store_path(session_id: &str) -> Result<PathBuf> {
    anyhow::ensure!(
        !session_id.is_empty()
            && session_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "invalid session id for skill advice"
    );
    Ok(crate::storage::jcode_dir()?
        .join("skill_advice")
        .join(format!("{session_id}.json")))
}

/// The session's advice state. A missing or unreadable file is empty.
fn load(session_id: &str) -> AdviceState {
    store_path(session_id)
        .ok()
        .filter(|path| path.exists())
        .and_then(|path| crate::storage::read_json(&path).ok())
        .unwrap_or_default()
}

/// Read, change and persist the session's advice state under one lock, and
/// tell clients when what they show may have changed.
fn update<R>(session_id: &str, f: impl FnOnce(&mut AdviceState) -> R) -> Result<R> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = store_path(session_id)?;
    let before = load(session_id);
    let mut state = before.clone();
    let result = f(&mut state);
    if state != before {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        crate::storage::write_json_fast(&path, &state)?;
        if !state.looks_like(&before) {
            crate::bus::Bus::global().publish(crate::bus::BusEvent::SkillAdviceUpdated(
                session_id.to_owned(),
            ));
        }
    }
    Ok(result)
}
