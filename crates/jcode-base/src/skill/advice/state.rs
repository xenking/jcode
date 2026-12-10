//! Persistent per-session advice state and the rules that change it.

use super::mode_state;
use crate::skill::{Skill, SkillRegistry, SkillState};
use jcode_protocol::{ModeState, ModeStateSource, SkillAdvice, SkillSuggestion};
use jcode_task_types::TodoItem;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The judge's parsed answer.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct JudgeVerdict {
    pub(super) skill: Option<String>,
    pub(super) reason: String,
    pub(super) confidence: f64,
    pub(super) state: Option<String>,
}

/// A skill the judge may propose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Candidate {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) is_mode: bool,
}

/// A pinned mode and the frontmatter advice needs, mirrored from the session
/// so a snapshot never needs the agent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PinnedMode {
    pub(super) name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) states: Vec<SkillState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) suggests: Vec<String>,
}

impl PinnedMode {
    /// Pinned modes in pin order, with their declared states and suggests.
    pub(super) fn from_registry(registry: &SkillRegistry, pinned: &[String]) -> Vec<Self> {
        pinned
            .iter()
            .map(|name| {
                let skill = registry.get(name);
                Self {
                    name: name.clone(),
                    states: skill.map(|s| s.states().to_vec()).unwrap_or_default(),
                    suggests: skill.map(|s| s.suggests().to_vec()).unwrap_or_default(),
                }
            })
            .collect()
    }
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

    pub(super) fn is_muted(&self) -> bool {
        self.muted
    }

    pub(super) fn modes(&self) -> &[PinnedMode] {
        &self.modes
    }

    /// Skills the judge must not propose now: used, pinned, and those
    /// dismissed for `task`.
    pub(super) fn excluded(&self, task: &str) -> BTreeSet<String> {
        let mut excluded = self.used.clone();
        excluded.extend(self.modes.iter().map(|mode| mode.name.clone()));
        excluded.extend(self.dismissed_for(task));
        excluded
    }

    /// Skills dismissed for `task`, for the judge prompt.
    pub(super) fn dismissed_for(&self, task: &str) -> Vec<String> {
        self.dismissed
            .iter()
            .filter(|dismissal| dismissal.task == task)
            .map(|dismissal| dismissal.skill.clone())
            .collect()
    }

    /// Skills used this session, for the judge prompt.
    pub(super) fn used(&self) -> Vec<String> {
        self.used.iter().cloned().collect()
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
    pub(super) fn note_turn(&mut self, every_turns: u32, task: &str) -> bool {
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
            (!self.muted && verdict.confidence >= min_confidence && !excluded.contains(skill))
                .then_some(candidate)
        });
        self.suggestion = match accepted {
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

/// Skills the judge may propose. With pinned modes, only what those modes
/// declare in `suggests`. With none, the whole catalog, including skills
/// hidden from the model and modes. Excluded names never appear.
pub(super) fn candidates(
    registry: &SkillRegistry,
    modes: &[PinnedMode],
    excluded: &BTreeSet<String>,
) -> Vec<Candidate> {
    let candidate = |skill: &Skill| Candidate {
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
