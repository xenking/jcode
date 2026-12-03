//! Shell functions defined and called in the same command.
//!
//! A body runs only when the function is called, with `$1`..`$9` bound to the
//! call's arguments. The assessor walks each body once, where it is written,
//! with each positional parameter bound to every literal argument any call in
//! the command passes in that position. After the body, the caller's state is
//! restored, and each call forgets only the variables the body assigns.

use std::collections::BTreeMap;

use super::{SHELL_CONTROL_PREFIXES, Token, command_words, vars};

/// What calling a function may change in the caller.
#[derive(Debug, Clone, Default)]
pub(crate) struct Effects {
    pub(crate) assigned: Vec<String>,
    pub(crate) changes_directory: bool,
    pub(crate) changes_ifs: bool,
    pub(crate) changes_lookup: bool,
}

/// Names of functions defined in `segments`.
pub(crate) fn definitions(segments: &[(Vec<Token>, String)]) -> Vec<String> {
    segments
        .iter()
        .enumerate()
        .filter_map(|(index, (words, end))| {
            let words = command_words(words);
            let texts: Vec<&str> = words.iter().map(|word| word.text.as_str()).collect();
            if let ["function", name, ..] = texts.as_slice() {
                return Some((*name).to_owned());
            }
            let parens = end == "("
                && segments
                    .get(index + 1)
                    .is_some_and(|(next, end)| next.is_empty() && end == ")");
            parens.then(|| texts.last().map(|name| (*name).to_owned()))?
        })
        .collect()
}

/// The word a segment runs, after control words and assignment prefixes.
pub(crate) fn program_word(words: &[Token]) -> Option<&str> {
    words.iter().map(|word| word.text.as_str()).find(|word| {
        !SHELL_CONTROL_PREFIXES.contains(word)
            && !matches!(*word, "{" | "!" | "builtin" | "command")
            && !vars::is_assignment_word(word)
    })
}

/// For each function, the values every call passes in each position. A call
/// with a computed argument makes that position unknown.
pub(crate) fn call_arguments(
    segments: &[(Vec<Token>, String)],
    names: &[String],
) -> BTreeMap<String, Vec<Vec<String>>> {
    let mut calls: BTreeMap<String, (usize, Vec<Vec<String>>)> = BTreeMap::new();
    for (words, end) in segments {
        // `name()` opens a definition, not a call.
        if end == "(" {
            continue;
        }
        let words = command_words(words);
        let Some(program) = program_word(&words) else {
            continue;
        };
        if !names.iter().any(|name| name == program) {
            continue;
        }
        let start = words
            .iter()
            .position(|word| word.text == program)
            .map_or(words.len(), |index| index + 1);
        let arguments: Vec<String> = words[start..]
            .iter()
            .map(|word| {
                if word.literal_dollar || word.text.contains(['$', '`', '*', '?', '[', '{', '~']) {
                    vars::UNKNOWN.to_owned()
                } else {
                    word.text.clone()
                }
            })
            .collect();
        let count_arguments = arguments.len();
        let (count, positions) = calls.entry(program.to_owned()).or_default();
        for (index, value) in arguments.into_iter().take(9).enumerate() {
            if positions.len() <= index {
                // Earlier calls passed nothing here, so the value was empty.
                positions.push(if *count > 0 {
                    vec![String::new()]
                } else {
                    Vec::new()
                });
            }
            if !positions[index].contains(&value) {
                positions[index].push(value);
            }
        }
        for column in positions.iter_mut().skip(count_arguments) {
            if !column.contains(&String::new()) {
                column.push(String::new());
            }
        }
        *count += 1;
    }
    calls
        .into_iter()
        .map(|(name, (_, positions))| (name, positions))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_collect_every_literal_argument() {
        let segments = crate::tokenize::segments_with_terminators(
            "run() { echo \"$1\"; }; run a x; run b; run \"$c\"",
        );
        let names = definitions(&segments);
        assert_eq!(names, ["run"]);
        let calls = call_arguments(&segments, &names);
        let positions = &calls["run"];
        assert_eq!(positions[0], ["a", "b", vars::UNKNOWN]);
        assert!(positions[1].contains(&"x".to_owned()));
        assert!(positions[1].contains(&String::new()));
    }
}
