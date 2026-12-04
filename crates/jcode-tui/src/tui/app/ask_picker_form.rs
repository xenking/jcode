use crossterm::event::KeyCode;
use jcode_applet_types::form::{self, FieldKind, FieldValues};
use jcode_applet_types::{NodeKind, View};

#[derive(Clone, Debug)]
pub(super) struct FormEntry {
    body: Box<View>,
    text: String,
    notice: Option<String>,
    accepted_context: Option<FieldValues>,
}

impl FormEntry {
    pub(super) fn new(body: Box<View>, previous: Option<&Self>) -> Option<Self> {
        let Ok(fields) = form::fields(&body) else {
            return None;
        };
        if fields.is_empty() {
            return None;
        }
        let defaults: FieldValues = fields
            .iter()
            .filter_map(|field| Some((field.id.to_owned(), field.initial()?)))
            .collect();
        let (text, notice, accepted_context) = if let Some(previous) = previous {
            let changed = match form::fields(&previous.body) {
                Ok(previous_fields) => previous_fields != fields,
                Err(_) => true,
            };
            let notice =
                changed.then(|| "The form changed. Review your draft before submitting.".into());
            (
                previous.text.clone(),
                notice.or_else(|| previous.notice.clone()),
                (!changed)
                    .then(|| previous.accepted_context.clone())
                    .flatten(),
            )
        } else {
            let text = match serde_json::to_string(&defaults) {
                Ok(text) => text,
                Err(_) => return None,
            };
            (text, None, None)
        };
        Some(Self {
            body,
            text,
            notice,
            accepted_context,
        })
    }

    pub(super) fn accept_context(&mut self, values: FieldValues) {
        self.accepted_context = Some(values);
    }

    pub(super) fn context_values(&self) -> Option<FieldValues> {
        self.accepted_context.clone()
    }

    pub(super) fn paste(&mut self, text: &str) {
        self.text = text.to_owned();
        self.notice = None;
    }

    pub(super) fn handle_key(&mut self, code: KeyCode) -> Option<FieldValues> {
        match code {
            KeyCode::Enter => {
                let result = serde_json::from_str::<FieldValues>(&self.text)
                    .map_err(|error| error.to_string())
                    .and_then(|values| {
                        let fields = form::fields(&self.body).map_err(|error| error.to_string())?;
                        form::validate_values(&fields, values).map_err(|error| error.to_string())
                    });
                match result {
                    Ok(values) => return Some(values),
                    Err(error) => self.reject(error),
                }
            }
            KeyCode::Backspace => {
                self.text.pop();
                self.notice = None;
            }
            KeyCode::Delete => {
                self.text.clear();
                self.notice = None;
            }
            KeyCode::Char(c) => {
                self.text.push(c);
                self.notice = None;
            }
            _ => {}
        }
        None
    }

    pub(super) fn reject(&mut self, error: String) {
        self.notice = Some(error);
    }

    pub(super) fn view(&self, submitting: bool, context_only: bool) -> crate::tui::InlineViewState {
        fn context(node: &View, lines: &mut Vec<String>) {
            if let NodeKind::Text { text, .. } | NodeKind::Markdown { text } = &node.kind {
                lines.extend(text.lines().map(str::to_owned));
            }
            for child in node.children() {
                context(child, lines);
            }
        }
        let mut lines = Vec::new();
        context(&self.body, &mut lines);
        let fields = match form::fields(&self.body) {
            Ok(fields) => fields,
            Err(error) => {
                jcode_base::logging::warn(&format!("Could not render inline form fields: {error}"));
                Vec::new()
            }
        };
        for field in fields {
            let kind = match field.kind {
                FieldKind::Text { .. } => "text".into(),
                FieldKind::Number => "number".into(),
                FieldKind::Toggle => "true or false".into(),
                FieldKind::Choice { options, multiple } => {
                    let choices = options
                        .iter()
                        .map(|option| format!("{} ({})", option.value, option.label))
                        .collect::<Vec<_>>()
                        .join(", ");
                    if multiple {
                        format!("list of: {choices}")
                    } else {
                        choices
                    }
                }
            };
            let required = if field.props.required {
                ", required"
            } else {
                ""
            };
            lines.push(format!(
                "{} [{}{required}]: {kind}",
                field.props.label, field.id
            ));
        }
        lines.extend(self.notice.iter().cloned());
        lines.push(format!("JSON: {}▏", self.text.replace('\n', " ")));
        crate::tui::InlineViewState {
            title: if context_only {
                "Approval · Optional context"
            } else {
                "Ask · Form"
            }
            .into(),
            status: Some(
                if submitting {
                    "Sending…"
                } else if context_only {
                    "Edit or paste JSON · Enter saves context · Esc returns to approval"
                } else {
                    "Edit or paste JSON · Delete clears · Enter submits · Esc declines"
                }
                .into(),
            ),
            lines,
            wrap_head: true,
        }
    }
}
