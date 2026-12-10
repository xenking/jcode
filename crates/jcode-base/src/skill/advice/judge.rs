//! The judge's prompt and its strict JSON verdict.

use super::{Candidate, PinnedMode};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::fmt::Write as _;

/// One completed turn, reduced to what the judge needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnDigest {
    pub user: String,
    /// Final assistant text, already truncated by the caller.
    pub assistant: String,
    /// Tool names only, in call order.
    pub tools: Vec<String>,
}

/// Everything the judge sees.
#[derive(Debug, Clone, Default)]
pub struct JudgeInput {
    pub turns: Vec<TurnDigest>,
    pub candidates: Vec<Candidate>,
    pub modes: Vec<PinnedMode>,
    pub used: Vec<String>,
    pub dismissed: Vec<String>,
}

impl JudgeInput {
    /// Whether a judge call could change anything visible.
    pub fn has_work(&self, muted: bool) -> bool {
        (!muted && !self.candidates.is_empty())
            || self.modes.iter().any(|mode| !mode.states.is_empty())
    }
}

/// The judge's parsed answer.
#[derive(Debug, Clone, PartialEq)]
pub struct JudgeVerdict {
    pub skill: Option<String>,
    pub reason: String,
    pub confidence: f64,
    pub state: Option<String>,
}

const SYSTEM: &str = "You watch a coding session and decide whether one skill from a fixed list would clearly help the user's next step. You also name the current state of the pinned modes when states are listed. Answer with one JSON object and nothing else: {\"skill\": <name from the candidate list or null>, \"reason\": <one short sentence>, \"confidence\": <0.0 to 1.0>, \"state\": <state id from the listed states or null>}. Propose a skill only when it fits the work now; prefer null over a weak guess. Never propose a skill listed as used or dismissed.";

/// Render the system and user prompts for one judge call.
pub fn render_prompt(input: &JudgeInput) -> (&'static str, String) {
    let mut prompt = String::from("Recent turns, oldest first:\n");
    for (index, turn) in input.turns.iter().enumerate() {
        let _ = writeln!(prompt, "\nTurn {}:", index + 1);
        let _ = writeln!(prompt, "User: {}", turn.user.trim());
        if !turn.tools.is_empty() {
            let _ = writeln!(prompt, "Tools: {}", turn.tools.join(", "));
        }
        let _ = writeln!(prompt, "Assistant: {}", turn.assistant.trim());
    }
    prompt.push_str("\nCandidate skills:\n");
    if input.candidates.is_empty() {
        prompt.push_str("(none: answer \"skill\": null)\n");
    }
    for candidate in &input.candidates {
        let kind = if candidate.is_mode { " (mode)" } else { "" };
        let _ = writeln!(prompt, "- {}{kind}: {}", candidate.name, candidate.description);
    }
    let stated: Vec<_> = input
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
    for (label, names) in [("Used", &input.used), ("Dismissed", &input.dismissed)] {
        if !names.is_empty() {
            let _ = writeln!(prompt, "\n{label} skills: {}", names.join(", "));
        }
    }
    (SYSTEM, prompt)
}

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
pub fn parse_verdict(reply: &str) -> Result<JudgeVerdict> {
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
