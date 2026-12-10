//! The judge's vocabulary: what it is offered, what it sees, its prompt and
//! its strict JSON verdict.

use crate::skill::{Skill, SkillRegistry, SkillState};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt::Write as _;

const USER_BYTES: usize = 500;
const ASSISTANT_BYTES: usize = 700;
const CHOICE_BYTES: usize = 300;
const MAX_CHOICES: usize = 3;
const MAX_SKILL_FILES: usize = 6;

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

impl Candidate {
    fn from_skill(skill: &Skill) -> Self {
        Self {
            name: skill.name.clone(),
            description: skill.description.clone(),
            is_mode: skill.is_mode(),
        }
    }

    /// Skills the judge may propose. With pinned modes, only what those
    /// modes declare in `suggests`. With none, the whole catalog, including
    /// skills hidden from the model and modes. Excluded names never appear.
    pub(super) fn offered(
        registry: &SkillRegistry,
        modes: &[PinnedMode],
        excluded: &BTreeSet<String>,
    ) -> Vec<Self> {
        let all: Vec<Self> = if modes.is_empty() {
            registry.list().into_iter().map(Self::from_skill).collect()
        } else {
            let mut seen = BTreeSet::new();
            modes
                .iter()
                .flat_map(|mode| mode.suggests.iter())
                .filter(|name| seen.insert(name.as_str()))
                .filter_map(|name| registry.get(name).map(Self::from_skill))
                .collect()
        };
        all.into_iter()
            .filter(|candidate| !excluded.contains(&candidate.name))
            .collect()
    }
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

/// One completed turn, reduced to what the judge needs: the user's text, the
/// final assistant text and tool names only, each truncated.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnDigest {
    user: String,
    assistant: String,
    tools: Vec<String>,
    /// Questions the agent asked and what the user picked.
    choices: Vec<String>,
    /// Skill files the agent read, as `<skill>/<file>`.
    skill_files: Vec<String>,
}

impl TurnDigest {
    /// Start a turn from the user's text.
    pub fn new(user: &str) -> Self {
        Self {
            user: jcode_core::util::truncate_str(user.trim(), USER_BYTES).to_owned(),
            ..Self::default()
        }
    }

    /// Record a tool the assistant called.
    pub fn push_tool(&mut self, name: &str) {
        self.tools.push(name.to_owned());
    }

    /// Record assistant text. The last non-empty text is the final answer.
    pub fn set_reply(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.assistant =
                jcode_core::util::truncate_str(text.trim(), ASSISTANT_BYTES).to_owned();
        }
    }

    /// Record an answered question, as `Q: <question> → <picked>` lines.
    /// That is where a user picks a workflow.
    pub fn push_choice(&mut self, answered: &str) {
        let answered = answered.split_whitespace().collect::<Vec<_>>().join(" ");
        if !answered.is_empty() && self.choices.len() < MAX_CHOICES {
            self.choices
                .push(jcode_core::util::truncate_str(&answered, CHOICE_BYTES).to_owned());
        }
    }

    /// Record a skill file the agent read, as `<skill>/<file>`.
    pub fn push_skill_file(&mut self, file: &str) {
        if !self.skill_files.iter().any(|known| known == file)
            && self.skill_files.len() < MAX_SKILL_FILES
        {
            self.skill_files.push(file.to_owned());
        }
    }
}

/// Everything the judge sees.
#[derive(Debug, Clone, Default)]
pub(super) struct JudgeInput {
    turns: Vec<TurnDigest>,
    candidates: Vec<Candidate>,
    modes: Vec<PinnedMode>,
    used: Vec<String>,
    dismissed: Vec<String>,
}

impl JudgeInput {
    pub(super) fn new(
        candidates: Vec<Candidate>,
        modes: Vec<PinnedMode>,
        used: Vec<String>,
        dismissed: Vec<String>,
    ) -> Self {
        Self {
            turns: Vec::new(),
            candidates,
            modes,
            used,
            dismissed,
        }
    }

    /// Add the digest of recent turns.
    pub(super) fn with_turns(self, turns: Vec<TurnDigest>) -> Self {
        Self { turns, ..self }
    }

    /// The candidates offered, to check the verdict against.
    pub(super) fn into_candidates(self) -> Vec<Candidate> {
        self.candidates
    }

    /// The user prompt for one judge call.
    pub(super) fn render(&self) -> String {
        let mut prompt = String::from("Recent turns, oldest first:\n");
        for (index, turn) in self.turns.iter().enumerate() {
            let _ = writeln!(prompt, "\nTurn {}:", index + 1);
            let _ = writeln!(prompt, "User: {}", turn.user);
            if !turn.tools.is_empty() {
                let _ = writeln!(prompt, "Tools: {}", turn.tools.join(", "));
            }
            for choice in &turn.choices {
                let _ = writeln!(prompt, "Asked: {choice}");
            }
            if !turn.skill_files.is_empty() {
                let _ = writeln!(prompt, "Skill files read: {}", turn.skill_files.join(", "));
            }
            let _ = writeln!(prompt, "Assistant: {}", turn.assistant);
        }
        prompt.push_str("\nCandidate skills:\n");
        if self.candidates.is_empty() {
            prompt.push_str("(none: answer \"skill\": null)\n");
        }
        for candidate in &self.candidates {
            let kind = if candidate.is_mode { " (mode)" } else { "" };
            let _ = writeln!(
                prompt,
                "- {}{kind}: {}",
                candidate.name, candidate.description
            );
        }
        let stated: Vec<_> = self
            .modes
            .iter()
            .filter(|mode| !mode.states.is_empty())
            .collect();
        if stated.is_empty() {
            prompt.push_str("\nNo pinned mode declares states: answer \"state\": null.\n");
        } else {
            prompt.push_str("\nPinned mode states:\n");
            for mode in stated {
                let states: Vec<_> = mode
                    .states
                    .iter()
                    .map(|state| format!("{} ({})", state.id, state.label))
                    .collect();
                let _ = writeln!(prompt, "- {}: {}", mode.name, states.join(", "));
            }
        }
        for (label, names) in [("Used", &self.used), ("Dismissed", &self.dismissed)] {
            if !names.is_empty() {
                let _ = writeln!(prompt, "\n{label} skills: {}", names.join(", "));
            }
        }
        prompt
    }
}

/// System prompt for every judge call.
pub(super) const SYSTEM: &str = "You watch a coding session and decide whether one skill from a fixed list would clearly help the user's next step. You also name the current state of the pinned modes when states are listed. Answer with one JSON object and nothing else: {\"skill\": <name from the candidate list or null>, \"reason\": <one short sentence>, \"confidence\": <0.0 to 1.0>, \"state\": <state id from the listed states or null>}. Propose a skill only when it fits the work now; prefer null over a weak guess. Never propose a skill listed as used or dismissed. Answer \"skill\": null when the session is already following the candidate or the user just chose it, for example in an answered question or by having its skill files read.";

#[derive(Deserialize)]
struct RawVerdict {
    #[serde(default)]
    skill: Option<String>,
    #[serde(default)]
    reason: String,
    confidence: f64,
    #[serde(default)]
    state: Option<String>,
}

fn present(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().trim_start_matches('/').to_owned())
        .filter(|value| !value.is_empty() && value != "null")
}

/// Parse the judge's reply. Tolerates a code fence or prose around the one
/// JSON object; rejects anything else, including a confidence outside 0..=1.
pub(super) fn parse_verdict(reply: &str) -> Result<JudgeVerdict> {
    let start = reply.find('{').context("judge reply has no JSON object")?;
    let end = reply.rfind('}').context("judge reply has no JSON object")?;
    anyhow::ensure!(start < end, "judge reply has no JSON object");
    let raw: RawVerdict =
        serde_json::from_str(&reply[start..=end]).context("judge reply is not a verdict")?;
    anyhow::ensure!(
        (0.0..=1.0).contains(&raw.confidence),
        "judge confidence {} is outside 0..=1",
        raw.confidence
    );
    Ok(JudgeVerdict {
        skill: present(raw.skill),
        reason: raw.reason.trim().to_owned(),
        confidence: raw.confidence,
        state: present(raw.state),
    })
}
