//! The judge's prompt and its strict JSON verdict.

use super::state::{Candidate, JudgeVerdict, PinnedMode};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::fmt::Write as _;

const USER_BYTES: usize = 500;
const ASSISTANT_BYTES: usize = 700;

/// One completed turn, reduced to what the judge needs: the user's text, the
/// final assistant text and tool names only, each truncated.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnDigest {
    user: String,
    assistant: String,
    tools: Vec<String>,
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
}

/// Everything the judge sees.
#[derive(Debug, Clone, Default)]
pub(super) struct JudgeInput {
    pub(super) turns: Vec<TurnDigest>,
    pub(super) candidates: Vec<Candidate>,
    pub(super) modes: Vec<PinnedMode>,
    pub(super) used: Vec<String>,
    pub(super) dismissed: Vec<String>,
}

impl JudgeInput {
    /// Whether a judge call could change anything visible.
    pub(super) fn has_work(&self, muted: bool) -> bool {
        (!muted && !self.candidates.is_empty())
            || self.modes.iter().any(|mode| !mode.states.is_empty())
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
pub(super) const SYSTEM: &str = "You watch a coding session and decide whether one skill from a fixed list would clearly help the user's next step. You also name the current state of the pinned modes when states are listed. Answer with one JSON object and nothing else: {\"skill\": <name from the candidate list or null>, \"reason\": <one short sentence>, \"confidence\": <0.0 to 1.0>, \"state\": <state id from the listed states or null>}. Propose a skill only when it fits the work now; prefer null over a weak guess. Never propose a skill listed as used or dismissed.";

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
