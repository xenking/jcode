//! Input-only capture shared with the instrumented control. Never serialized as text.
use serde_json::Value;

#[derive(Clone)]
pub struct CallIntent(String);

impl CallIntent {
    pub fn capture(
        name: &str,
        args: &Value,
        latest: Option<&str>,
        assignment: Option<&str>,
    ) -> Self {
        let mut goal = String::new();
        if let Some(latest) = latest {
            add(&mut goal, latest, 176);
        }
        if let Some(task) = assignment.filter(|v| Some(*v) != latest) {
            add(&mut goal, task, 80);
        }
        match name {
            "agentgrep" | "grep" => {
                for key in ["query", "pattern", "symbol", "glob", "path"] {
                    if let Some(raw) = args.get(key).and_then(Value::as_str) {
                        add(&mut goal, raw, 64);
                    }
                }
            }
            "bash" => {
                if let Some(command) = args.get("command").and_then(Value::as_str)
                    && command.len() <= 2048
                {
                    let words = jcode_command_risk::tokenize(command);
                    let skip = match words.first().map(|w| w.text.as_str()) {
                        Some("rg" | "grep") => 1,
                        Some("git")
                            if words.get(1).is_some_and(|w| {
                                matches!(w.text.as_str(), "grep" | "ls-files")
                            }) =>
                        {
                            2
                        }
                        _ => return Self(goal),
                    };
                    if words
                        .iter()
                        .all(|w| !w.is_operator && !w.is_redirect_target)
                    {
                        for word in words.iter().skip(skip).filter(|w| !w.is_flag()).take(3) {
                            add(&mut goal, &word.text, 64);
                        }
                    }
                }
            }
            _ => {}
        }
        Self(goal)
    }

    #[doc(hidden)]
    pub fn text(&self) -> &str {
        &self.0
    }
}

fn add(goal: &mut String, text: &str, limit: usize) {
    let max = limit.min(384usize.saturating_sub(goal.len() + 1));
    if max < 8 {
        return;
    }
    let text = text.trim();
    // Redact before clipping so that a partial credential cannot survive the cut.
    if text.len() > 64 * 1024 {
        return;
    }
    let safe = jcode_base::message::redact_preview_secrets(text);
    let clipped = if safe.len() <= max {
        safe
    } else {
        let start = safe.floor_char_boundary(max / 2);
        let end = safe.ceil_char_boundary(safe.len() - (max - start - 1));
        format!("{} {}", &safe[..start], &safe[end..])
    };
    for word in clipped.split_whitespace() {
        if !goal.is_empty() {
            goal.push(' ');
        }
        goal.push_str(word);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn intent_uses_call_specific_data_only() {
        let input = json!({"query":"lost_lease", "path":"lock.rs", "reasoning":"private", "intent":"private"});
        let a = CallIntent::capture(
            "agentgrep",
            &input,
            Some(
                "\u{43f}\u{43e}\u{442}\u{435}\u{440}\u{44f} \u{430}\u{440}\u{435}\u{43d}\u{434}\u{44b}",
            ),
            Some("renew"),
        );
        assert_eq!(
            a.text(),
            "\u{43f}\u{43e}\u{442}\u{435}\u{440}\u{44f} \u{430}\u{440}\u{435}\u{43d}\u{434}\u{44b} renew lost_lease lock.rs"
        );
        let b = CallIntent::capture(
            "bash",
            &json!({"command":"git grep -n start_lease src"}),
            None,
            None,
        );
        assert_eq!(b.text(), "start_lease src");
        let c = CallIntent::capture("bash", &json!({"command":"echo private"}), None, None);
        assert_eq!(c.text(), "");
        let d = CallIntent::capture("batch", &input, Some(&"\u{1f49a}".repeat(512)), None);
        assert!(d.text().len() <= 176);
    }
}
