//! Inline picker for the `ask` tool (`ServerEvent::AskUserRequest`).
//!
//! Pure state machine: keys in, an optional `AskResponse` out. Rendered as an
//! inline view above the composer, so it reuses the passive inline renderer.
use crate::protocol::{AskAnswer, AskClosure, AskKind, AskQuestion, AskResponse};
use crossterm::event::KeyCode;
use jcode_applet_types::View;

#[path = "ask_picker_form.rs"]
mod form;

#[derive(Debug, Clone)]
pub(crate) struct AskPickerState {
    request_id: String,
    tool_call_id: String,
    kind: AskKind,
    revision: Option<u64>,
    form: Option<form::FormEntry>,
    context_open: bool,
    pending_reply: Option<u64>,
    pub questions: Vec<AskQuestion>,
    /// Index of the question currently shown.
    pub current: usize,
    /// Cursor row within the current question (options, then Other).
    pub cursor: usize,
    /// Per-question toggled option indices.
    pub chosen: Vec<Vec<usize>>,
    /// Per-question free text for Other.
    pub other: Vec<String>,
}

pub(crate) enum AskKeyOutcome {
    Pending,
    Done(AskResponse),
}

impl AskPickerState {
    #[cfg(test)]
    pub fn new(request_id: String, questions: Vec<AskQuestion>) -> Self {
        Self::for_tool_call(request_id, String::new(), AskKind::Question, questions)
    }

    pub fn for_tool_call(
        request_id: String,
        tool_call_id: String,
        kind: AskKind,
        questions: Vec<AskQuestion>,
    ) -> Self {
        let n = questions.len();
        Self {
            request_id,
            tool_call_id,
            kind,
            revision: None,
            form: None,
            context_open: false,
            pending_reply: None,
            questions,
            current: 0,
            cursor: 0,
            chosen: vec![Vec::new(); n],
            other: vec![String::new(); n],
        }
    }

    /// Whether this picker is the open question for tool call `id`.
    pub(crate) fn answers_tool_call(&self, id: &str) -> bool {
        self.tool_call_id == id && self.revision.is_none()
    }

    /// Approval prompts raised by the client itself. They must be answered at the terminal.
    pub(crate) fn needs_terminal_input(&self) -> bool {
        self.kind.is_human_approval()
    }

    fn question(&self) -> &AskQuestion {
        &self.questions[self.current]
    }

    fn rows(&self) -> usize {
        self.question().options.len() + usize::from(self.question().allow_other)
    }

    fn on_other(&self) -> bool {
        self.question().allow_other && self.cursor == self.question().options.len()
    }

    fn toggle(&mut self) {
        let cursor = self.cursor;
        let chosen = &mut self.chosen[self.current];
        if let Some(pos) = chosen.iter().position(|&i| i == cursor) {
            chosen.remove(pos);
        } else {
            chosen.push(cursor);
        }
    }

    fn answered(&self, q: usize) -> bool {
        !self.chosen[q].is_empty() || !self.other[q].trim().is_empty()
    }

    fn advance(&mut self) -> AskKeyOutcome {
        if self.current + 1 < self.questions.len() {
            self.current += 1;
            self.cursor = 0;
            return AskKeyOutcome::Pending;
        }
        AskKeyOutcome::Done(self.response())
    }

    pub fn response(&self) -> AskResponse {
        let answers = self
            .questions
            .iter()
            .enumerate()
            .map(|(q, question)| {
                let mut idx = self.chosen[q].clone();
                idx.sort_unstable();
                AskAnswer {
                    selected: idx
                        .into_iter()
                        .filter_map(|i| question.options.get(i).map(|o| o.label.clone()))
                        .collect(),
                    other: Some(self.other[q].trim().to_string()).filter(|s| !s.is_empty()),
                    comments: Default::default(),
                    ..Default::default()
                }
            })
            .collect();
        AskResponse {
            fields: self.form.as_ref().and_then(form::FormEntry::context_values),
            revision: None,
            answers: Some(answers),
        }
    }

    pub fn handle_key(&mut self, code: KeyCode) -> AskKeyOutcome {
        if self.pending_reply.is_some() {
            return AskKeyOutcome::Pending;
        }
        if self.questions.is_empty() || self.context_open {
            let Some(form) = &mut self.form else {
                return AskKeyOutcome::Pending;
            };
            if code == KeyCode::Esc {
                if self.context_open {
                    self.context_open = false;
                    return AskKeyOutcome::Pending;
                }
                return AskKeyOutcome::Done(AskResponse::declined());
            }
            let Some(fields) = form.handle_key(code) else {
                return AskKeyOutcome::Pending;
            };
            if self.context_open {
                form.accept_context(fields);
                self.context_open = false;
                return AskKeyOutcome::Pending;
            }
            return AskKeyOutcome::Done(AskResponse {
                fields: Some(fields),
                ..Default::default()
            });
        }
        if self.form.is_some() && code == KeyCode::Char('f') {
            self.context_open = true;
            return AskKeyOutcome::Pending;
        }
        let multi = self.question().multi_select;
        match code {
            KeyCode::Esc => return AskKeyOutcome::Done(AskResponse::declined()),
            KeyCode::Up => {
                let rows = self.rows();
                self.cursor = (self.cursor + rows - 1) % rows;
            }
            KeyCode::Down | KeyCode::Tab => self.cursor = (self.cursor + 1) % self.rows(),
            KeyCode::Left if self.current > 0 && !self.on_other() => {
                self.current -= 1;
                self.cursor = 0;
            }
            KeyCode::Backspace if self.on_other() => {
                self.other[self.current].pop();
            }
            KeyCode::Char(c) if self.on_other() => self.other[self.current].push(c),
            KeyCode::Char(' ') if multi => self.toggle(),
            KeyCode::Char(c) if c.is_ascii_digit() && c != '0' => {
                let i = (c as u8 - b'1') as usize;
                if i < self.rows() {
                    self.cursor = i;
                    if !self.on_other() {
                        if multi {
                            self.toggle();
                        } else {
                            self.chosen[self.current] = vec![i];
                            return self.advance();
                        }
                    }
                }
            }
            KeyCode::Enter => {
                if self.on_other() {
                    if !multi && !self.other[self.current].trim().is_empty() {
                        self.chosen[self.current].clear();
                    }
                } else if !multi {
                    self.chosen[self.current] = vec![self.cursor];
                } else if self.chosen[self.current].is_empty() {
                    self.toggle();
                }
                if self.answered(self.current) {
                    return self.advance();
                }
            }
            _ => {}
        }
        AskKeyOutcome::Pending
    }

    /// Lines for the inline view: (title, status, rows).
    pub fn view(&self) -> crate::tui::InlineViewState {
        if let Some(form) = &self.form
            && (self.questions.is_empty() || self.context_open)
        {
            return form.view(self.pending_reply.is_some(), self.context_open);
        }
        let q = self.question();
        let multi = q.multi_select;
        let mut lines: Vec<_> = q.question.lines().map(str::to_owned).collect();
        for (i, option) in q.options.iter().enumerate() {
            let pointer = if i == self.cursor { '›' } else { ' ' };
            let mark = match (multi, self.chosen[self.current].contains(&i)) {
                (true, true) => "[x] ",
                (true, false) => "[ ] ",
                _ => "",
            };
            let mut row = format!("{pointer} {}. {mark}{}", i + 1, option.label);
            if let Some(desc) = option.description.as_deref().filter(|d| !d.is_empty()) {
                row.push_str(" - ");
                row.push_str(desc);
            }
            lines.push(row);
        }
        if q.allow_other {
            let i = q.options.len();
            let pointer = if i == self.cursor { '›' } else { ' ' };
            let text = &self.other[self.current];
            let shown = if text.is_empty() && i != self.cursor {
                "(type your own answer)".to_string()
            } else {
                format!("{text}▏")
            };
            lines.push(format!("{pointer} {}. Other: {shown}", i + 1));
        }
        let header = q.header.as_deref().unwrap_or("Question");
        let title = if self.questions.len() > 1 {
            format!(
                "Ask · {header} ({}/{})",
                self.current + 1,
                self.questions.len()
            )
        } else {
            format!("Ask · {header}")
        };
        let keys = if self.pending_reply.is_some() {
            "Sending…"
        } else if multi {
            "↑↓ move · Space toggle · Enter confirm · Esc decline"
        } else {
            "↑↓ move · Enter choose · Esc decline"
        };
        if self.form.is_some() {
            lines.push("F · Edit optional context".into());
        }
        crate::tui::InlineViewState {
            title,
            status: Some(keys.to_string()),
            lines,
            wrap_head: true,
        }
    }
}

impl super::App {
    pub(super) fn open_ask_picker(
        &mut self,
        request_id: String,
        tool_call_id: String,
        kind: AskKind,
        questions: Vec<AskQuestion>,
        revision: Option<u64>,
        body: Option<Box<View>>,
    ) {
        let queued = self
            .pending_ask_pickers
            .iter()
            .position(|picker| picker.request_id == request_id);
        let previous = self
            .ask_picker
            .as_ref()
            .filter(|picker| picker.request_id == request_id)
            .or_else(|| queued.and_then(|index| self.pending_ask_pickers.get(index)));
        if previous.is_some_and(|picker| revision <= picker.revision) {
            return;
        }
        let form = if questions.is_empty() || kind.is_human_approval() {
            body.and_then(|body| {
                form::FormEntry::new(body, previous.and_then(|picker| picker.form.as_ref()))
            })
        } else {
            None
        };
        if questions.is_empty() && form.is_none() {
            return;
        }
        let mut picker = AskPickerState::for_tool_call(request_id, tool_call_id, kind, questions);
        picker.revision = revision;
        picker.form = form;
        picker.context_open =
            picker.form.is_some() && previous.is_some_and(|picker| picker.context_open);
        if let Some(previous) = previous.filter(|previous| previous.questions == picker.questions) {
            picker.current = previous.current;
            picker.cursor = previous.cursor;
            picker.chosen.clone_from(&previous.chosen);
            picker.other.clone_from(&previous.other);
        } else if previous.is_some_and(|picker| picker.other.iter().any(|text| !text.is_empty())) {
            self.set_status_notice("The questions changed. Review your cleared answers.");
        } else {
            self.set_status_notice("The agent is asking you a question");
        }
        if let Some(position) = queued {
            self.pending_ask_pickers[position] = picker;
        } else if self
            .ask_picker
            .as_ref()
            .is_some_and(|active| active.request_id != picker.request_id)
        {
            self.pending_ask_pickers.push_back(picker);
        } else {
            self.show_ask_picker(picker);
        }
    }

    /// Route a key to the open ask picker. Returns the reply once finished.
    pub(super) fn handle_ask_picker_key(&mut self, code: KeyCode) -> Option<(String, AskResponse)> {
        let picker = self.ask_picker.as_mut()?;
        match picker.handle_key(code) {
            AskKeyOutcome::Pending => {
                let view = picker.view();
                self.set_inline_view(view);
                None
            }
            AskKeyOutcome::Done(mut response) => {
                let request_id = picker.request_id.clone();
                response.revision = picker.revision;
                if picker.form.is_none() {
                    self.advance_ask_picker();
                }
                Some((request_id, response))
            }
        }
    }

    pub(super) fn paste_ask_form(&mut self, text: &str) -> bool {
        let Some(picker) = &mut self.ask_picker else {
            return false;
        };
        if !picker.context_open && !picker.questions.is_empty() {
            return false;
        }
        let Some(form) = &mut picker.form else {
            return false;
        };
        if picker.pending_reply.is_none() {
            form.paste(text);
            let view = picker.view();
            self.set_inline_view(view);
        }
        true
    }

    pub(super) fn sent_ask_answer(&mut self, request_id: &str, id: u64) {
        if let Some(picker) = self
            .ask_picker
            .as_mut()
            .filter(|picker| picker.request_id == request_id && picker.form.is_some())
        {
            picker.pending_reply = Some(id);
            let view = picker.view();
            self.set_inline_view(view);
        }
    }

    pub(super) fn settle_ask_answer(
        &mut self,
        id: u64,
        rejection: Option<crate::protocol::AskAnswerRejection>,
    ) -> bool {
        use crate::protocol::AskAnswerRejection;
        let Some(picker) = self
            .ask_picker
            .as_mut()
            .filter(|picker| picker.pending_reply == Some(id))
        else {
            return false;
        };
        match rejection {
            None => self.advance_ask_picker(),
            Some(AskAnswerRejection::NotPending) => {
                self.advance_ask_picker();
                self.set_status_notice("The form is no longer pending");
            }
            Some(reason) => {
                picker.pending_reply = None;
                if let Some(form) = &mut picker.form {
                    form.reject(match reason {
                        AskAnswerRejection::FieldInvalid { field_id, message } => {
                            format!("{field_id}: {message}")
                        }
                        _ => "The form changed. Review the new card before submitting.".into(),
                    });
                }
                let view = picker.view();
                self.set_inline_view(view);
            }
        }
        true
    }

    pub(super) fn discard_submitted_ask_on_disconnect(&mut self) {
        if self
            .ask_picker
            .as_ref()
            .is_some_and(|picker| picker.pending_reply.is_some())
        {
            self.advance_ask_picker();
        }
    }

    /// The ask closed elsewhere: drop its picker and say why, so no keypress
    /// answers a question that is gone.
    pub(super) fn close_ask_picker(&mut self, request_id: &str, closure: &AskClosure) {
        if let Some(picker) = self
            .ask_picker
            .as_ref()
            .filter(|picker| picker.request_id == request_id)
        {
            let notice = closure.notice(picker.kind);
            self.advance_ask_picker();
            self.set_status_notice(notice);
        } else {
            self.pending_ask_pickers
                .retain(|picker| picker.request_id != request_id);
        }
    }

    fn show_ask_picker(&mut self, picker: AskPickerState) {
        self.inline_interactive_state = None;
        self.set_inline_view(picker.view());
        self.ask_picker = Some(picker);
    }

    pub(super) fn advance_ask_picker(&mut self) {
        if let Some(picker) = self.pending_ask_pickers.pop_front() {
            self.show_ask_picker(picker);
        } else {
            self.dismiss_ask_picker();
        }
    }

    pub(super) fn dismiss_ask_picker(&mut self) {
        self.pending_ask_pickers.clear();
        if self.ask_picker.take().is_some() {
            self.clear_inline_view();
            self.sync_btw_card();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::AskOption;

    #[test]
    fn terminal_form_rejects_bad_json_and_retains_text_on_revision() {
        let body = || {
            Box::new(jcode_applet_types::compile_express(
                r#"root = Form([{"type":"input","bind":"count","field":{"label":"Count","mode":"number","required":true,"min":1}}])"#,
            ).unwrap())
        };
        let mut picker = AskPickerState::new("ask-form".into(), vec![]);
        picker.form = form::FormEntry::new(body(), None);
        assert!(matches!(
            picker.handle_key(KeyCode::Enter),
            AskKeyOutcome::Pending
        ));
        assert!(
            picker
                .view()
                .lines
                .iter()
                .any(|line| line == "count: Required")
        );
        picker.form.as_mut().unwrap().paste(r#"{"count":3}"#);
        picker.form = form::FormEntry::new(body(), picker.form.as_ref());
        picker.pending_reply = Some(5);
        assert!(matches!(
            picker.handle_key(KeyCode::Enter),
            AskKeyOutcome::Pending
        ));
        picker.pending_reply = None;
        let response = done(picker.handle_key(KeyCode::Enter));
        assert_eq!(response.fields.unwrap()["count"], 3);
    }

    #[test]
    fn terminal_approval_context_saves_without_answering_the_permission() {
        let body = jcode_applet_types::compile_express(
            r#"root = Form([{"type":"input","bind":"note","field":{"label":"Optional note"}}])"#,
        )
        .unwrap();
        let mut picker = AskPickerState::for_tool_call(
            "approval".into(),
            "call".into(),
            AskKind::McpApproval,
            vec![q(false, false)],
        );
        picker.form = form::FormEntry::new(Box::new(body), None);
        assert!(matches!(
            picker.handle_key(KeyCode::Char('f')),
            AskKeyOutcome::Pending
        ));
        picker
            .form
            .as_mut()
            .unwrap()
            .paste(r#"{"note":"Narrow the scope"}"#);
        assert!(matches!(
            picker.handle_key(KeyCode::Enter),
            AskKeyOutcome::Pending
        ));
        let response = done(picker.handle_key(KeyCode::Char('2')));
        assert_eq!(response.answers.unwrap()[0].selected, ["B"]);
        assert_eq!(response.fields.unwrap()["note"], "Narrow the scope");
    }

    fn q(multi: bool, other: bool) -> AskQuestion {
        AskQuestion {
            question: "Pick?".into(),
            header: None,
            options: vec![
                AskOption {
                    label: "A".into(),
                    description: Some("first".into()),
                },
                AskOption {
                    label: "B".into(),
                    description: None,
                },
            ],
            multi_select: multi,
            allow_other: other,
            approval: None,
        }
    }

    fn done(o: AskKeyOutcome) -> AskResponse {
        match o {
            AskKeyOutcome::Done(r) => r,
            AskKeyOutcome::Pending => panic!("expected done"),
        }
    }

    #[test]
    fn multiline_question_keeps_each_line_before_the_options() {
        let question = AskQuestion {
            question: "Extend the budget?\nReason: One check failed\nRemaining: Rerun it".into(),
            ..q(false, false)
        };
        let picker = AskPickerState::new("r".into(), vec![question]);
        assert_eq!(
            picker.view().lines,
            [
                "Extend the budget?",
                "Reason: One check failed",
                "Remaining: Rerun it",
                "› 1. A - first",
                "  2. B"
            ]
        );
    }

    #[test]
    fn single_select_moves_and_advances_across_questions() {
        let mut s = AskPickerState::new("r".into(), vec![q(false, false), q(false, false)]);
        s.handle_key(KeyCode::Down);
        assert!(matches!(
            s.handle_key(KeyCode::Enter),
            AskKeyOutcome::Pending
        ));
        assert_eq!(s.current, 1);
        assert!(s.view().title.contains("(2/2)"));
        let r = done(s.handle_key(KeyCode::Char('1')));
        let a = r.answers.unwrap();
        assert_eq!(a[0].selected, vec!["B"]);
        assert_eq!(a[1].selected, vec!["A"]);
    }

    #[test]
    fn multi_select_toggles_and_other_text() {
        let mut s = AskPickerState::new("r".into(), vec![q(true, true)]);
        s.handle_key(KeyCode::Char(' '));
        s.handle_key(KeyCode::Down);
        s.handle_key(KeyCode::Char(' '));
        s.handle_key(KeyCode::Down);
        assert!(s.view().lines.last().unwrap().starts_with("› 3. Other"));
        for c in "zz".chars() {
            s.handle_key(KeyCode::Char(c));
        }
        s.handle_key(KeyCode::Backspace);
        let a = done(s.handle_key(KeyCode::Enter)).answers.unwrap();
        assert_eq!(a[0].selected, vec!["A", "B"]);
        assert_eq!(a[0].other.as_deref(), Some("z"));
    }

    #[test]
    fn esc_declines_and_enter_on_empty_other_waits() {
        let mut s = AskPickerState::new("r".into(), vec![q(false, true)]);
        s.handle_key(KeyCode::Up);
        assert!(matches!(
            s.handle_key(KeyCode::Enter),
            AskKeyOutcome::Pending
        ));
        assert_eq!(done(s.handle_key(KeyCode::Esc)), AskResponse::declined());
    }
}
