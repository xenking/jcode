//! What the whole command defines, decided once before any of it is walked.
//!
//! Premise replaced: the gate used to trust a spelling and lose that trust as
//! the walk met a definition, so a definition written later, or inside a body
//! assessed earlier, arrived too late. The gate also followed each variable
//! through the assignment that set its last value, so a declaration that made
//! a later assignment fail was invisible.
//!
//! The rule: a word the gate gives a meaning to has that meaning only when the
//! command does not define it anywhere. A function, alias, `enable -n`, `-f` or
//! `hash -p` with such a name removes the meaning for the whole command, in
//! either order and at any nesting depth, including literal `eval` text and
//! trap actions. A `readonly`, `declare -r`, `typeset -r` or `local -r` of a
//! name means no assignment to that name is a known value anywhere. When the
//! scan cannot read the names it needs, it decides nothing is known.

use std::collections::BTreeSet;

use crate::{
    RiskFinding, RiskLevel, SHELL_CONTROL_PREFIXES, Token, assign, command_words, tokenize,
};

/// Words whose spelling this crate relies on to mean one specific thing: the
/// program a call runs, the value a substitution prints, the variable an
/// assignment sets, the directory a builtin enters, or a harmless reading of a
/// flag.
///
/// This is the one list. Every recogniser asks [`Lookup::trusts`] (or
/// [`Lookup::trusts_builtin`] behind `builtin`/`command`) before it acts on a
/// spelling, and the test at the bottom fails when the crate special-cases a
/// word this list does not name.
///
/// Deliberately absent:
/// - words that only add scrutiny when seen (`rm`, `chmod`, `chown`, `mv`,
///   `ssh`, ...): defining one can make the gate refuse more, never less;
/// - `alias`, `unalias`, `hash`, `enable` and `shopt`, whose *arguments* are
///   read unconditionally: no definition of the word itself can make a name
///   that command defines more trusted.
pub(crate) const GATE_WORDS: &[&str] = &[
    // The directory builtins.
    "cd",
    "pushd",
    "popd",
    // Wrappers the assessor unwraps to reach the real program.
    "sudo",
    "doas",
    "env",
    "nice",
    "ionice",
    "time",
    "timeout",
    "nohup",
    "xargs",
    "command",
    "builtin",
    "exec",
    "setsid",
    "stdbuf",
    "chroot",
    "su",
    "watch",
    // Words that establish a variable's value.
    "export",
    "declare",
    "local",
    "readonly",
    "typeset",
    "unset",
    "read",
    "mapfile",
    "readarray",
    "getopts",
    "let",
    "printf",
    "set",
    "shift",
    // Words that run code or print a value the gate reads.
    "eval",
    "trap",
    "source",
    ".",
    "date",
    "mktemp",
    "pwd",
    // Process control the gate reads as proof a step stopped the command.
    "exit",
    // Programs whose particular flags the gate treats as harmless.
    "find",
    "git",
    "ln",
    // Shells whose script text the gate reads.
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "fish",
];

/// Words the gate trusts to print a value, resolved through PATH.
const PATH_WORDS: &[&str] = &["date", "mktemp"];

/// How deep literal `eval` and trap text is followed.
const MAX_TEXT_DEPTH: usize = 8;

/// The whole-command facts a recogniser consults.
#[derive(Debug, Default, Clone)]
pub(crate) struct Lookup {
    /// A function or alias definition of this name.
    shadowed: BTreeSet<String>,
    /// The name no longer reaches the builtin or PATH program the gate assumed,
    /// even under `builtin`: `enable -n`, `enable -f` or `hash -p`.
    overridden: BTreeSet<String>,
    /// Names a readonly declaration anywhere in the command names.
    readonly: BTreeSet<String>,
    /// PATH has been assigned by code that already ran, so a PATH lookup is
    /// not the inherited one. The plan records where, because code this walk
    /// has not reached yet has not changed PATH.
    path_changed: bool,
    /// A definition whose name cannot be read, so any word may be defined.
    definitions_unknown: bool,
    /// A readonly declaration whose name cannot be read, or a nameref, so any
    /// variable may be written through another name.
    variables_unknown: bool,
    /// `BASH_ENV` or `ENV` is assigned, so child shells run startup code.
    shell_startup: bool,
    /// `shopt -s cdable_vars` is set, so `cd NAME` may enter `$NAME`.
    cd_targets_unknown: bool,
}

impl Lookup {
    /// Whether the gate may use what `word` means. A word outside
    /// [`GATE_WORDS`] has no meaning the gate relies on, so it stays true.
    pub(crate) fn trusts(&self, word: &str) -> bool {
        !GATE_WORDS.contains(&word)
            || (!self.definitions_unknown
                && !self.shadowed.contains(word)
                && !self.overridden.contains(word)
                && !(self.path_changed && PATH_WORDS.contains(&word)))
    }

    /// Behind `builtin` or `command`, bash bypasses functions and aliases but
    /// still honours a disabled builtin and a forced PATH entry.
    pub(crate) fn trusts_builtin(&self, word: &str) -> bool {
        !GATE_WORDS.contains(&word)
            || (!self.definitions_unknown && !self.overridden.contains(word))
    }

    /// Names no assignment anywhere may make known.
    pub(crate) fn readonly_names(&self) -> impl Iterator<Item = &str> {
        self.readonly.iter().map(String::as_str)
    }

    /// Whether any variable may be written under another name.
    pub(crate) fn variables_unknown(&self) -> bool {
        self.variables_unknown
    }

    /// Whether a definition's name could not be read.
    #[cfg(test)]
    pub(crate) fn definitions_unknown(&self) -> bool {
        self.definitions_unknown
    }

    pub(crate) fn shell_startup(&self) -> bool {
        self.shell_startup
    }

    /// Whether `cd NAME` may enter the directory `$NAME` names.
    pub(crate) fn cd_targets_unknown(&self) -> bool {
        self.cd_targets_unknown
    }

    /// PATH was assigned by code that has now run.
    pub(crate) fn note_path_change(&mut self) {
        self.path_changed = true;
    }

    /// Any gate word may be defined: code the scan cannot read runs.
    pub(crate) fn untrust_words(&mut self) {
        self.definitions_unknown = true;
    }

    /// Code the gate cannot read (`source`, a runtime `eval`) runs from here
    /// on, so nothing about a name may be trusted any more.
    pub(crate) fn nothing_trusted() -> Self {
        Self {
            definitions_unknown: true,
            variables_unknown: true,
            path_changed: true,
            cd_targets_unknown: true,
            ..Self::default()
        }
    }

    /// Add `other`'s facts. Facts only accumulate: a later walk over code that
    /// runs later never regains trust a defined name lost.
    pub(crate) fn merge(&mut self, other: &Self) {
        self.shadowed.extend(other.shadowed.iter().cloned());
        self.overridden.extend(other.overridden.iter().cloned());
        self.readonly.extend(other.readonly.iter().cloned());
        self.definitions_unknown |= other.definitions_unknown;
        self.variables_unknown |= other.variables_unknown;
        self.shell_startup |= other.shell_startup;
        self.path_changed |= other.path_changed;
        self.cd_targets_unknown |= other.cd_targets_unknown;
    }

    /// Read every fact out of the whole command and the code it runs later.
    pub(crate) fn scan(&mut self, segments: &[(Vec<Token>, String)]) {
        self.scan_text(segments, 0, false);
    }

    /// `later` is true for text read out of an `eval` or a trap action: it can
    /// run unreadable code before the commands that follow it.
    fn scan_text(&mut self, segments: &[(Vec<Token>, String)], depth: usize, later: bool) {
        if depth > MAX_TEXT_DEPTH {
            self.definitions_unknown = true;
            self.variables_unknown = true;
            return;
        }
        for definition in definitions(segments) {
            self.shadowed.insert(definition.name);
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
                "alias" => self.scan_alias(args),
                // Removing an alias cannot make a name less trusted.
                "unalias" => {}
                "enable" => self.scan_enable(args),
                "hash" => self.scan_hash(args),
                "shopt" => self.scan_shopt(args),
                "readonly" => self.scan_declaration(args, true),
                "declare" | "typeset" | "local" => self.scan_declaration(args, false),
                // A file the gate cannot read may define any word. At the top
                // level the walk stops trusting words from this point on; in
                // text that runs later, the whole command loses the meaning.
                "source" | "." if later => {
                    self.definitions_unknown = true;
                    self.variables_unknown = true;
                }
                "eval" => {
                    let source = args
                        .iter()
                        .map(|word| word.text.as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    if source.contains(['$', '`']) {
                        // Text assembled at runtime may define anything. The
                        // walk already refuses this case outright.
                        self.definitions_unknown = true;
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
                            // define any word, and its text cannot be read.
                            // One that only runs at exit cannot affect them.
                            if trap_acts_before_exit(args) {
                                self.definitions_unknown = true;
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

    fn scan_alias(&mut self, args: &[Token]) {
        for word in args.iter().filter(|word| !word.is_flag()) {
            let Some((name, _)) = word.text.split_once('=') else {
                // `alias name` prints the definition instead of making one.
                continue;
            };
            if assign::is_identifier(name) {
                self.shadowed.insert(name.to_owned());
            } else {
                self.definitions_unknown = true;
            }
        }
    }

    fn scan_enable(&mut self, args: &[Token]) {
        let flags = flag_letters(args);
        let operands: Vec<&Token> = args.iter().filter(|word| !word.is_flag()).collect();
        if flags.contains('n') {
            for operand in &operands {
                self.override_word(&operand.text);
            }
        } else if flags.contains('f') {
            // `enable -f FILE NAME`: the first operand is the library.
            for operand in operands.iter().skip(1) {
                self.override_word(&operand.text);
            }
        }
    }

    fn scan_shopt(&mut self, args: &[Token]) {
        // `shopt -s cdable_vars`: `cd NAME` with a word that is not a
        // directory enters the directory the variable NAME names.
        if flag_letters(args).contains('s')
            && args
                .iter()
                .any(|word| !word.is_flag() && word.text == "cdable_vars")
        {
            self.cd_targets_unknown = true;
        }
    }

    fn scan_hash(&mut self, args: &[Token]) {
        if !flag_letters(args).contains('p') {
            return;
        }
        // `hash -p PATH NAME`: the name now resolves to PATH.
        let operands: Vec<&Token> = args.iter().filter(|word| !word.is_flag()).collect();
        match operands.as_slice() {
            [_, name] => self.override_word(&name.text),
            [] => {}
            _ => self.definitions_unknown = true,
        }
    }

    fn override_word(&mut self, name: &str) {
        if assign::is_identifier(name) {
            self.overridden.insert(name.to_owned());
        } else {
            self.definitions_unknown = true;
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

/// The finding every recogniser gives when a definition has taken a word over.
pub(crate) fn redefined(name: &str) -> RiskFinding {
    RiskFinding {
        level: RiskLevel::Confirm,
        reason: format!(
            "`{name}` is defined or overridden elsewhere in this command, so the gate cannot \
             prove what this call does; remove that definition and run the command directly"
        ),
        target: Some(name.to_owned()),
    }
}

/// What a recogniser may trust about the word it found. A recogniser outside
/// this module asks this, never the facts themselves.
pub(crate) enum Trust<'a> {
    /// The whole command's facts.
    Facts(&'a Lookup),
    /// A program that runs as a new process, which no definition in this
    /// command can reach (`find -exec` payloads).
    All,
    /// Code the gate cannot read has run, so no gate word keeps a meaning.
    Nothing,
}

impl Trust<'_> {
    pub(crate) fn trusts(&self, word: &str) -> bool {
        match self {
            Trust::Facts(facts) => facts.trusts(word),
            Trust::All => true,
            Trust::Nothing => !GATE_WORDS.contains(&word),
        }
    }

    pub(crate) fn trusts_builtin(&self, word: &str) -> bool {
        match self {
            Trust::Facts(facts) => facts.trusts_builtin(word),
            Trust::All => true,
            Trust::Nothing => !GATE_WORDS.contains(&word),
        }
    }

    /// Whether `cd NAME` may enter the directory `$NAME` names.
    pub(crate) fn cd_targets_unknown(&self) -> bool {
        match self {
            Trust::Facts(facts) => facts.cd_targets_unknown(),
            Trust::All => false,
            Trust::Nothing => true,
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
    fn a_definition_anywhere_removes_the_meaning() {
        for command in [
            "cd() { :; }; cd /tmp",
            "cd /tmp; cd() { :; }",
            "f() { cd() { :; }; }; f",
            "( cd() { :; } )",
            "eval 'cd() { :; }'",
            "trap 'cd() { :; }' EXIT",
            "alias cd=/bin/false",
            "enable -n cd",
            "hash -p /bin/false cd",
        ] {
            assert!(!lookup(command).trusts("cd"), "{command}");
        }
    }

    #[test]
    fn builtin_bypasses_a_function_but_not_a_disabled_builtin() {
        assert!(lookup("cd() { :; }").trusts_builtin("cd"));
        assert!(!lookup("enable -n cd").trusts_builtin("cd"));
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
        assert!(lookup("alias \"$NAME=x\"").definitions_unknown());
        assert!(lookup("hash -p /bin/false \"$NAME\"").definitions_unknown());
        assert!(!lookup("readonly V=1").definitions_unknown());
    }

    #[test]
    fn path_and_shell_startup_assignments_are_seen() {
        let segments = tokenize::segments_with_terminators("PATH=/tmp:$PATH");
        assert!(sets_path(&segments[0].0));
        let mut changed = lookup("PATH=/tmp:$PATH");
        changed.note_path_change();
        assert!(!changed.trusts("date"));
        assert!(changed.trusts("pwd"));
        assert!(lookup("env BASH_ENV=/tmp/x bash -c true").shell_startup());
        assert!(!lookup("rm -rf src").shell_startup());
    }

    #[test]
    fn a_removal_does_not_remove_a_meaning() {
        let lookup = lookup("unalias cd; hash -r; enable cd");
        assert!(lookup.trusts("cd"));
    }

    #[test]
    fn every_recognised_word_is_in_the_one_list() {
        // Words the crate special-cases as a program or operand, gathered from
        // the recognisers. A new one must be added to GATE_WORDS or listed as
        // deliberately absent in its doc comment.
        const RECOGNISED: &[&str] = &[
            "cd",
            "pushd",
            "popd",
            "builtin",
            "command",
            "export",
            "declare",
            "local",
            "readonly",
            "typeset",
            "read",
            "mapfile",
            "readarray",
            "unset",
            "getopts",
            "let",
            "printf",
            "set",
            "shift",
            "eval",
            "source",
            ".",
            "trap",
            "date",
            "mktemp",
            "pwd",
            "exit",
            "find",
            "git",
            "ln",
            "sh",
            "bash",
            "zsh",
            "dash",
            "ksh",
            "fish",
            "sudo",
            "doas",
            "env",
            "nice",
            "ionice",
            "time",
            "timeout",
            "nohup",
            "xargs",
            "exec",
            "setsid",
            "stdbuf",
            "chroot",
            "su",
            "watch",
        ];
        for word in RECOGNISED {
            assert!(GATE_WORDS.contains(word), "{word}");
        }
        for word in ["alias", "unalias", "hash", "enable", "shopt"] {
            assert!(!GATE_WORDS.contains(&word), "{word} reads its operands");
        }
    }

    #[test]
    fn a_definition_of_every_listed_word_is_seen() {
        for word in GATE_WORDS {
            for command in [
                format!("{word}() {{ :; }}"),
                format!("function {word} {{ :; }}"),
                format!("alias {word}=x"),
                format!("enable -n {word}"),
                format!("hash -p /bin/true {word}"),
            ] {
                assert!(!lookup(&command).trusts(word), "{command}");
            }
        }
    }
}
