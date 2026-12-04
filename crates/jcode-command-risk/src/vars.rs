//! Same-command variable resolution.
//!
//! The path layer treats an unexpanded `$VAR` as unknowable, which is correct in
//! general but wrong for the shell idiom that names a scratch file once and uses
//! it later:
//!
//! ```text
//! R=$HOME/.jcode/scratch/cm-check; cargo test > $R/out.ndjson 2> $R/err.log
//! for w in gro sar; do rm -rf ~/.jcode/wt/$w/target; done
//! ```
//!
//! Nothing here guesses. A variable is only resolved when this same command line
//! assigns it a literal value (or a value built from variables that are already
//! known). Anything read from the environment, from a command substitution, or
//! from a glob stays unresolved and therefore stays at the Confirm tier.
//!
//! Values are kept as shell words, not as resolved paths, because the shell
//! splices them into a larger word: `for w in gro` used as `~/.jcode/wt/$w`
//! means `~/.jcode/wt/gro`, not `<cwd>/gro` glued onto a prefix.

use std::collections::{BTreeMap, BTreeSet};

use crate::lookup::Lookup;

use super::{RiskContext, Token, assign, tokenize, word_ops};

#[path = "vars_positional.rs"]
mod positional;

/// Variables whose value the guard supplies itself. An assignment rebinds them
/// like any other variable: a later `~`, `$HOME` or `$TMPDIR` expands to the new
/// value when it is known and stays unresolved when it is not. Protection is
/// always judged against the real home directory, never the rebound one.
pub(crate) const TRUSTED_VARS: &[&str] = &["HOME", "JCODE_SCRATCH_DIR", "TMPDIR"];

/// Words that may precede an assignment without making it an argument.
const ASSIGNMENT_PREFIXES: &[&str] = &["export", "declare", "local", "readonly", "typeset"];

/// Expansion caps. Exceeding either keeps the token unresolved, which escalates
/// instead of silently dropping a value: a dropped loop iteration could hide a
/// protected path.
const MAX_VARIANTS: usize = 64;
/// One segment cannot produce more shell words than this. Beyond it the whole
/// segment is assessed unresolved (Confirm) rather than risking a truncated set.
const MAX_SEGMENT_VARIANTS: usize = 256;
pub(crate) const UNKNOWN: &str = "$__jcode_unresolved_path";
/// A variable set on only one side of `&&`, `||` or a loop. Where that side
/// did not run, it keeps whatever the caller's environment held.
pub(crate) const ONE_BRANCH: &str = "$__jcode_assigned_on_one_branch";

/// Special builtins. In POSIX mode an assignment written before one of them
/// outlives the command, so `HOME=/x :` may rebind HOME for the rest of the line.
pub(crate) const SPECIAL_BUILTINS: &[&str] = &[
    ":", ".", "eval", "exec", "export", "readonly", "set", "shift", "trap", "unset", "return",
    "exit", "break", "continue", "times", "source",
];

/// How a variable depends on an `mktemp` whose failure was not checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unchecked {
    /// Holds the `mktemp` output itself, so it is empty when `mktemp` fails.
    Direct,
    /// Built from such a variable, so it may hold only the text around it.
    Derived,
}

/// Values assigned on this command line, in source order.
#[derive(Debug, Default, Clone)]
pub(crate) struct VarEnv {
    values: BTreeMap<String, Vec<String>>,
    unchecked: BTreeMap<String, Unchecked>,
    runtime_home: Option<Vec<String>>,
    /// What the whole command defines. Every trust decision reads it.
    facts: Lookup,
    /// Variables some command assigns outside straight-line code. They stay
    /// unknown whatever straight-line code assigns them.
    pinned: BTreeSet<String>,
    /// Every variable stays unknown: code the gate cannot read may assign any
    /// of them on any pass.
    pinned_all: bool,
    /// The command is outside the closed grammar, so no same-command value may
    /// be used at all: a construct may assign any name, in any form.
    frozen: bool,
}

impl VarEnv {
    pub(crate) fn join(&mut self, other: Self) {
        self.facts.merge(&other.facts);
        self.pinned.extend(other.pinned);
        self.pinned_all |= other.pinned_all;
        for (name, taint) in other.unchecked {
            let entry = self.unchecked.entry(name).or_insert(taint);
            if taint == Unchecked::Derived {
                *entry = taint;
            }
        }
        for (name, value) in &mut self.values {
            match other.values.get(name) {
                Some(theirs) if theirs == value => {}
                // Either branch may have run, so the value is one of both.
                Some(theirs)
                    if !value.iter().chain(theirs).any(|v| v.contains(['$', '`']))
                        && value.len() + theirs.len() <= MAX_VARIANTS =>
                {
                    for candidate in theirs {
                        if !value.contains(candidate) {
                            value.push(candidate.clone());
                        }
                    }
                }
                Some(_) => *value = vec![UNKNOWN.into()],
                None => one_branch(value),
            }
        }
        for (name, mut theirs) in other.values {
            if let std::collections::btree_map::Entry::Vacant(slot) = self.values.entry(name) {
                one_branch(&mut theirs);
                slot.insert(theirs);
            }
        }
    }

    pub(crate) fn invalidate(&mut self) {
        for value in self.values.values_mut() {
            *value = vec![UNKNOWN.into()];
        }
        for name in TRUSTED_VARS {
            self.set(name, vec![UNKNOWN.into()]);
        }
    }

    /// Add facts the whole command establishes, such as the ones a pre-pass
    /// already read from a function body.
    pub(crate) fn learn(&mut self, facts: &Lookup) {
        self.facts.merge(facts);
    }

    /// A copy of the facts, so a caller cannot work on this environment's
    /// field.
    pub(crate) fn facts(&self) -> Lookup {
        self.facts.clone()
    }

    /// The command is outside the closed grammar. Keep the facts the walk reads
    /// (a definition still removes a word's meaning), but no same-command value:
    /// a construct the grammar does not model may assign any name.
    pub(crate) fn freeze(&mut self) {
        self.frozen = true;
    }

    pub(crate) fn frozen(&self) -> bool {
        self.frozen
    }

    /// Whether a declaration or `source` makes every variable unknown.
    pub(crate) fn untrust_variables(&mut self) {
        self.learn(&Lookup::unreadable_code());
        self.pin_all();
    }

    /// PATH was assigned by code that has now run, so a PATH lookup is no
    /// longer the inherited one.
    pub(crate) fn note_path_change(&mut self) {
        self.facts.note_path_change();
    }

    pub(crate) fn runtime(ctx: &RiskContext) -> Self {
        let mut env = Self::default();
        for (name, value) in [
            ("HOME", &ctx.home_dir),
            ("TMPDIR", &ctx.temp_dir),
            ("JCODE_SCRATCH_DIR", &ctx.scratch_dir),
            ("PWD", &ctx.working_dir),
        ] {
            if let Some(value) = value.as_deref().and_then(|p| p.to_str()) {
                env.set(name, vec![value.to_owned()]);
            }
        }
        // The path layer expands `~` against the real home itself, which keeps
        // the refusal text in the user's spelling until HOME is rebound.
        env.runtime_home = env.values.get("HOME").cloned();
        env
    }

    /// Read every same-command assignment and `for NAME in ...` list. Only the
    /// tests need the whole-line view; the assessor folds segments in order.
    #[cfg(test)]
    pub(crate) fn collect(segments: &[Vec<Token>]) -> Self {
        let mut env = Self::default();
        for segment in segments {
            env.collect_loops(segment);
            env.absorb(segment, true, false, true);
        }
        env
    }

    /// Fold one segment's assignments into the environment. Callers that assess
    /// segments in source order should do this just before expanding the
    /// segment, so a variable used *before* it is assigned stays unresolved.
    pub(crate) fn absorb(
        &mut self,
        segment: &[Token],
        definite: bool,
        abort_on_failure: bool,
        local_declares: bool,
    ) {
        if self.frozen {
            return;
        }
        let segment = trim_control(segment);
        // `X=1 cmd` scopes X to cmd. Only the words after the prefix decide
        // whether this shell's own variables change.
        let prefix = segment
            .iter()
            .take_while(|word| assign::is_assignment_word(&word.text))
            .count();
        let mut rest = &segment[prefix..];
        while rest
            .first()
            .is_some_and(|word| matches!(word.text.as_str(), "builtin" | "command"))
        {
            rest = &rest[1..];
        }
        let first = rest.first().map(|word| word.text.as_str());
        if definite || first == Some("for") {
            self.collect_loops(segment);
        }
        // `local` outside a function is an error: it sets nothing.
        let declares =
            |name: &str| ASSIGNMENT_PREFIXES.contains(&name) && (name != "local" || local_declares);
        if matches!(
            first,
            Some("unset" | "read" | "readarray" | "mapfile" | "getopts" | "printf" | "let")
        ) {
            for word in rest.iter().skip(1) {
                let name =
                    assign::split_assignment(&word.text).map_or(word.text.as_str(), |(n, _)| n);
                if self.values.contains_key(name) {
                    self.set(name, vec![UNKNOWN.into()]);
                }
            }
        }
        let export = first.is_some_and(declares);
        let standalone = rest.is_empty();
        if !standalone && first.is_some_and(|first| SPECIAL_BUILTINS.contains(&first)) {
            for word in &segment[..prefix] {
                if let Some((name, _)) = assign::split_assignment(&word.text) {
                    self.set(name, vec![UNKNOWN.into()]);
                    self.unchecked.remove(name);
                }
            }
        }
        if matches!(first, Some("set" | "shift")) && (self.pinned_all || self.pinned.contains("1"))
        {
            self.forget_positional();
            return;
        }
        if first == Some("set") {
            let args = &rest[1..];
            if args.first().is_some_and(|word| word.text == "--") {
                self.set_positional(&args[1..], definite);
            } else if args.iter().any(|word| !word.text.starts_with(['-', '+'])) {
                self.forget_positional();
            }
            return;
        }
        if first == Some("shift") {
            match rest.get(1).map(|word| word.text.parse::<usize>()) {
                None if definite => self.shift_positional(1),
                Some(Ok(count)) if definite => self.shift_positional(count),
                _ => self.forget_positional(),
            }
            return;
        }
        let words = if standalone {
            &segment[..prefix]
        } else if export {
            &rest[1..]
        } else {
            return;
        };
        let checked = abort_on_failure && standalone && segment.len() == 1;
        for word in words {
            let Some((name, value)) = assign::split_assignment(&word.text) else {
                continue;
            };
            let append = word.text[name.len()..].starts_with("+=");
            let mut taint = None;
            let mut values = if !definite || word.literal_dollar {
                None
            } else if let Some(template) = self.mktemp(value) {
                taint = (!checked).then_some(Unchecked::Direct);
                Some(vec![template])
            } else if matches!(value, "$(pwd)" | "`pwd`") && self.facts.path_program_known("pwd") {
                self.values.get("PWD").cloned()
            } else {
                if self.unchecked_reference(value).is_some() {
                    taint = Some(Unchecked::Derived);
                }
                self.resolve_word(value).filter(|values| {
                    values
                        .iter()
                        .all(|value| !value.contains(['$', '`', '*', '?', '[', '{']))
                })
            };
            if append {
                values = values.zip(self.values.get(name)).and_then(|(tail, head)| {
                    let joined: Vec<String> = head
                        .iter()
                        .flat_map(|head| tail.iter().map(move |tail| format!("{head}{tail}")))
                        .filter(|value| !value.contains('$'))
                        .collect();
                    (joined.len() <= MAX_VARIANTS).then_some(joined)
                });
                taint = taint.or_else(|| self.unchecked.get(name).copied());
            }
            match taint {
                Some(taint) => self.unchecked.insert(name.to_owned(), taint),
                None => self.unchecked.remove(name),
            };
            self.set(name, values.unwrap_or_else(|| vec![UNKNOWN.into()]));
        }
    }

    /// The single known directory `cd` with no argument would enter.
    pub(crate) fn home(&self) -> Option<std::path::PathBuf> {
        match self.values.get("HOME")?.as_slice() {
            [home] if home.starts_with('/') => Some(home.into()),
            _ => None,
        }
    }

    /// Record the directories the shell may be in, or forget them when unknown.
    pub(crate) fn set_pwd(&mut self, directories: &[Option<std::path::PathBuf>]) {
        let values = directories
            .iter()
            .map(|directory| directory.as_deref().and_then(|path| path.to_str()))
            .collect::<Option<Vec<_>>>()
            .filter(|values| !values.is_empty())
            .map_or_else(
                || vec![UNKNOWN.to_owned()],
                |values| values.into_iter().map(str::to_owned).collect(),
            );
        self.set("PWD", values);
    }

    /// The first reference in `word` to a variable that an unchecked `mktemp`
    /// may have left empty. `${V:?}` aborts on an empty value, so it does not
    /// count. A leading `~` reads HOME.
    pub(crate) fn unchecked_reference(&self, word: &str) -> Option<(&str, Unchecked)> {
        if self.unchecked.is_empty() {
            return None;
        }
        if (word == "~" || word.starts_with("~/"))
            && let Some(taint) = self.unchecked.get("HOME")
        {
            return Some(("HOME", *taint));
        }
        let mut rest = word;
        while let Some(dollar) = rest.find('$') {
            let tail = &rest[dollar..];
            let (name, end) = match parse_var(tail) {
                Some(found) => found,
                None => match tail
                    .strip_prefix("${")
                    .and_then(|body| body.split_once('}'))
                {
                    Some((body, _)) => {
                        let name = body
                            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                            .next()
                            .unwrap_or_default();
                        if body[name.len()..].starts_with(":?") {
                            rest = &tail[body.len() + 3..];
                            continue;
                        }
                        (name, body.len() + 3)
                    }
                    None => ("", 1),
                },
            };
            if let Some((key, taint)) = self.unchecked.get_key_value(name) {
                return Some((key.as_str(), *taint));
            }
            rest = &tail[end.max(1)..];
        }
        None
    }

    /// Expand a word the way an assignment or argument would: a leading `~`
    /// reads the current HOME, then known variables are spliced in.
    fn resolve_word(&self, text: &str) -> Option<Vec<String>> {
        let home = self.values.get("HOME");
        match tilde_as_home(text) {
            Some(text) if home.is_some() && home != self.runtime_home.as_ref() => {
                self.expand_text(&text)
            }
            _ => self.expand_text(text),
        }
    }

    fn collect_loops(&mut self, segment: &[Token]) {
        for (index, token) in segment.iter().enumerate() {
            if token.text != "for" {
                continue;
            }
            let Some(name) = segment.get(index + 1).map(|t| t.text.as_str()) else {
                continue;
            };
            if !assign::is_identifier(name) {
                continue;
            }
            self.unchecked.remove(name);
            if segment.get(index + 2).map(|t| t.text.as_str()) != Some("in") {
                continue;
            }
            let words: Vec<&Token> = segment[index + 3..]
                .iter()
                .take_while(|t| !t.is_operator && t.text != "do")
                .collect();
            // `for w in $(ls)`, `for w in ~/wt/*`: the iteration set is decided
            // at runtime, so the variable stays unknown. A known variable that
            // splits into several words contributes each of them.
            let mut values = Vec::new();
            for word in &words {
                let Some(resolved) = (!word.literal_dollar)
                    .then(|| self.resolve_word(&word.text))
                    .flatten()
                else {
                    values.push(UNKNOWN.to_owned());
                    continue;
                };
                for value in resolved {
                    if word.unquoted_dollar {
                        values.extend(value.split_whitespace().map(str::to_owned));
                    } else {
                        values.push(value);
                    }
                }
            }
            if values.is_empty()
                || values.len() > MAX_VARIANTS
                || values
                    .iter()
                    .any(|value| value.contains(['$', '`', '*', '?', '[', '{']))
            {
                self.set(name, vec![UNKNOWN.into()]);
                continue;
            }
            values.dedup();
            self.set(name, values);
        }
    }

    fn set(&mut self, name: &str, values: Vec<String>) {
        let values = if self.pinned_all || self.pinned.contains(name) {
            vec![UNKNOWN.into()]
        } else {
            values
        };
        self.values.insert(name.to_string(), values);
    }

    /// Keep `names` unknown from here on, whatever assigns them.
    pub(crate) fn pin_unknown<'a>(&mut self, names: impl IntoIterator<Item = &'a str>) {
        for name in names {
            self.pinned.insert(name.to_owned());
            if name.parse::<u8>().is_ok() {
                self.forget_positional();
            } else {
                self.set(name, vec![UNKNOWN.into()]);
            }
        }
    }

    /// Inside a literal loop's body its variable is one of the loop words.
    pub(crate) fn bind_loop(&mut self, name: &str, words: &[String]) {
        if self.frozen {
            return;
        }
        self.pinned.remove(name);
        self.unchecked.remove(name);
        self.values.insert(name.to_owned(), words.to_vec());
    }

    /// Keep every variable unknown from here on.
    pub(crate) fn pin_all(&mut self) {
        self.pinned_all = true;
        self.invalidate();
        self.forget_positional();
    }

    /// The path template of `$(mktemp ...)`. The created path is that template
    /// with its trailing `X`s replaced, so it gets the template's verdict.
    fn mktemp(&self, value: &str) -> Option<String> {
        let body = value.strip_prefix("$(")?.strip_suffix(')')?;
        if body.contains([';', '\n', '`', '\\', '&', '|', '<', '>']) {
            return None;
        }
        let words = tokenize::tokenize(body);
        let (program, args) = words.split_first()?;
        if !matches!(program.text.as_str(), "mktemp" | "/usr/bin/mktemp")
            || !self.facts.path_program_known("mktemp")
            || args
                .iter()
                .any(|arg| arg.literal_dollar || arg.is_operator || arg.is_redirect_target)
        {
            return None;
        }
        let args = if args
            .first()
            .is_some_and(|arg| matches!(arg.text.as_str(), "-d" | "--directory"))
        {
            &args[1..]
        } else {
            args
        };
        let template = match args {
            [] => self.substitute("${TMPDIR:-/tmp}/tmp.XXXXXXXXXX")?,
            [flag, prefix] if flag.text == "-t" && !prefix.text.contains('/') => {
                let template = self.substitute(&format!("${{TMPDIR:-/tmp}}/{}", prefix.text))?;
                if template.ends_with("XXX") {
                    template
                } else {
                    format!("{template}.XXXXXXXX")
                }
            }
            [arg] if !arg.is_flag() => self.substitute(&arg.text)?,
            _ => return None,
        };
        if !template.ends_with("XXX") || template.contains(['$', '`', '*', '?', '[', '{']) {
            return None;
        }
        Some(template)
    }

    /// Replace every known `$NAME`/`${NAME}` in `text` with each possible value.
    /// Returns `None` when the shell word has too many combinations to trust.
    fn substitute(&self, text: &str) -> Option<String> {
        let mut expanded = self.expand_text(text)?;
        if expanded.len() != 1 {
            return None;
        }
        expanded.pop()
    }

    /// Every token variant this segment can produce once known variables are
    /// spliced in. A variable with several values (a loop variable, a branch
    /// union) takes one value per run, so it is bound once for the whole
    /// segment rather than independently in each word.
    pub(crate) fn expand_segment(&self, segment: &[Token]) -> Vec<Vec<Token>> {
        if self.frozen || self.values.is_empty() {
            return vec![segment.to_vec()];
        }
        let tilde = segment
            .iter()
            .any(|token| tilde_as_home(&token.text).is_some());
        let shared: Vec<(&String, &Vec<String>)> = self
            .values
            .iter()
            .filter(|(name, values)| {
                values.len() > 1
                    && ((tilde && name.as_str() == "HOME")
                        || segment.iter().any(|token| mentions(&token.text, name)))
            })
            .collect();
        let count = shared
            .iter()
            .try_fold(1usize, |count, (_, values)| count.checked_mul(values.len()));
        let Some(count) =
            count.filter(|count| !shared.is_empty() && *count <= MAX_SEGMENT_VARIANTS)
        else {
            return self.expand_words(segment);
        };
        let mut variants = Vec::new();
        for index in 0..count {
            let mut bound = self.clone();
            let mut rest = index;
            for (name, values) in &shared {
                bound.set(name, vec![values[rest % values.len()].clone()]);
                rest /= values.len();
            }
            variants.extend(bound.expand_words(segment));
            if variants.len() > MAX_SEGMENT_VARIANTS {
                return vec![segment.to_vec()];
            }
        }
        variants
    }

    fn expand_words(&self, segment: &[Token]) -> Vec<Vec<Token>> {
        let mut variants: Vec<Vec<Token>> = vec![Vec::with_capacity(segment.len())];
        for token in segment {
            // Too many combinations keep the word unresolved, so the path layer
            // escalates rather than guessing.
            let options = (!token.literal_dollar)
                .then(|| self.resolve_word(&token.text))
                .flatten()
                .unwrap_or_else(|| vec![token.text.clone()]);
            let mut next = Vec::new();
            for prefix in &variants {
                for option in &options {
                    let mut variant = prefix.clone();
                    variant.push(Token {
                        text: option.clone(),
                        ..token.clone()
                    });
                    next.push(variant);
                }
            }
            variants = next;
            if variants.len() > MAX_SEGMENT_VARIANTS {
                // Too many combinations to be worth enumerating; assess the raw
                // segment so unresolved variables stay guarded.
                return vec![segment.to_vec()];
            }
        }
        variants
    }

    fn expand_text(&self, text: &str) -> Option<Vec<String>> {
        if !text.contains('$') {
            return Some(vec![text.to_string()]);
        }
        let mut results = vec![String::new()];
        let mut rest = text;
        while let Some(dollar) = rest.find('$') {
            let head = &rest[..dollar];
            for result in &mut results {
                result.push_str(head);
            }
            let tail = &rest[dollar..];
            let expansion = self.expansion(tail);
            match expansion {
                Some((values, end)) => {
                    if results.len().saturating_mul(values.len()) > MAX_VARIANTS {
                        return None;
                    }
                    let mut next = Vec::with_capacity(results.len() * values.len());
                    for prefix in &results {
                        for value in &values {
                            next.push(format!("{prefix}{value}"));
                        }
                    }
                    results = next;
                    rest = &tail[end..];
                }
                None => {
                    // Unknown variable: copy the `$` and keep scanning, so
                    // `$KNOWN/$UNKNOWN` still resolves the known half.
                    for result in &mut results {
                        result.push('$');
                    }
                    rest = &tail[1..];
                }
            }
        }
        for result in &mut results {
            result.push_str(rest);
        }
        Some(results)
    }

    fn expansion(&self, tail: &str) -> Option<(Vec<String>, usize)> {
        // `date` is looked up on PATH, and a definition can take it over.
        let date = self
            .facts
            .path_program_known("date")
            .then(|| word_ops::date_substitution(tail))
            .flatten();
        if let Some(end) = tail.starts_with("$$").then_some(2).or(date) {
            return Some((vec![word_ops::RUNTIME_LEAF.to_owned()], end));
        }
        if let Some((name, end)) = parse_var(tail) {
            return Some((self.values.get(name)?.clone(), end));
        }
        let body = tail.strip_prefix("${")?;
        let mut depth = 0;
        let end = body.char_indices().find_map(|(index, ch)| match ch {
            '}' if depth == 0 => Some(index),
            '{' => {
                depth += 1;
                None
            }
            '}' => {
                depth -= 1;
                None
            }
            _ => None,
        })?;
        let inner = &body[..end];
        let used = end + 3;
        let name_end = inner.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))?;
        let (name, operator) = inner.split_at(name_end);
        if !assign::is_identifier(name) {
            return None;
        }
        let known = self
            .values
            .get(name)
            .filter(|values| values.iter().all(|value| !value.is_empty()));
        // `${NAME:?message}` aborts instead of expanding an empty value.
        if operator.starts_with(":?") || operator.starts_with('?') {
            return Some((known?.clone(), used));
        }
        if operator.starts_with(['#', '%', '/']) {
            let values = word_ops::apply_operator(self.values.get(name)?, operator)?;
            return Some((values, used));
        }
        let fallback = operator.strip_prefix(":-")?;
        match (known, self.values.get(name)) {
            (Some(values), _) => Some((values.clone(), used)),
            (None, Some(_)) => None,
            // Only the guard's own variables are known to be unset here.
            (None, None) if TRUSTED_VARS.contains(&name) && !fallback.contains(['$', '`', '{']) => {
                Some((vec![fallback.to_string()], used))
            }
            (None, None) => None,
        }
    }
}

/// A value set on only one side of a join keeps what that side assigned and
/// gains the marker for the side that left it to the environment.
fn one_branch(value: &mut Vec<String>) {
    if value.iter().any(|v| v.contains(['$', '`'])) || value.len() >= MAX_VARIANTS {
        *value = vec![ONE_BRANCH.into()];
    } else {
        value.push(ONE_BRANCH.into());
    }
}

/// Whether `text` reads the variable `name` as `$name` or `${name...}`.
fn mentions(text: &str, name: &str) -> bool {
    text.match_indices('$').any(|(index, _)| {
        let rest = &text[index + 1..];
        let rest = rest.strip_prefix('{').unwrap_or(rest);
        rest.strip_prefix(name).is_some_and(|after| {
            name.starts_with(|c: char| c.is_ascii_digit())
                || !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        })
    })
}

/// `~` and `~/...` read HOME. Rewriting them as `${HOME}` lets a rebound HOME
/// expand the way the shell will expand it.
fn tilde_as_home(text: &str) -> Option<String> {
    if text == "~" || text.starts_with("~/") {
        Some(format!("${{HOME}}{}", &text[1..]))
    } else {
        None
    }
}

fn trim_control(mut segment: &[Token]) -> &[Token] {
    while segment.first().is_some_and(|word| {
        super::SHELL_CONTROL_PREFIXES.contains(&word.text.as_str())
            || matches!(word.text.as_str(), "{" | "!")
    }) {
        segment = &segment[1..];
    }
    segment
}

/// Parse `$NAME` or `${NAME}` at the start of `text`, returning the name and the
/// number of bytes consumed.
fn parse_var(text: &str) -> Option<(&str, usize)> {
    let rest = text.strip_prefix('$')?;
    if let Some(body) = rest.strip_prefix('{') {
        let end = body.find('}')?;
        let name = &body[..end];
        let positional = !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit());
        return (assign::is_identifier(name) || positional).then_some((name, end + 3));
    }
    // `$1x` is the first positional parameter followed by `x`.
    if rest.starts_with(|c: char| c.is_ascii_digit()) {
        return Some((&rest[..1], 2));
    }
    let end = rest
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_'))
        .map(|(index, _)| index)
        .unwrap_or(rest.len());
    let name = &rest[..end];
    assign::is_identifier(name).then_some((name, end + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(command: &str) -> Vec<Vec<Token>> {
        crate::tokenize::split_segments(command)
    }

    #[test]
    fn assignment_values_are_spliced_as_words_not_as_paths() {
        let segments = tokens("for w in gro sar; do rm -rf ~/.jcode/wt/$w/target; done");
        let env = VarEnv::collect(&segments);
        let expanded = env.expand_segment(&segments[1]);
        let texts: Vec<String> = expanded
            .iter()
            .flat_map(|variant| variant.iter().map(|t| t.text.clone()))
            .collect();
        assert!(
            texts.iter().any(|t| t == "~/.jcode/wt/gro/target"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "~/.jcode/wt/sar/target"),
            "{texts:?}"
        );
    }

    #[test]
    fn unknown_values_stay_unresolved() {
        for command in [
            "for w in $(ls); do rm -rf $w; done",
            "X=$UNKNOWN; rm -rf $X",
            "for w in ~/wt/*; do rm -rf $w; done",
        ] {
            let segments = tokens(command);
            let env = VarEnv::collect(&segments);
            let unresolved = segments.iter().any(|segment| {
                env.expand_segment(segment)
                    .iter()
                    .flatten()
                    .any(|token| token.text.contains('$'))
            });
            assert!(unresolved, "{command}");
        }
    }

    #[test]
    fn a_rebound_home_expands_to_its_new_value() {
        let segments = tokens("HOME=/etc; rm -rf ~/cache $HOME/x");
        let env = VarEnv::collect(&segments);
        let texts: Vec<String> = env
            .expand_segment(&segments[1])
            .into_iter()
            .flatten()
            .map(|token| token.text)
            .collect();
        assert_eq!(texts, ["rm", "-rf", "/etc/cache", "/etc/x"]);
    }

    #[test]
    fn a_prefix_assignment_does_not_rebind_the_shell() {
        let segments = tokens("HOME=/etc true; rm -rf ~/cache");
        let env = VarEnv::collect(&segments);
        assert!(!env.values.contains_key("HOME"));
    }
}
