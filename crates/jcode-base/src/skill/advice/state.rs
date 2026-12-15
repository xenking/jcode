//! Persistent per-session advice state and the rules that change it.

use super::judge::{Candidate, JudgeInput, JudgeVerdict, PinnedMode};
use super::mode_state;
use crate::skill::SkillRegistry;
use jcode_protocol::{ModeState, ModeStateSource, SkillAdvice, SkillSuggestion};
use jcode_task_types::TodoItem;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Why the judge ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Trigger {
    /// Every `every_turns` completed turns.
    Cadence,
    /// The task (plan title or active phase) changed since the last turn.
    TaskChange,
}

/// What a verdict did to the suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Shown,
    /// Not shown; the reason is a fixed word for the log.
    Dropped(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Dismissal {
    skill: String,
    /// Task the dismissal belongs to (see `TodoView::task`).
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
pub(super) struct AdviceState {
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
    /// Whether two states show clients the same thing for the same todos.
    pub(super) fn looks_like(&self, other: &Self) -> bool {
        (
            &self.suggestion,
            self.muted,
            &self.modes,
            &self.judge_states,
        ) == (
            &other.suggestion,
            other.muted,
            &other.modes,
            &other.judge_states,
        )
    }

    /// What the judge sees for `task`, or `None` when a call could not change
    /// anything visible: nothing to propose (or muted) and no mode states.
    /// `active` is never proposed.
    pub(super) fn judge_input(
        &self,
        registry: &SkillRegistry,
        task: &str,
        active: Option<&str>,
    ) -> Option<JudgeInput> {
        let mut excluded = self.excluded(task);
        excluded.extend(active.map(str::to_owned));
        let candidates = if self.muted {
            Vec::new()
        } else {
            Candidate::offered(registry, &self.modes, &excluded)
        };
        let stated = self.modes.iter().any(|mode| !mode.states.is_empty());
        (stated || !candidates.is_empty()).then(|| {
            JudgeInput::new(
                candidates,
                self.modes.clone(),
                self.used.iter().cloned().collect(),
                self.dismissed_for(task),
            )
        })
    }

    /// Skills the judge must not propose now: used, pinned, and those
    /// dismissed for `task`.
    pub(super) fn excluded(&self, task: &str) -> BTreeSet<String> {
        let mut excluded = self.used.clone();
        excluded.extend(self.modes.iter().map(|mode| mode.name.clone()));
        excluded.extend(self.dismissed_for(task));
        excluded
    }

    /// Skills dismissed for `task`.
    pub(super) fn dismissed_for(&self, task: &str) -> Vec<String> {
        self.dismissed
            .iter()
            .filter(|dismissal| dismissal.task == task)
            .map(|dismissal| dismissal.skill.clone())
            .collect()
    }

    /// Mirror the session's pinned modes. Pinned skills count as used, and a
    /// pending suggestion for a skill that is now pinned is resolved.
    pub(super) fn sync_pins(&mut self, modes: Vec<PinnedMode>) {
        self.used.extend(modes.iter().map(|mode| mode.name.clone()));
        self.judge_states
            .retain(|name, _| modes.iter().any(|mode| &mode.name == name));
        self.modes = modes;
        self.drop_used_suggestion();
    }

    /// Record a skill invoked or loaded outside the pinned set.
    pub(super) fn mark_used(&mut self, skill: &str) {
        self.used.insert(skill.to_owned());
        self.drop_used_suggestion();
    }

    /// Accept the pending suggestion `id`: it is used from now on and no
    /// longer pending. Returns its skill, or `None` when `id` is not the
    /// pending suggestion.
    pub(super) fn accept(&mut self, id: &str) -> Option<String> {
        let skill = self.pending_skill(id)?.to_owned();
        self.mark_used(&skill);
        Some(skill)
    }

    pub(super) fn pending_skill(&self, id: &str) -> Option<&str> {
        self.suggestion
            .as_ref()
            .filter(|suggestion| suggestion.id == id)
            .map(|suggestion| suggestion.skill.as_str())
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
    pub(super) fn note_turn(&mut self, every_turns: u32, task: &str) -> Option<Trigger> {
        self.turns = self.turns.saturating_add(1);
        let task_changed = self.task.as_deref().is_some_and(|last| last != task);
        self.task = Some(task.to_owned());
        let trigger = if task_changed {
            Trigger::TaskChange
        } else if every_turns > 0 && self.turns >= every_turns {
            Trigger::Cadence
        } else {
            return None;
        };
        self.turns = 0;
        Some(trigger)
    }

    /// Dismiss the pending suggestion `id`, optionally muting the session.
    /// Returns false when `id` is not the pending suggestion and no mute was
    /// requested, so a stale dismissal changes nothing.
    pub(super) fn dismiss(&mut self, id: &str, mute: bool, task: &str) -> bool {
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
            self.set_muted(true);
        }
        matches || mute
    }

    /// Mute or unmute suggestions for the rest of the session.
    pub(super) fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if muted {
            self.suggestion = None;
        }
    }

    /// Apply a judge verdict. The suggestion is replaced by the verdict's
    /// skill when it passes every gate, otherwise cleared: the judge saw the
    /// latest turns, so an older proposal is stale either way.
    pub(super) fn apply_verdict(
        &mut self,
        verdict: &JudgeVerdict,
        candidates: &[Candidate],
        min_confidence: f64,
        task: &str,
    ) -> Outcome {
        if let Some(state) = verdict.state.as_deref() {
            for mode in &self.modes {
                if let Some(declared) = mode_state::declared(&mode.states, state) {
                    self.judge_states
                        .insert(mode.name.clone(), declared.id.clone());
                }
            }
        }
        let excluded = self.excluded(task);
        let accepted = match verdict.skill.as_deref() {
            None => Err("no_skill"),
            Some(skill) => match candidates.iter().find(|c| c.name == skill) {
                None => Err("not_a_candidate"),
                Some(_) if self.muted => Err("muted"),
                Some(_) if verdict.confidence < min_confidence => Err("below_threshold"),
                Some(_) if excluded.contains(skill) => Err("already_used_or_dismissed"),
                Some(candidate) => Ok(candidate),
            },
        };
        let outcome = match accepted {
            Ok(_) => Outcome::Shown,
            Err(reason) => Outcome::Dropped(reason),
        };
        self.suggestion = match accepted.ok() {
            Some(current)
                if self
                    .suggestion
                    .as_ref()
                    .is_some_and(|pending| pending.skill == current.name) =>
            {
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
        outcome
    }

    /// Client snapshot. `todos` resolves mode states before the judge does.
    pub(super) fn snapshot(&self, todos: &[TodoItem]) -> SkillAdvice {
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
