//! Skill advice: a background judge proposes one skill the user can start,
//! and every pinned mode that declares `states` reports its current state.
//!
//! Nothing here touches model input. The per-session state lives in its own
//! file beside the session, so judge results, dismissals and mutes never wait
//! for the agent lock and never change a provider request.

use super::{SkillRegistry, SkillState};
use crate::todo::TodoItem;
use anyhow::Result;
use jcode_protocol::{ModeState, ModeStateSource, SkillAdvice, SkillSuggestion};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

mod judge;
mod mode_state;

pub use judge::{JudgeInput, JudgeVerdict, TurnDigest, parse_verdict, render_prompt};

#[cfg(test)]
#[path = "advice_tests.rs"]
mod tests;

/// A skill the judge may propose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub name: String,
    pub description: String,
    pub is_mode: bool,
}

/// A pinned mode and the states it declares, mirrored from the session so
/// the advice snapshot can be built without the agent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedMode {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<SkillState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggests: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Dismissal {
    skill: String,
    /// Task the dismissal belongs to (see [`task_key`]).
    task: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredSuggestion {
    id: String,
    skill: String,
    reason: String,
    is_mode: bool,
}

/// Persistent per-session advice state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdviceState {
    muted: bool,
    dismissed: Vec<Dismissal>,
    /// Skills pinned, invoked or loaded at any point in this session.
    used: BTreeSet<String>,
    suggestion: Option<StoredSuggestion>,
    modes: Vec<PinnedMode>,
    /// Mode name to the state id the judge last inferred.
    judge_states: BTreeMap<String, String>,
    /// Completed turns since the judge last ran.
    turns: u32,
    /// Task key seen at the last completed turn.
    task: Option<String>,
    next_id: u64,
}

impl AdviceState {
    pub fn is_muted(&self) -> bool {
        self.muted
    }

    pub fn modes(&self) -> &[PinnedMode] {
        &self.modes
    }

    /// Skills the judge must not propose now: used, pinned, and those
    /// dismissed for `task`.
    pub fn excluded(&self, task: &str) -> BTreeSet<String> {
        let mut excluded = self.used.clone();
        excluded.extend(self.modes.iter().map(|mode| mode.name.clone()));
        excluded.extend(
            self.dismissed
                .iter()
                .filter(|dismissal| dismissal.task == task)
                .map(|dismissal| dismissal.skill.clone()),
        );
        excluded
    }

    /// Skills dismissed for `task`, for the judge prompt.
    pub fn dismissed_for(&self, task: &str) -> Vec<String> {
        self.dismissed
            .iter()
            .filter(|dismissal| dismissal.task == task)
            .map(|dismissal| dismissal.skill.clone())
            .collect()
    }

    /// Skills used this session, for the judge prompt.
    pub fn used(&self) -> Vec<String> {
        self.used.iter().cloned().collect()
    }

    /// Mirror the session's pinned modes. Pinned skills count as used, and a
    /// pending suggestion for a skill that is now pinned is resolved.
    pub fn sync_pins(&mut self, modes: Vec<PinnedMode>) {
        self.used.extend(modes.iter().map(|mode| mode.name.clone()));
        self.judge_states
            .retain(|name, _| modes.iter().any(|mode| &mode.name == name));
        self.modes = modes;
        self.drop_used_suggestion();
    }

    /// Record a skill invoked or loaded outside the pinned set.
    pub fn mark_used(&mut self, skill: &str) {
        self.used.insert(skill.to_owned());
        self.drop_used_suggestion();
    }

    fn drop_used_suggestion(&mut self) {
        if self
            .suggestion
            .as_ref()
            .is_some_and(|suggestion| self.used.contains(&suggestion.skill))
        {
            self.suggestion = None;
        }
    }

    /// Count one completed turn and decide whether the judge runs now: every
    /// `every_turns` turns, or when the task changed since the last turn.
    pub fn note_turn(&mut self, every_turns: u32, task: &str) -> bool {
        self.turns = self.turns.saturating_add(1);
        let task_changed = self.task.as_deref().is_some_and(|last| last != task);
        self.task = Some(task.to_owned());
        let due = task_changed || (every_turns > 0 && self.turns >= every_turns);
        if due {
            self.turns = 0;
        }
        due
    }

    /// Dismiss the pending suggestion `id`, optionally muting the session.
    /// Returns false when `id` is not the pending suggestion and no mute was
    /// requested, so a stale dismissal changes nothing.
    pub fn dismiss(&mut self, id: &str, mute: bool, task: &str) -> bool {
        let matches = self
            .suggestion
            .as_ref()
            .is_some_and(|suggestion| suggestion.id == id);
        if matches && let Some(suggestion) = self.suggestion.take() {
            self.dismissed.push(Dismissal {
                skill: suggestion.skill,
                task: task.to_owned(),
            });
        }
        if mute {
            self.muted = true;
            self.suggestion = None;
        }
        matches || mute
    }

    /// Lift a session mute.
    pub fn unmute(&mut self) {
        self.muted = false;
    }

    /// Apply a judge verdict. The suggestion is replaced by the verdict's
    /// skill when it passes every gate, otherwise cleared: the judge saw the
    /// latest turns, so an older proposal is stale either way.
    pub fn apply_verdict(
        &mut self,
        verdict: &JudgeVerdict,
        candidates: &[Candidate],
        min_confidence: f64,
        task: &str,
    ) {
        if let Some(state) = verdict.state.as_deref() {
            for mode in &self.modes {
                if let Some(declared) = mode_state::declared(&mode.states, state) {
                    self.judge_states
                        .insert(mode.name.clone(), declared.id.clone());
                }
            }
        }
        let excluded = self.excluded(task);
        let accepted = verdict.skill.as_deref().and_then(|skill| {
            let candidate = candidates.iter().find(|c| c.name == skill)?;
            (!self.muted
                && verdict.confidence >= min_confidence
                && !excluded.contains(skill))
            .then_some(candidate)
        });
        self.suggestion = match accepted {
            Some(current) if self.suggestion.as_ref().is_some_and(|s| s.skill == current.name) => {
                self.suggestion.take().map(|mut kept| {
                    kept.reason = verdict.reason.clone();
                    kept
                })
            }
            Some(candidate) => {
                self.next_id += 1;
                Some(StoredSuggestion {
                    id: format!("sug-{}", self.next_id),
                    skill: candidate.name.clone(),
                    reason: verdict.reason.clone(),
                    is_mode: candidate.is_mode,
                })
            }
            None => None,
        };
    }

    /// Client snapshot. `todos` resolves mode states before the judge does.
    pub fn snapshot(&self, todos: &[TodoItem]) -> SkillAdvice {
        let mode_states = self
            .modes
            .iter()
            .filter_map(|mode| {
                let (state, source) = mode_state::from_todos(&mode.states, todos)
                    .map(|state| (state, ModeStateSource::Todo))
                    .or_else(|| {
                        let id = self.judge_states.get(&mode.name)?;
                        mode_state::declared(&mode.states, id)
                            .map(|state| (state, ModeStateSource::Judge))
                    })?;
                Some(ModeState {
                    mode: mode.name.clone(),
                    state: state.id.clone(),
                    label: state.label.clone(),
                    icon: state.icon.clone(),
                    source,
                })
            })
            .collect();
        SkillAdvice {
            suggestion: self
                .suggestion
                .as_ref()
                .filter(|_| !self.muted)
                .map(|suggestion| SkillSuggestion {
                    id: suggestion.id.clone(),
                    skill: suggestion.skill.clone(),
                    reason: suggestion.reason.clone(),
                    is_mode: suggestion.is_mode,
                }),
            mode_states,
            muted: self.muted,
        }
    }
}

/// Pinned modes with the frontmatter the advisor needs, in pin order.
pub fn pinned_modes(registry: &SkillRegistry, pinned: &[String]) -> Vec<PinnedMode> {
    pinned
        .iter()
        .map(|name| {
            let skill = registry.get(name);
            PinnedMode {
                name: name.clone(),
                states: skill.map(|s| s.states().to_vec()).unwrap_or_default(),
                suggests: skill.map(|s| s.suggests().to_vec()).unwrap_or_default(),
            }
        })
        .collect()
}

/// Skills the judge may propose. With pinned modes, only what those modes
/// declare in `suggests`. With none, the whole catalog, including skills
/// hidden from the model and modes. Excluded names never appear.
pub fn candidates(
    registry: &SkillRegistry,
    modes: &[PinnedMode],
    excluded: &BTreeSet<String>,
) -> Vec<Candidate> {
    let candidate = |skill: &super::Skill| Candidate {
        name: skill.name.clone(),
        description: skill.description.clone(),
        is_mode: skill.is_mode(),
    };
    let all: Vec<Candidate> = if modes.is_empty() {
        registry.list().into_iter().map(candidate).collect()
    } else {
        let mut seen = BTreeSet::new();
        modes
            .iter()
            .flat_map(|mode| mode.suggests.iter())
            .filter(|name| seen.insert(name.as_str()))
            .filter_map(|name| registry.get(name).map(candidate))
            .collect()
    };
    all.into_iter()
        .filter(|candidate| !excluded.contains(&candidate.name))
        .collect()
}

/// Identity of the work in progress, so a dismissal lasts for this task
/// only: the plan title plus the active phase. Empty without todos.
pub fn task_key(session_id: &str) -> String {
    let title = crate::todo::load_plan(session_id)
        .ok()
        .and_then(|plan| plan.title)
        .unwrap_or_default();
    let todos = crate::todo::load_todos(session_id).unwrap_or_default();
    mode_state::task_key(&title, &todos)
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

/// Load the session's advice state. A missing or unreadable file is empty.
pub fn load(session_id: &str) -> AdviceState {
    store_path(session_id)
        .ok()
        .filter(|path| path.exists())
        .and_then(|path| crate::storage::read_json(&path).ok())
        .unwrap_or_default()
}

/// Read, change and persist the session's advice state under one lock, and
/// tell clients when the visible snapshot changed. Returns `f`'s result.
pub fn update<R>(session_id: &str, f: impl FnOnce(&mut AdviceState) -> R) -> Result<R> {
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
        let todos = crate::todo::load_todos(session_id).unwrap_or_default();
        if state.snapshot(&todos) != before.snapshot(&todos) {
            publish(session_id);
        }
    }
    Ok(result)
}

/// Client snapshot for a session, from its stored advice and todos.
pub fn snapshot(session_id: &str) -> SkillAdvice {
    let state = load(session_id);
    if state == AdviceState::default() {
        return SkillAdvice::default();
    }
    state.snapshot(&crate::todo::load_todos(session_id).unwrap_or_default())
}

/// Tell client connections showing `session_id` to resend its snapshot.
pub fn publish(session_id: &str) {
    crate::bus::Bus::global().publish(crate::bus::BusEvent::SkillAdviceUpdated(
        session_id.to_owned(),
    ));
}
