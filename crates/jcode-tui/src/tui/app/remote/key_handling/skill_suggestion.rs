//! Skill advice in the TUI: the daemon-pushed suggestion row and the pinned
//! mode's current state.
//!
//! Alt+S focuses the suggestion row. While focused, Enter runs the skill
//! through the same path a typed `/<skill>` takes, `d` dismisses it, `m`
//! mutes suggestions for the session and Esc leaves the row.

use crate::protocol::{ModeState, SkillAdvice, SkillSuggestion};
use crate::tui::app::App;
use crate::tui::backend::RemoteConnection;
use anyhow::Result;
use crossterm::event::{KeyCode, KeyModifiers};

/// Notice shown while the suggestion row has focus.
const FOCUS_HELP: &str = "Suggestion: Enter run · d dismiss · m mute · Esc back";

impl App {
    /// Adopt a pushed advice snapshot for the attached session.
    pub(in crate::tui::app) fn apply_skill_advice(
        &mut self,
        session_id: &str,
        advice: SkillAdvice,
    ) {
        if self
            .remote_session_id
            .as_deref()
            .is_some_and(|current| current != session_id)
        {
            return;
        }
        if advice.suggestion.is_none() {
            self.skill_suggestion_focused = false;
        }
        self.skill_advice = (session_id.to_owned(), advice);
    }

    /// Advice for the attached session. A snapshot from a session this
    /// client has since left is never shown.
    fn current_skill_advice(&self) -> Option<&SkillAdvice> {
        let (session, advice) = &self.skill_advice;
        self.remote_session_id
            .as_deref()
            .is_none_or(|current| current == session)
            .then_some(advice)
    }

    /// The suggestion to show, if any.
    pub(in crate::tui::app) fn visible_skill_suggestion(&self) -> Option<&SkillSuggestion> {
        self.current_skill_advice()
            .filter(|advice| !advice.muted)?
            .suggestion
            .as_ref()
    }

    pub(in crate::tui::app) fn skill_suggestion_has_focus(&self) -> bool {
        self.skill_suggestion_focused && self.visible_skill_suggestion().is_some()
    }

    /// State of the primary pinned mode, the one the status line names.
    pub(in crate::tui::app) fn active_mode_state(&self) -> Option<&ModeState> {
        let mode = self.active_skill.as_deref()?;
        self.current_skill_advice()?
            .mode_states
            .iter()
            .find(|state| state.mode == mode)
    }

    /// Hide the suggestion locally until the daemon confirms the change.
    fn clear_skill_suggestion(&mut self) {
        self.skill_advice.1.suggestion = None;
        self.skill_suggestion_focused = false;
    }
}

/// Run the suggested skill exactly like a typed `/<skill>`, keeping the draft.
async fn accept(app: &mut App, remote: &mut RemoteConnection, skill: String) -> Result<()> {
    let draft = (std::mem::take(&mut app.input), app.cursor_pos);
    app.cursor_pos = 0;
    app.clear_skill_suggestion();
    let command = format!("/{skill}");
    let result = super::submit_remote_slash_input(
        app,
        remote,
        crate::tui::app::input::PreparedInput {
            pasted_contents: Vec::new(),
            raw_input: command.clone(),
            expanded: command,
            images: Vec::new(),
        },
    )
    .await;
    if app.input.is_empty() {
        (app.input, app.cursor_pos) = draft;
    }
    result
}

/// Handle a key aimed at the suggestion row. Returns true when consumed.
pub(super) async fn handle_skill_suggestion_key(
    app: &mut App,
    remote: &mut RemoteConnection,
    code: KeyCode,
    modifiers: KeyModifiers,
    alt_code: Option<KeyCode>,
) -> Result<bool> {
    let Some(suggestion) = app.visible_skill_suggestion().cloned() else {
        app.skill_suggestion_focused = false;
        return Ok(false);
    };
    if alt_code == Some(KeyCode::Char('s')) {
        app.skill_suggestion_focused = true;
        app.set_status_notice(FOCUS_HELP);
        return Ok(true);
    }
    if !app.skill_suggestion_focused || !modifiers.is_empty() {
        return Ok(false);
    }
    match code {
        KeyCode::Enter => accept(app, remote, suggestion.skill).await?,
        KeyCode::Char('d') | KeyCode::Char('m') => {
            let mut args = vec!["dismiss".to_owned(), suggestion.id];
            if code == KeyCode::Char('m') {
                args.push("--mute".to_owned());
                app.set_status_notice("Skill suggestions muted for this session");
            }
            app.clear_skill_suggestion();
            remote.runtime_command("skill_suggestion", args).await?;
        }
        KeyCode::Esc => app.skill_suggestion_focused = false,
        // Any other key goes back to the composer.
        _ => {
            app.skill_suggestion_focused = false;
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
#[path = "skill_suggestion_tests.rs"]
mod tests;
