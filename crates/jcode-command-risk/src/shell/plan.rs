//! Which commands the gate may follow in order, and what the rest changes.
//!
//! Premise replaced: the gate used to follow branches, loops, function calls
//! and traps to keep values known through them. Each construct followed that
//! way was one more way to make a delete look safe, so it follows none.
//!
//! The rule: a variable is known at a use only when straight-line code set
//! it. Straight-line code runs once, in source order: a command outside any
//! function body, loop, `if`/`case` or trap action. A subshell, `{ }` group,
//! pipeline element, background job, negation or `&&`/`||` list at that
//! level still runs once and in order, and the walk already keeps a
//! subshell's changes inside it and joins both sides of `&&`/`||`. A
//! variable assigned anywhere else, in any form, is unknown in the whole
//! command. A directory change anywhere else makes the directory unknown from
//! the start of its outermost construct on. Code that runs later (a function
//! body) is assessed once, where it is written, and sees a value only if
//! nothing after that point assigns it.

use std::collections::{BTreeMap, BTreeSet};

use super::{SHELL_CONTROL_PREFIXES, Token, command_words, tokenize, vars};

/// Builtins after which a prefix assignment may outlive the command.
const SPECIAL_BUILTINS: &[&str] = &[
    ":", ".", "eval", "exec", "export", "readonly", "set", "shift", "trap", "unset", "return",
    "exit", "break", "continue", "times", "source",
];

/// What the whole command does to variables and the directory.
#[derive(Debug, Default)]
pub(crate) struct Plan {
    /// Per segment: straight-line code, whose effects the walk applies.
    straight: Vec<bool>,
    /// Per segment: the first segment of a function body that starts there,
    /// and its last segment. The walk assesses a body once, where it starts.
    bodies: BTreeMap<usize, (String, usize)>,
    /// Variables some command outside straight-line code assigns.
    tainted: BTreeSet<String>,
    /// Straight-line assignment positions of each variable.
    sites: BTreeMap<String, Vec<usize>>,
    /// Every segment that may change the directory.
    cd_sites: Vec<usize>,
    /// From this segment on, the directory is unknown.
    unknown_directory_from: Option<usize>,
    /// Segments that run code the gate cannot read (`source`, `eval`, ...).
    opaque: Vec<usize>,
    /// Trap actions by the segment that registers them.
    traps: BTreeMap<usize, String>,
    /// Every function the command defines.
    functions: BTreeSet<String>,
    /// Code the gate cannot read runs outside straight-line code, so it may
    /// assign any variable on any pass.
    unreadable: bool,
    /// How many commands assign each variable, in any form and position.
    assignments: BTreeMap<String, usize>,
    /// `for NAME in <literal words>` loops by header segment: the name, the
    /// words and the `done` segment. See [`Plan::literal_loop`].
    loops: BTreeMap<usize, (String, Vec<String>, usize)>,
}

/// Above this many words a literal loop list is not followed.
const MAX_LOOP_WORDS: usize = 16;

enum Frame {
    Construct(usize),
    Subshell,
    Group,
}

impl Plan {
    pub(crate) fn new(segments: &[(Vec<Token>, String)]) -> Self {
        let mut plan = Plan {
            straight: vec![false; segments.len()],
            ..Plan::default()
        };
        plan.find_bodies(segments);
        let mut stack: Vec<Frame> = Vec::new();
        let mut loops = BTreeMap::new();
        let mut body_until = None;
        for (index, (raw, end)) in segments.iter().enumerate() {
            let words = command_words(raw);
            let first = words
                .iter()
                .map(|word| word.text.as_str())
                .find(|word| !matches!(*word, "!" | "then" | "do" | "else" | "elif"));
            if let Some((_, last)) = plan.bodies.get(&index) {
                body_until = Some(*last);
            }
            let in_body = body_until.is_some_and(|last| index <= last);
            if matches!(
                first,
                Some("if" | "for" | "while" | "until" | "case" | "select")
            ) {
                stack.push(Frame::Construct(index));
                if first == Some("for")
                    && let Some((name, list)) = literal_loop_header(&words)
                {
                    loops.insert(index, (name, list));
                }
            } else if first == Some("{") {
                stack.push(Frame::Group);
            }
            let construct = stack.iter().find_map(|frame| match frame {
                Frame::Construct(start) => Some(*start),
                Frame::Subshell | Frame::Group => None,
            });
            let nested = construct.is_some() || in_body;
            plan.straight[index] = !nested;
            plan.record(index, &words, nested, construct.unwrap_or(index));
            match first {
                Some("fi" | "done" | "esac") => {
                    if let Some(position) = stack
                        .iter()
                        .rposition(|frame| matches!(frame, Frame::Construct(_)))
                    {
                        if let Frame::Construct(start) = stack[position]
                            && first == Some("done")
                            && let Some((name, list)) = loops.remove(&start)
                        {
                            plan.loops.insert(start, (name, list, index));
                        }
                        stack.truncate(position);
                    }
                }
                Some("}") if matches!(stack.last(), Some(Frame::Group)) => {
                    stack.pop();
                }
                _ => {}
            }
            // `case` patterns end in `)`, so parens inside a case are not
            // subshells; everything there is nested anyway.
            let in_case_body = stack
                .iter()
                .any(|frame| matches!(frame, Frame::Construct(start) if segments[*start].0.iter().any(|word| word.text == "case")));
            if !in_case_body && !plan.defines_at(segments, index) {
                match end.as_str() {
                    "(" => stack.push(Frame::Subshell),
                    ")" if matches!(stack.last(), Some(Frame::Subshell)) => {
                        stack.pop();
                    }
                    _ => {}
                }
            }
        }
        // A loop variable is known in its own body only when the header is its
        // one assignment and no code the gate cannot read may assign it.
        if plan.unreadable || !plan.opaque.is_empty() || !plan.traps.is_empty() {
            plan.loops.clear();
        }
        let assignments = std::mem::take(&mut plan.assignments);
        plan.loops
            .retain(|_, (name, _, _)| assignments.get(name.as_str()) == Some(&1));
        plan
    }

    /// The exception to the rule: between the header of `for NAME in
    /// <literal words>` and its `done`, NAME is one of those words. Returns
    /// the name, the words and the `done` segment for a header segment.
    pub(crate) fn literal_loop(&self, header: usize) -> Option<&(String, Vec<String>, usize)> {
        self.loops.get(&header)
    }

    /// Whether `segments[index]` is the `name` of a `name()` definition.
    fn defines_at(&self, segments: &[(Vec<Token>, String)], index: usize) -> bool {
        segments[index].1 == "("
            && segments
                .get(index + 1)
                .is_some_and(|(next, end)| next.is_empty() && end == ")")
            || (index > 0
                && segments[index].0.is_empty()
                && segments[index].1 == ")"
                && self.defines_at(segments, index - 1))
    }

    /// Record every function body: `name() { ... }`, `name() ( ... )` and
    /// `function name { ... }`.
    fn find_bodies(&mut self, segments: &[(Vec<Token>, String)]) {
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
            let name = if name == "function" { continue } else { name };
            self.functions.insert(name.clone());
            if let Some(last) = body_end(segments, start) {
                self.bodies.insert(start, (name, last));
            }
        }
    }

    fn record(&mut self, index: usize, words: &[Token], nested: bool, outer: usize) {
        let effect = effects(words, &self.functions);
        for name in effect.names.iter().chain(&effect.sticky) {
            *self.assignments.entry(name.clone()).or_default() += 1;
        }
        if effect.cd {
            self.cd_sites.push(index);
            if nested {
                self.unknown_directory_from.get_or_insert(outer);
            }
        }
        if effect.opaque {
            self.opaque.push(index);
            self.unreadable |= nested;
        }
        self.tainted.extend(effect.sticky);
        for name in effect.names {
            if self.straight[index] {
                self.sites.entry(name).or_default().push(index);
            } else {
                self.tainted.insert(name);
            }
        }
        if let Some(action) = effect.trap {
            // The action runs later and can assign or move like nested code.
            let inner = Plan::new(&tokenize::segments_with_terminators(&action));
            self.tainted
                .extend(inner.sites.into_keys().chain(inner.tainted));
            if !inner.cd_sites.is_empty() {
                self.cd_sites.push(index);
                self.unknown_directory_from.get_or_insert(index);
            }
            if !inner.opaque.is_empty() {
                self.opaque.push(index);
                self.unreadable = true;
            }
            self.traps.insert(index, action);
        }
    }

    /// Whether code that runs later may meet code the gate cannot read.
    pub(crate) fn opaque_after(&self, at: usize) -> bool {
        self.opaque.iter().any(|site| *site > at)
    }

    pub(crate) fn moves_after(&self, at: usize) -> bool {
        self.cd_sites.iter().any(|site| *site > at)
    }

    /// Variables straight-line code assigns after `at`: code written at `at`
    /// that runs later may see any value of them.
    pub(crate) fn assigned_after_any(&self, at: usize) -> impl Iterator<Item = &str> {
        self.sites
            .iter()
            .filter(move |(_, sites)| sites.iter().any(|site| *site > at))
            .map(|(name, _)| name.as_str())
    }

    /// Variables the walk must keep unknown in the whole command.
    pub(crate) fn unknown_names(&self) -> impl Iterator<Item = &str> {
        self.tainted.iter().map(String::as_str)
    }

    /// Whether code the gate cannot read may assign any variable.
    pub(crate) fn unreadable(&self) -> bool {
        self.unreadable
    }

    /// Whether `set -e` proves that a failing command stops the script: no
    /// function, trap or unreadable code may turn it off first.
    pub(crate) fn errexit_trusted(&self) -> bool {
        self.functions.is_empty() && self.traps.is_empty() && !self.unreadable
    }

    /// Whether the directory at segment `index` is unknown.
    pub(crate) fn directory_unknown_at(&self, index: usize) -> bool {
        self.unknown_directory_from
            .is_some_and(|from| index >= from)
    }

    /// The last segment of a function body that starts at `start`.
    pub(crate) fn body_end(&self, start: usize) -> Option<usize> {
        self.bodies.get(&start).map(|(_, last)| *last)
    }

    /// Whether any command assigns `name`.
    pub(crate) fn assigns(&self, name: &str) -> bool {
        self.sites.contains_key(name) || self.tainted.contains(name)
    }
}

/// `for NAME in w1 w2 ...` whose words expand to nothing but themselves.
fn literal_loop_header(words: &[Token]) -> Option<(String, Vec<String>)> {
    let at = words.iter().position(|word| word.text == "for")?;
    let [name, keyword, list @ ..] = &words[at + 1..] else {
        return None;
    };
    let literal = |word: &Token| {
        !word.literal_dollar
            && !word.text.is_empty()
            && !word
                .text
                .contains(['$', '`', '*', '?', '[', ']', '{', '}', '~', '\\'])
    };
    (vars::is_identifier(&name.text)
        && keyword.text == "in"
        && !list.is_empty()
        && list.len() <= MAX_LOOP_WORDS
        && list.iter().all(literal))
    .then(|| {
        (
            name.text.clone(),
            list.iter().map(|word| word.text.clone()).collect(),
        )
    })
}

/// The last segment of a body opening at `start` with `{` or `(`.
fn body_end(segments: &[(Vec<Token>, String)], start: usize) -> Option<usize> {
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

#[derive(Default)]
struct Effects {
    names: Vec<String>,
    /// Assignment prefixes that may outlive the command: unknown everywhere.
    sticky: Vec<String>,
    cd: bool,
    opaque: bool,
    trap: Option<String>,
}

/// What one command assigns or changes, whatever its position.
fn effects(words: &[Token], functions: &BTreeSet<String>) -> Effects {
    let mut effect = Effects::default();
    for word in words {
        effect.names.extend(expansion_assignments(&word.text));
    }
    effect.names.extend(
        words
            .windows(2)
            .filter(|pair| matches!(pair[0].text.as_str(), "for" | "select"))
            .map(|pair| pair[1].text.clone()),
    );
    let mut rest = words
        .iter()
        .skip_while(|word| {
            SHELL_CONTROL_PREFIXES.contains(&word.text.as_str())
                || matches!(word.text.as_str(), "{" | "!")
        })
        .peekable();
    let mut prefix = Vec::new();
    while let Some(word) = rest.next_if(|word| vars::is_assignment_word(&word.text)) {
        prefix.push(assigned_name(&word.text));
    }
    while rest
        .next_if(|word| matches!(word.text.as_str(), "builtin" | "command"))
        .is_some()
    {}
    let rest: Vec<&Token> = rest.collect();
    let Some((program, args)) = rest.split_first() else {
        effect.names.extend(prefix);
        return effect;
    };
    let name = program.text.as_str();
    // A prefix on a function, special builtin or computed program word can
    // reach code this command runs in its own shell.
    if functions.contains(name) || SPECIAL_BUILTINS.contains(&name) || name.contains('$') {
        effect.sticky.extend(prefix);
    }
    let operands = args
        .iter()
        .filter(|word| !word.is_flag())
        .map(|word| assigned_name(&word.text));
    match name {
        "export" | "declare" | "local" | "readonly" | "typeset" => {
            if args.iter().any(|word| {
                word.is_flag() && !word.text.starts_with("--") && word.text.contains('n')
            }) {
                // A nameref makes later assignments write another variable.
                effect.opaque = true;
            }
            effect.names.extend(operands);
        }
        "read" | "mapfile" | "readarray" | "unset" | "getopts" | "let" => {
            effect.names.extend(operands)
        }
        "printf" => effect.names.extend(
            args.windows(2)
                .filter(|pair| pair[0].text == "-v")
                .map(|pair| pair[1].text.clone()),
        ),
        "set" | "shift" => effect.names.extend((1..=9).map(|index| index.to_string())),
        // PWD follows the directory, which has its own rule.
        "cd" | "pushd" | "popd" => effect.cd = true,
        "eval" | "source" | "." => effect.opaque = true,
        "trap" => match args.iter().find(|word| word.text != "--") {
            Some(word) if word.is_flag() || word.text == "-" => {}
            Some(word) => effect.trap = Some(word.text.clone()),
            None => {}
        },
        _ => {}
    }
    effect
        .names
        .retain(|name| vars::is_identifier(name) || name.parse::<u8>().is_ok());
    effect
}

/// The name an assignment word or operand names (`A=1`, `A+=1`, `A[0]=1`).
fn assigned_name(text: &str) -> String {
    text.split(['=', '+', '['])
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// Variables a word assigns while it expands: `${NAME:=value}`,
/// `${NAME=value}`, and any name inside `$(( ))` arithmetic that assigns.
fn expansion_assignments(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for part in text.split("${").skip(1) {
        let end = part
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(part.len());
        if part[end..].starts_with(":=") || part[end..].starts_with('=') {
            names.push(part[..end].to_owned());
        }
    }
    for expression in text
        .split("$((")
        .skip(1)
        .filter_map(|part| part.split("))").next())
    {
        if expression.contains(['=', '+', '-']) {
            names.extend(
                expression
                    .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .filter(|word| vars::is_identifier(word))
                    .map(str::to_owned),
            );
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(command: &str) -> (Plan, Vec<(Vec<Token>, String)>) {
        let segments = tokenize::segments_with_terminators(command);
        (Plan::new(&segments), segments)
    }

    #[test]
    fn only_top_level_first_list_commands_are_straight() {
        let (plan, segments) =
            plan("A=1; B=2 && C=3; for x in a; do D=4; done; if a; then E=5; fi");
        let straight: Vec<String> = segments
            .iter()
            .zip(&plan.straight)
            .filter(|(_, straight)| **straight)
            .filter_map(|((words, _), _)| words.first().map(|word| word.text.clone()))
            .collect();
        assert_eq!(straight, ["A=1", "B=2", "C=3"]);
        for name in ["x", "D", "E"] {
            assert!(plan.tainted.contains(name), "{name}");
        }
    }

    #[test]
    fn bodies_are_found_in_every_form() {
        let (plan, _) = plan("f() { a; }; g() ( b ); function h { c; }; f; g; h");
        let names: BTreeSet<&str> = plan
            .bodies
            .values()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(names, BTreeSet::from(["f", "g", "h"]));
    }

    #[test]
    fn expansions_that_assign_are_seen() {
        assert_eq!(expansion_assignments("${HOME:=/x}/${Y}"), ["HOME"]);
        assert_eq!(expansion_assignments("$((i=i+1))"), ["i", "i"]);
    }
}
