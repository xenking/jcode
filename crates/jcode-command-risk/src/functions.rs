//! Shell functions defined and called in the same command.
//!
//! A function body runs when it is called, in the caller's shell, with the
//! caller's variables and directory at that moment. The assessor therefore
//! records each body where it is defined and walks it at every call site, with
//! `$1`..`$9` bound to that call's arguments. A body nobody calls never runs.

use std::collections::BTreeMap;

use super::{SHELL_CONTROL_PREFIXES, Token, command_words, vars};

pub(crate) type Segments = Vec<(Vec<Token>, String)>;

/// Functions and traps known at a point in the command.
#[derive(Debug, Default)]
pub(crate) struct Scope {
    bodies: BTreeMap<String, Segments>,
    /// Functions being walked, to stop recursion.
    active: Vec<String>,
    /// Trap actions with the variables at the point they were set. An action
    /// may run after any later command.
    pub(crate) traps: Vec<(String, vars::VarEnv)>,
    /// Set while walking a trap action, so it does not re-run traps.
    pub(crate) in_trap: bool,
}

impl Scope {
    pub(crate) fn define(&mut self, name: &str, body: Segments) {
        self.bodies.insert(name.to_owned(), body);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.bodies.is_empty()
    }

    pub(crate) fn body(&self, name: &str) -> Option<Segments> {
        self.bodies.get(name).cloned()
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.bodies.keys().cloned().collect()
    }

    /// Mark `name` as running. Returns false when it already is (recursion).
    pub(crate) fn enter(&mut self, name: &str) -> bool {
        if self.active.iter().any(|active| active == name) {
            return false;
        }
        self.active.push(name.to_owned());
        true
    }

    pub(crate) fn leave(&mut self) {
        self.active.pop();
    }
}

/// The body that starts in `segments[start]`, after its opening `{`, and the
/// index of the segment holding the matching `}`.
pub(crate) fn extract_body(segments: &[(Vec<Token>, String)], start: usize) -> (Segments, usize) {
    let mut depth = 0usize;
    let mut opened = false;
    let mut last = segments.len().saturating_sub(1);
    for (index, (words, _)) in segments.iter().enumerate().skip(start) {
        for word in command_words(words).iter() {
            match word.text.as_str() {
                "{" => {
                    depth += 1;
                    opened = true;
                }
                "}" => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        if opened && depth == 0 {
            last = index;
            break;
        }
    }
    let mut body: Segments = segments[start..=last].to_vec();
    if let Some((words, _)) = body.first_mut()
        && let Some(open) = words.iter().position(|word| word.text == "{")
    {
        words.drain(..=open);
    }
    (body, last)
}

/// Names a body declares with `local`, `declare` or `typeset`. Inside a
/// function those are local, so the caller's value comes back after the call.
pub(crate) fn local_names(body: &Segments) -> Vec<String> {
    let mut names = Vec::new();
    for (words, _) in body {
        let words = command_words(words);
        let mut words = words
            .iter()
            .skip_while(|word| SHELL_CONTROL_PREFIXES.contains(&word.text.as_str()));
        if !words
            .next()
            .is_some_and(|word| matches!(word.text.as_str(), "local" | "declare" | "typeset"))
        {
            continue;
        }
        for word in words.filter(|word| !word.is_flag()) {
            let name = word.text.split(['=', '+']).next().unwrap_or_default();
            if !name.is_empty() && !names.iter().any(|known| known == name) {
                names.push(name.to_owned());
            }
        }
    }
    names
}

/// The word a segment runs, after control words and assignment prefixes.
pub(crate) fn program_word(words: &[Token]) -> Option<&str> {
    words.iter().map(|word| word.text.as_str()).find(|word| {
        !SHELL_CONTROL_PREFIXES.contains(word)
            && !matches!(*word, "{" | "!" | "builtin" | "command")
            && !vars::is_assignment_word(word)
    })
}

/// Whether `builtin` or `command` makes the shell skip functions here.
pub(crate) fn bypasses_functions(words: &[Token]) -> bool {
    words
        .iter()
        .map(|word| word.text.as_str())
        .find(|word| {
            !SHELL_CONTROL_PREFIXES.contains(word)
                && !matches!(*word, "{" | "!")
                && !vars::is_assignment_word(word)
        })
        .is_some_and(|word| matches!(word, "builtin" | "command"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_ends_at_its_matching_brace() {
        let segments =
            crate::tokenize::segments_with_terminators("f() { if x; then { a; }; fi; b; }; c");
        let start = segments
            .iter()
            .position(|(words, _)| words.first().is_some_and(|word| word.text == "{"))
            .unwrap();
        let (body, last) = extract_body(&segments, start);
        let texts: Vec<String> = body
            .iter()
            .flat_map(|(words, _)| words.iter().map(|word| word.text.clone()))
            .collect();
        assert!(texts.contains(&"b".to_owned()), "{texts:?}");
        assert!(!texts.contains(&"c".to_owned()), "{texts:?}");
        assert_eq!(segments[last].0[0].text, "}");
    }

    #[test]
    fn local_declarations_are_found() {
        let segments = crate::tokenize::segments_with_terminators(
            "local a=1 b; declare -x HOME=/x; typeset c+=d; e=1",
        );
        assert_eq!(local_names(&segments), ["a", "b", "HOME", "c"]);
    }
}
