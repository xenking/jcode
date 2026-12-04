//! Whole-command variable facts, decided once before any of it is walked.
//!
//! Premise replaced: the gate used to trust a spelling and lose that trust as
//! the walk met a definition, so a definition written later, or inside a body
//! assessed earlier, arrived too late. That is now the grammar's job: a command
//! that could define or override a word is outside the closed grammar and gets
//! no loosening at all, so no word-meaning bookkeeping is needed here.
//!
//! What is left is the fact a command can establish about its own variables
//! without changing any word's meaning:
//!
//! - a `readonly` declaration means no later assignment in the command is a
//!   known value;
//! - a declaration or a sourced file whose names cannot be read, or a nameref,
//!   means every variable is unknown;
//! - a PATH assignment retires the PATH programs (`date`, `mktemp`, `pwd`) the
//!   value model reads, because they may now resolve to something else;
//! - `BASH_ENV` or `ENV` set means every child shell runs startup code.

use std::collections::BTreeSet;

use crate::{SHELL_CONTROL_PREFIXES, Token, assign, command_words, tokenize};

/// Programs the value model reads from PATH.
const PATH_PROGRAMS: &[&str] = &["date", "mktemp", "pwd"];

/// How deep literal `eval` and trap text is followed.
const MAX_TEXT_DEPTH: usize = 8;

/// The whole-command facts the walk consults.
#[derive(Debug, Default, Clone)]
pub(crate) struct Lookup {
    /// Names a readonly declaration anywhere in the command names.
    readonly: BTreeSet<String>,
    /// PATH has been assigned by code that already ran, so a PATH lookup is
    /// not the inherited one. The plan records where, because code this walk
    /// has not reached yet has not changed PATH.
    path_changed: bool,
    /// A declaration whose name cannot be read, or a nameref, so any variable
    /// may be written through another name.
    variables_unknown: bool,
    /// `BASH_ENV` or `ENV` is assigned, so child shells run startup code.
    shell_startup: bool,
}

impl Lookup {
    /// Names no assignment anywhere may make known.
    pub(crate) fn readonly_names(&self) -> impl Iterator<Item = &str> {
        self.readonly.iter().map(String::as_str)
    }

    /// Whether any variable may be written under another name.
    pub(crate) fn variables_unknown(&self) -> bool {
        self.variables_unknown
    }

    pub(crate) fn shell_startup(&self) -> bool {
        self.shell_startup
    }

    /// PATH was assigned by code that has now run.
    pub(crate) fn note_path_change(&mut self) {
        self.path_changed = true;
    }

    /// Whether a program the model reads from PATH is still the one the caller
    /// inherited. Only a PATH assignment can change that: the grammar keeps
    /// every definition out of a command that uses the model.
    pub(crate) fn path_program_known(&self, name: &str) -> bool {
        !(self.path_changed && PATH_PROGRAMS.contains(&name))
    }

    /// Code the gate cannot read (`source`) runs from here on, so no variable
    /// may be trusted any more.
    pub(crate) fn unreadable_code() -> Self {
        Self {
            variables_unknown: true,
            ..Self::default()
        }
    }

    /// Add `other`'s facts. Facts only accumulate.
    pub(crate) fn merge(&mut self, other: &Self) {
        self.readonly.extend(other.readonly.iter().cloned());
        self.variables_unknown |= other.variables_unknown;
        self.shell_startup |= other.shell_startup;
        self.path_changed |= other.path_changed;
    }

    /// Read every fact out of the whole command and the code it runs later.
    pub(crate) fn scan(&mut self, segments: &[(Vec<Token>, String)]) {
        self.scan_text(segments, 0, false);
    }

    /// `later` is true for text read out of an `eval` or a trap action: it can
    /// run unreadable code before the commands that follow it.
    fn scan_text(&mut self, segments: &[(Vec<Token>, String)], depth: usize, later: bool) {
        if depth > MAX_TEXT_DEPTH {
            self.variables_unknown = true;
            return;
        }
        for (raw, _) in segments {
            let words = command_words(raw);
            if sets_shell_startup(&words) {
                self.shell_startup = true;
            }
            let Some(at) = program_index(&words) else {
                continue;
            };
            let program = words[at].text.as_str();
            let args = &words[at + 1..];
            match program {
                "readonly" => self.scan_declaration(args, true),
                "declare" | "typeset" | "local" => self.scan_declaration(args, false),
                "source" | "." if later => {
                    self.variables_unknown = true;
                }
                "eval" => {
                    let source = args
                        .iter()
                        .map(|word| word.text.as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    if source.contains(['$', '`']) {
                        // Text assembled at runtime may assign anything.
                        self.variables_unknown = true;
                    } else {
                        self.scan_text(
                            &tokenize::segments_with_terminators(&source),
                            depth + 1,
                            true,
                        );
                    }
                }
                "trap" => {
                    if let Some(action) = trap_action(args) {
                        if action.contains(['$', '`']) {
                            // A trap that can fire before later commands may
                            // assign any variable.
                            if trap_acts_before_exit(args) {
                                self.variables_unknown = true;
                            }
                        } else {
                            self.scan_text(
                                &tokenize::segments_with_terminators(&action),
                                depth + 1,
                                true,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// `readonly`, `declare -r`, `typeset -r`, `local -r`. `readonly` declares
    /// whether or not a flag is present; the others only with `-r`.
    fn scan_declaration(&mut self, args: &[Token], readonly_word: bool) {
        let flags = flag_letters(args);
        // A nameref makes a later assignment write another variable.
        if flags.contains('n') {
            self.variables_unknown = true;
        }
        // `-p` prints and `-f` names functions; neither declares a variable.
        if flags.contains('p') || flags.contains('f') {
            return;
        }
        if !readonly_word && !flags.contains('r') {
            return;
        }
        for operand in args.iter().filter(|word| !word.is_flag()) {
            let name = assign::assigned_name(&operand.text);
            if assign::is_identifier(&name) {
                self.readonly.insert(name);
            } else {
                // `readonly "$NAME"`: the declared name cannot be read.
                self.variables_unknown = true;
            }
        }
    }
}

/// Whether a segment gives PATH a value from outside the gate's reading: an
/// assignment word or the operand of a word that writes a variable.
pub(crate) fn sets_path(words: &[Token]) -> bool {
    names_word(words, "PATH")
}

/// `BASH_ENV` or `ENV` set to a value, so every child shell runs startup code.
/// `unset` removes that code; it does not add any.
pub(crate) fn sets_shell_startup(words: &[Token]) -> bool {
    let program = program_index(words).map(|at| words[at].text.as_str());
    program != Some("unset") && (names_word(words, "BASH_ENV") || names_word(words, "ENV"))
}

fn names_word(words: &[Token], name: &str) -> bool {
    let program = program_index(words).map(|at| words[at].text.as_str());
    words
        .iter()
        .any(|word| assignment_name(&word.text) == Some(name))
        || match program {
            Some(
                "export" | "declare" | "typeset" | "local" | "readonly" | "unset" | "read"
                | "mapfile" | "readarray" | "getopts" | "let",
            ) => words
                .iter()
                .any(|word| assign::assigned_name(&word.text) == name),
            Some("printf") => words
                .windows(2)
                .any(|pair| pair[0].text == "-v" && assign::assigned_name(&pair[1].text) == name),
            _ => false,
        }
}

/// The name a `NAME=value` or `NAME+=value` word assigns, if it is one.
fn assignment_name(text: &str) -> Option<&str> {
    assign::split_assignment(text).map(|(name, _)| name)
}

/// Every function definition, with the body range the walk assesses once.
pub(crate) struct Definition {
    pub(crate) name: String,
    /// The first and last segment of the body, when the definition has one.
    pub(crate) body: Option<(usize, usize)>,
}

/// `name() { ... }`, `name() ( ... )` and `function name { ... }`.
pub(crate) fn definitions(segments: &[(Vec<Token>, String)]) -> Vec<Definition> {
    let mut found = Vec::new();
    for (index, (raw, end)) in segments.iter().enumerate() {
        let words = command_words(raw);
        let parens = end == "("
            && segments
                .get(index + 1)
                .is_some_and(|(next, end)| next.is_empty() && end == ")");
        let (name, start) = if parens {
            let Some(name) = words.last() else { continue };
            (name.text.clone(), index + 2)
        } else if let [function, name, ..] = words.as_ref()
            && function.text == "function"
            && words.iter().any(|word| word.text == "{")
        {
            (name.text.clone(), index)
        } else {
            continue;
        };
        if name == "function" {
            continue;
        }
        let body = body_end(segments, start).map(|last| (start, last));
        found.push(Definition { name, body });
    }
    found
}

/// The last segment of a body opening at `start` with `{` or `(`.
pub(crate) fn body_end(segments: &[(Vec<Token>, String)], start: usize) -> Option<usize> {
    let (raw, end) = segments.get(start)?;
    if raw.is_empty() && end == "(" {
        let mut depth = 0isize;
        for (index, (_, end)) in segments.iter().enumerate().skip(start) {
            depth += match end.as_str() {
                "(" => 1,
                ")" => -1,
                _ => 0,
            };
            if depth == 0 {
                return Some(index);
            }
        }
        return Some(segments.len() - 1);
    }
    let mut depth = 0isize;
    for (index, (raw, _)) in segments.iter().enumerate().skip(start) {
        for word in command_words(raw).iter() {
            depth += match word.text.as_str() {
                "{" => 1,
                "}" => -1,
                _ => 0,
            };
        }
        if depth <= 0 {
            return Some(index);
        }
    }
    Some(segments.len() - 1)
}

/// The index of the word a segment runs: after control words, assignment
/// prefixes and `builtin`/`command`, and after that builtin's own options.
pub(crate) fn program_index(words: &[Token]) -> Option<usize> {
    let mut at = 0;
    while words.get(at).is_some_and(|word| {
        SHELL_CONTROL_PREFIXES.contains(&word.text.as_str())
            || matches!(word.text.as_str(), "{" | "!")
            || assign::is_assignment_word(&word.text)
    }) {
        at += 1;
    }
    if matches!(
        words.get(at).map(|word| word.text.as_str()),
        Some("builtin" | "command")
    ) {
        at += 1;
        while words.get(at).is_some_and(Token::is_flag) {
            at += 1;
        }
    }
    words.get(at).map(|_| at)
}

/// The flag letters a builtin was given, without `-` and long-option dashes.
fn flag_letters(args: &[Token]) -> String {
    args.iter()
        .filter(|word| word.is_flag() && !word.text.starts_with("--"))
        .map(|word| &word.text[1..])
        .collect()
}

/// The action word of `trap ACTION SIGNAL`, when it is an action and not `-`.
fn trap_action(args: &[Token]) -> Option<String> {
    let action = args
        .iter()
        .find(|word| word.text != "--" && !word.is_flag())?;
    (action.text != "-").then(|| action.text.clone())
}

/// Whether a `trap` command installs an action that can run before the rest of
/// the command: `DEBUG`, `RETURN`, `ERR` and every real signal do. `EXIT`/`0`
/// and a missing signal list cannot.
fn trap_acts_before_exit(args: &[Token]) -> bool {
    let mut words = args
        .iter()
        .filter(|word| word.text != "--" && !word.is_flag());
    if words.next().is_none() {
        return false;
    }
    let signals: Vec<&Token> = words.collect();
    // `trap ACTION` with no signal is an error; it installs nothing.
    !signals.is_empty()
        && signals
            .iter()
            .any(|signal| !matches!(signal.text.to_ascii_uppercase().as_str(), "EXIT" | "0"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(command: &str) -> Lookup {
        let mut lookup = Lookup::default();
        lookup.scan(&tokenize::segments_with_terminators(command));
        lookup
    }

    #[test]
    fn a_readonly_declaration_everywhere_is_read() {
        for command in [
            "readonly V=1",
            "readonly -p",
            "declare -r V=1",
            "declare -rx V=1",
            "typeset -r V=1",
            "local -r V=1",
        ] {
            let lookup = lookup(command);
            let declared = lookup.readonly_names().any(|name| name == "V");
            assert_eq!(declared, command != "readonly -p", "{command}");
        }
    }

    #[test]
    fn unreadable_declarations_fail_closed() {
        assert!(lookup("readonly \"$NAME\"").variables_unknown());
        assert!(lookup("declare -n r=V").variables_unknown());
        assert!(!lookup("readonly V=1").variables_unknown());
    }

    #[test]
    fn path_and_shell_startup_assignments_are_seen() {
        let segments = tokenize::segments_with_terminators("PATH=/tmp:$PATH");
        assert!(sets_path(&segments[0].0));
        let mut changed = lookup("PATH=/tmp:$PATH");
        changed.note_path_change();
        assert!(!changed.path_program_known("date"));
        assert!(changed.path_program_known("grep"));
        assert!(lookup("env BASH_ENV=/tmp/x bash -c true").shell_startup());
        assert!(!lookup("rm -rf src").shell_startup());
    }
}
