//! The daemon-pushed skill suggestion and pinned-mode states, as the TUI
//! shows them, and what the suggestion row does with a key.
//!
//! Alt+S focuses the suggestion row. While focused, Enter accepts the
//! suggestion through the daemon's `skill_suggestion accept`, `d` dismisses
//! it, `m` mutes suggestions for the session and Esc (or any other key)
//! leaves the row. The view knows nothing about the app: the key handler
//! performs the returned [`SuggestionKey`].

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
    /// Send the `skill_suggestion` runtime command with `args`, after
    /// showing `notice` if any.
    Command {
        args: Vec<String>,
        notice: Option<&'static str>,
    },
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
        let action = match code {
            KeyCode::Enter => "accept",
            KeyCode::Char('d' | 'm') => "dismiss",
            KeyCode::Esc => return SuggestionKey::Consumed,
            // Any other key goes back to the composer.
            _ => return SuggestionKey::Pass,
        };
        // Hide a dismissed row now; the daemon's snapshot confirms it. An
        // accepted one stays until the daemon clears it, so a busy session
        // leaves it in place for a retry.
        if action == "dismiss" {
            self.advice.suggestion = None;
        }
        let mut args = vec![action.to_owned(), suggestion.id];
        let mute = code == KeyCode::Char('m');
        if mute {
            args.push("--mute".to_owned());
        }
        SuggestionKey::Command {
            args,
            notice: mute.then_some("Skill suggestions muted for this session"),
        }
    }
}

#[cfg(test)]
#[path = "skill_suggestion_tests.rs"]
mod tests;
