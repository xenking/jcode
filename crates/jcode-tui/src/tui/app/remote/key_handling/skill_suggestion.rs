//! The daemon-pushed skill suggestion and pinned-mode states, as the TUI
//! shows them, and what the suggestion row does with a key.
//!
//! Alt+S focuses the suggestion row. While focused, Enter runs the skill
//! through the same path a typed `/<skill>` takes, `d` dismisses it, `m`
//! mutes suggestions for the session and Esc (or any other key) leaves the
//! row. The view knows nothing about the app: the key handler performs the
//! returned [`SuggestionKey`].

use crate::protocol::{ModeState, SkillAdvice, SkillSuggestion};
use crossterm::event::{KeyCode, KeyModifiers};

/// Notice shown while the suggestion row has focus.
pub(in crate::tui::app) const FOCUS_HELP: &str =
    "Suggestion: Enter run · d dismiss · m mute · Esc back";

/// What a key aimed at the suggestion row asks the caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui::app) enum SuggestionKey {
    /// Not for the row: handle the key normally.
    Pass,
    /// Handled by the row itself.
    Consumed,
    /// The row took focus: show [`FOCUS_HELP`].
    Focused,
    /// Run `/<skill>` exactly as if the user typed it.
    Accept(String),
    /// Send the `skill_suggestion` runtime command with these arguments.
    Dismiss { args: Vec<String>, mute: bool },
}

/// Skill advice for the attached session.
#[derive(Debug, Clone, Default)]
pub(in crate::tui::app) struct SkillAdviceView {
    /// Session the snapshot belongs to.
    session: String,
    advice: SkillAdvice,
    focused: bool,
}

impl SkillAdviceView {
    /// Adopt a pushed snapshot unless it belongs to another session than
    /// `current`.
    pub(in crate::tui::app) fn apply(
        &mut self,
        current: Option<&str>,
        session_id: &str,
        advice: SkillAdvice,
    ) {
        if current.is_some_and(|current| current != session_id) {
            return;
        }
        if advice.suggestion.is_none() {
            self.focused = false;
        }
        self.session = session_id.to_owned();
        self.advice = advice;
    }

    /// The snapshot, unless it belongs to a session this client has left.
    fn advice(&self, current: Option<&str>) -> Option<&SkillAdvice> {
        current
            .is_none_or(|current| current == self.session)
            .then_some(&self.advice)
    }

    /// The suggestion to show, if any.
    pub(in crate::tui::app) fn suggestion(
        &self,
        current: Option<&str>,
    ) -> Option<&SkillSuggestion> {
        self.advice(current)
            .filter(|advice| !advice.muted)?
            .suggestion
            .as_ref()
    }

    /// Whether the suggestion row has key focus.
    pub(in crate::tui::app) fn has_focus(&self, current: Option<&str>) -> bool {
        self.focused && self.suggestion(current).is_some()
    }

    /// State of `mode`, when it declares states and one is current.
    pub(in crate::tui::app) fn mode_state(
        &self,
        current: Option<&str>,
        mode: Option<&str>,
    ) -> Option<&ModeState> {
        let mode = mode?;
        self.advice(current)?
            .mode_states
            .iter()
            .find(|state| state.mode == mode)
    }

    /// Route a key. `alt` is the key's character when Alt (or the macOS
    /// Option character) is held.
    pub(in crate::tui::app) fn key(
        &mut self,
        current: Option<&str>,
        code: KeyCode,
        modifiers: KeyModifiers,
        alt: Option<KeyCode>,
    ) -> SuggestionKey {
        let Some(suggestion) = self.suggestion(current).cloned() else {
            self.focused = false;
            return SuggestionKey::Pass;
        };
        if alt == Some(KeyCode::Char('s')) {
            self.focused = true;
            return SuggestionKey::Focused;
        }
        if !self.focused || !modifiers.is_empty() {
            return SuggestionKey::Pass;
        }
        self.focused = false;
        match code {
            KeyCode::Enter => {
                self.advice.suggestion = None;
                SuggestionKey::Accept(suggestion.skill)
            }
            KeyCode::Char(key @ ('d' | 'm')) => {
                // Hide the row now; the daemon's snapshot confirms it.
                self.advice.suggestion = None;
                let mute = key == 'm';
                let mut args = vec!["dismiss".to_owned(), suggestion.id];
                if mute {
                    args.push("--mute".to_owned());
                }
                SuggestionKey::Dismiss { args, mute }
            }
            KeyCode::Esc => SuggestionKey::Consumed,
            // Any other key goes back to the composer.
            _ => SuggestionKey::Pass,
        }
    }
}

#[cfg(test)]
#[path = "skill_suggestion_tests.rs"]
mod tests;
