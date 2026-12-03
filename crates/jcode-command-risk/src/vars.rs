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

use std::collections::BTreeMap;

use super::{RiskContext, RiskFinding, RiskLevel, Token, WRAPPER_COMMANDS, paths, tokenize};

/// Variables whose value the guard supplies itself. Reassigning one is handled
/// by a separate finding, and never by resolution, so `HOME=/etc` cannot make
/// `$HOME` expand to `/etc` in the trusted path layer.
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
const UNKNOWN: &str = "$__jcode_unresolved_path";

/// Values assigned on this command line, in source order.
#[derive(Debug, Default, Clone)]
pub(crate) struct VarEnv {
    values: BTreeMap<String, Vec<String>>,
    lookup_changed: bool,
}

impl VarEnv {
    pub(crate) fn join(&mut self, other: Self) {
        self.lookup_changed |= other.lookup_changed;
        for (name, value) in &mut self.values {
            if other.values.get(name) != Some(value) {
                *value = vec![UNKNOWN.into()];
            }
        }
        for name in other.values.into_keys() {
            self.values
                .entry(name)
                .or_insert_with(|| vec![UNKNOWN.into()]);
        }
    }

    pub(crate) fn invalidate(&mut self) {
        for value in self.values.values_mut() {
            *value = vec![UNKNOWN.into()];
        }
        for name in TRUSTED_VARS {
            self.set(name, vec![UNKNOWN.into()]);
        }
        self.lookup_changed = true;
    }

    pub(crate) fn runtime(ctx: &RiskContext) -> Self {
        let mut env = Self::default();
        for (name, value) in [
            ("HOME", &ctx.home_dir),
            ("TMPDIR", &ctx.temp_dir),
            ("JCODE_SCRATCH_DIR", &ctx.scratch_dir),
        ] {
            if let Some(value) = value.as_deref().and_then(|p| p.to_str()) {
                env.set(name, vec![value.to_owned()]);
            }
        }
        env
    }

    /// Read every same-command assignment and `for NAME in ...` list. Only the
    /// tests need the whole-line view; the assessor folds segments in order.
    #[cfg(test)]
    pub(crate) fn collect(segments: &[Vec<Token>]) -> Self {
        let mut env = Self::default();
        for segment in segments {
            env.collect_loops(segment);
            env.absorb(segment, &RiskContext::default(), true, false);
        }
        env
    }

    /// Fold one segment's assignments into the environment. Callers that assess
    /// segments in source order should do this just before expanding the
    /// segment, so a variable used *before* it is assigned stays unresolved.
    pub(crate) fn absorb(
        &mut self,
        segment: &[Token],
        ctx: &RiskContext,
        definite: bool,
        abort_on_failure: bool,
    ) {
        let segment = trim_control(segment);
        let first = segment.first().map(|word| word.text.as_str());
        self.lookup_changed |= matches!(first, Some("hash" | "alias" | "enable"))
            || segment.iter().any(|word| word.text.starts_with("PATH="));
        if definite || first == Some("for") {
            self.collect_loops(segment);
        }
        if matches!(
            first,
            Some("unset" | "read" | "readarray" | "mapfile" | "getopts" | "printf" | "let")
        ) {
            for word in segment.iter().skip(1) {
                if self.values.contains_key(&word.text) {
                    self.set(&word.text, vec![UNKNOWN.into()]);
                }
            }
        }
        let export = first.is_some_and(|first| ASSIGNMENT_PREFIXES.contains(&first));
        let standalone = segment.iter().all(|word| is_assignment_word(&word.text));
        if !export && !standalone {
            return;
        }
        for word in segment.iter().skip(usize::from(export)) {
            let Some((name, value)) = split_assignment(&word.text) else {
                continue;
            };
            let values = if definite && !word.literal_dollar {
                if value.starts_with("$(") {
                    self.assignment_value(
                        value,
                        ctx,
                        abort_on_failure && standalone && segment.len() == 1,
                    )
                    .map(|value| vec![value])
                } else {
                    self.expand_text(value).filter(|values| {
                        values
                            .iter()
                            .all(|value| !value.contains(['$', '`', '*', '?', '[', '{']))
                    })
                }
            } else {
                None
            };
            if TRUSTED_VARS.contains(&name)
                && !values.as_ref().is_some_and(|values| {
                    values
                        .iter()
                        .all(|value| paths::is_proven_disposable_word(value, ctx))
                })
            {
                continue;
            }
            self.set(name, values.unwrap_or_else(|| vec![UNKNOWN.into()]));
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
            if !is_identifier(name) || TRUSTED_VARS.contains(&name) {
                continue;
            }
            if segment.get(index + 2).map(|t| t.text.as_str()) != Some("in") {
                continue;
            }
            let values: Vec<&str> = segment[index + 3..]
                .iter()
                .take_while(|t| !t.is_operator && t.text != "do")
                .map(|t| t.text.as_str())
                .collect();
            // `for w in $(ls)`, `for w in ~/wt/*`: the iteration set is decided
            // at runtime, so the variable stays unknown.
            if values.is_empty()
                || values.len() > MAX_VARIANTS
                || values
                    .iter()
                    .any(|value| value.contains(['$', '`', '*', '?', '[', '{']))
            {
                self.set(name, vec![UNKNOWN.into()]);
                continue;
            }
            let values = values.iter().map(|value| value.to_string()).collect();
            self.set(name, values);
        }
    }

    fn set(&mut self, name: &str, values: Vec<String>) {
        self.values.insert(name.to_string(), values);
    }

    fn assignment_value(
        &self,
        value: &str,
        ctx: &RiskContext,
        abort_on_failure: bool,
    ) -> Option<String> {
        if value.starts_with("$(") {
            return abort_on_failure.then(|| self.mktemp(value, ctx))?;
        }
        let expanded = self.substitute(value)?;
        if expanded.contains(['$', '`', '*', '?', '[', '{']) {
            return None;
        }
        Some(expanded)
    }

    fn mktemp(&self, value: &str, ctx: &RiskContext) -> Option<String> {
        let body = value.strip_prefix("$(")?.strip_suffix(')')?;
        if body.contains([';', '\n', '`', '\\', '&', '|', '<', '>']) {
            return None;
        }
        let words = tokenize::tokenize(body);
        let (program, args) = words.split_first()?;
        if !matches!(program.text.as_str(), "mktemp" | "/usr/bin/mktemp")
            || (program.text == "mktemp" && self.lookup_changed)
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
            [arg] if !arg.is_flag() => self.substitute(&arg.text)?,
            _ => return None,
        };
        if !template.ends_with("XXX") || !paths::is_proven_disposable_word(&template, ctx) {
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
    /// spliced in.
    pub(crate) fn expand_segment(&self, segment: &[Token]) -> Vec<Vec<Token>> {
        if self.values.is_empty() {
            return vec![segment.to_vec()];
        }
        let mut variants: Vec<Vec<Token>> = vec![Vec::with_capacity(segment.len())];
        for token in segment {
            // Too many combinations keep the word unresolved, so the path layer
            // escalates rather than guessing.
            let options = (!token.literal_dollar)
                .then(|| self.expand_text(&token.text))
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
        if let Some((name, end)) = parse_var(tail) {
            return Some((self.values.get(name)?.clone(), end));
        }
        let body = tail.strip_prefix("${")?;
        let (name, rest) = body.split_once(":-")?;
        if !is_identifier(name) || !TRUSTED_VARS.contains(&name) {
            return None;
        }
        let mut depth = 0;
        let end = rest.char_indices().find_map(|(index, ch)| match ch {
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
        let fallback = &rest[..end];
        let used = name.len() + end + 5;
        match self.values.get(name) {
            Some(values) if values.iter().all(|value| !value.is_empty()) => {
                Some((values.clone(), used))
            }
            Some(_) => None,
            None if !fallback.contains(['$', '`', '{']) => Some((vec![fallback.to_string()], used)),
            None => None,
        }
    }
}

/// Findings for assignments of the variables the guard trusts. Kept position
/// aware: `grep 'JCODE_HOME='` and `dd if=/dev/zero` mention a path variable but
/// assign nothing, and `ps eww -p $pid | grep HOME=` is read-only.
#[cfg(test)]
pub(crate) fn reassignment_findings(segment: &[Token]) -> Vec<RiskFinding> {
    VarEnv::default().check_reassignments(segment, &RiskContext::default(), &[])
}

impl VarEnv {
    pub(crate) fn check_reassignments(
        &self,
        segment: &[Token],
        ctx: &RiskContext,
        links: &[std::path::PathBuf],
    ) -> Vec<RiskFinding> {
        let mut findings = Vec::new();
        let segment = trim_control(segment);
        if let [word, name, ..] = segment
            && word.text == "for"
            && TRUSTED_VARS.contains(&name.text.as_str())
        {
            findings.push(RiskFinding {
            level: RiskLevel::Confirm,
            reason: format!("the loop reassigns `{}`, the value this guard uses to expand paths; use a separate loop variable instead", name.text),
            target: Some(name.text.clone()),
        });
        }
        for (index, token) in segment.iter().enumerate() {
            if !assignment_position(segment, index) {
                continue;
            }
            let Some((name, value)) = split_assignment(&token.text) else {
                continue;
            };
            if !TRUSTED_VARS.contains(&name) {
                continue;
            }
            if !token.literal_dollar
                && self
                    .assignment_value(value, ctx, false)
                    .is_some_and(|value| {
                        paths::is_proven_disposable_word(&value, ctx)
                            && !links
                                .iter()
                                .any(|link| paths::expand(&value, ctx).starts_with(link))
                    })
            {
                continue;
            }
            findings.push(RiskFinding {
                level: RiskLevel::Confirm,
                reason: format!(
                    "`{}` reassigns `{name}`, the value this guard uses to expand paths, so the \
                 trusted expansion no longer describes the shell that will run; pass the path \
                 literally instead or delete a narrower target",
                    token.text
                ),
                target: Some(token.text.clone()),
            });
        }
        findings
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

/// An assignment word only counts at the start of a command, optionally behind
/// `export` or a wrapper such as `env`/`sudo`. That is what separates
/// `HOME=/etc cmd` from `grep 'HOME='` and `dd of=/dev/sda`.
fn assignment_position(segment: &[Token], index: usize) -> bool {
    let mut wrapper = None;
    let mut skip = false;
    for token in &segment[..index] {
        if std::mem::take(&mut skip) {
            continue;
        }
        let name = token.basename();
        if WRAPPER_COMMANDS.contains(&name.as_str()) {
            wrapper = Some(name);
        } else if token.is_flag() {
            skip = wrapper
                .as_ref()
                .is_some_and(|command| super::wrapper_flag_takes_value(command, &token.text));
        } else if !is_assignment_word(&token.text) && !ASSIGNMENT_PREFIXES.contains(&name.as_str())
        {
            return false;
        }
    }
    !skip
}

fn is_assignment_word(text: &str) -> bool {
    split_assignment(text).is_some()
}

/// Exposed so the assessor can skip `X=1 rm -rf ...` prefixes and see `rm`.
pub(crate) fn starts_with_assignment(tokens: &[Token]) -> bool {
    tokens
        .first()
        .is_some_and(|token| is_assignment_word(&token.text))
}

fn split_assignment(text: &str) -> Option<(&str, &str)> {
    let (name, value) = text.split_once('=')?;
    // `--opt=value` and `dd of=...` are options/operands, not assignments.
    if !is_identifier(name) {
        return None;
    }
    Some((name, value))
}

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Parse `$NAME` or `${NAME}` at the start of `text`, returning the name and the
/// number of bytes consumed.
fn parse_var(text: &str) -> Option<(&str, usize)> {
    let rest = text.strip_prefix('$')?;
    if let Some(body) = rest.strip_prefix('{') {
        let end = body.find('}')?;
        let name = &body[..end];
        return is_identifier(name).then_some((name, end + 3));
    }
    let end = rest
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_'))
        .map(|(index, _)| index)
        .unwrap_or(rest.len());
    let name = &rest[..end];
    is_identifier(name).then_some((name, end + 1))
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
    fn trusted_variables_are_never_resolved_from_an_assignment() {
        let segments = tokens("HOME=/etc; rm -rf $HOME/cache");
        let env = VarEnv::collect(&segments);
        assert!(!env.values.contains_key("HOME"));
        assert!(!reassignment_findings(&segments[0]).is_empty());
    }
}
