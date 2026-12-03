//! Commands that run other shell code in this shell: calls to functions the
//! command defined, `eval`, trap actions, and bodies handed to child shells.
//! Each runs with the state at the point it runs, not where it was written.

use super::{
    RiskContext, RiskFinding, RiskLevel, State, Token, add_directories, command_words, functions,
    push_finding, vars, walk, walk_source,
};

/// Walk a function body as its call runs it: in the caller's shell, with
/// `$1`..`$9` from this call. The returned state is the caller's after the
/// call, with locals and positional parameters restored.
pub(super) fn call_function(
    name: &str,
    segment: &[Token],
    caller: &State,
    ctx: &RiskContext,
    findings: &mut Vec<RiskFinding>,
    scope: &mut functions::Scope,
) -> State {
    let Some(body) = scope.body(name) else {
        return caller.clone();
    };
    if !scope.enter(name) {
        // Recursion: what the inner call does is not followed.
        return unknown(caller);
    }
    let mut inside = caller.clone();
    inside
        .env
        .bind_positional(&call_arguments(&caller.env, segment, name));
    let mut after = walk(&body, ctx, findings, inside, scope);
    scope.leave();
    after
        .env
        .return_to(&caller.env, &functions::local_names(&body));
    after
}

/// `state` after code the gate cannot follow has run in it.
pub(super) fn unknown(state: &State) -> State {
    let mut unknown = state.clone();
    unknown.env.invalidate();
    add_directories(&mut unknown.directories, [None]);
    unknown.env.set_pwd(&unknown.directories);
    unknown
}

/// The values each call variant passes in `$1`..`$9`. A word that splits at
/// runtime makes its position and every later one unknown.
fn call_arguments(env: &vars::VarEnv, segment: &[Token], name: &str) -> Vec<Vec<String>> {
    let mut columns: Vec<Vec<String>> = Vec::new();
    let mut calls = 0usize;
    for expanded in env.expand_segment(segment) {
        let words = command_words(&expanded);
        let Some(start) = words.iter().position(|word| word.text == name) else {
            continue;
        };
        let mut arguments: Vec<String> = Vec::new();
        for word in words[start + 1..].iter().take(9) {
            let splits = word.unquoted_dollar && word.text.contains([' ', '\t', '\n']);
            if splits || word.text.contains(['$', '`']) || word.literal_dollar {
                arguments.push(vars::UNKNOWN.to_owned());
                if splits {
                    arguments.resize(9, vars::UNKNOWN.to_owned());
                    break;
                }
            } else {
                arguments.push(word.text.clone());
            }
        }
        for index in 0..columns.len().max(arguments.len()) {
            if columns.len() <= index {
                columns.push(if calls > 0 {
                    vec![String::new()]
                } else {
                    Vec::new()
                });
            }
            let value = arguments.get(index).cloned().unwrap_or_default();
            if !columns[index].contains(&value) {
                columns[index].push(value);
            }
        }
        calls += 1;
    }
    columns
}

/// `eval` runs its arguments, joined, as shell source in this shell.
pub(super) fn run_eval(
    segment: &[Token],
    state: &State,
    ctx: &RiskContext,
    findings: &mut Vec<RiskFinding>,
    scope: &mut functions::Scope,
) -> State {
    let mut result: Option<State> = None;
    for expanded in state.env.expand_segment(segment) {
        let words = command_words(&expanded);
        let Some(start) = words.iter().position(|word| word.text == "eval") else {
            continue;
        };
        let source = words[start + 1..]
            .iter()
            .map(|word| word.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if source.contains(['$', '`']) {
            push_finding(
                findings,
                RiskFinding {
                    level: RiskLevel::Confirm,
                    reason: "`eval` runs text assembled at runtime, which cannot be checked; \
                             run the command directly instead"
                        .into(),
                    target: Some("eval".into()),
                },
            );
            return unknown(state);
        }
        let after = walk_source(&source, ctx, findings, state.clone(), scope);
        match &mut result {
            Some(joined) => joined.join(after),
            None => result = Some(after),
        }
    }
    result.unwrap_or_else(|| state.clone())
}

/// A program word computed at runtime may name any function defined so far.
/// Each such body is walked with unknown arguments. Returns whether any may
/// have run, which leaves the caller's state unknown.
pub(super) fn dynamic_calls(
    segment: &[Token],
    words: &[Token],
    state: &State,
    ctx: &RiskContext,
    findings: &mut Vec<RiskFinding>,
    scope: &mut functions::Scope,
) -> bool {
    let Some(raw) = functions::program_word(words) else {
        return false;
    };
    if scope.is_empty() || !raw.contains('$') {
        return false;
    }
    let mut candidates: Vec<String> = Vec::new();
    if matches!(raw, "$@" | "${@}" | "$*" | "${*}") {
        candidates.extend(state.env.value("1").into_iter().flatten().cloned());
    } else {
        for expanded in state.env.expand_segment(segment) {
            let words = command_words(&expanded);
            if let Some(program) = functions::program_word(&words) {
                candidates.push(program.to_owned());
            }
        }
    }
    if candidates.is_empty() {
        candidates.push(vars::UNKNOWN.to_owned());
    }
    let names = scope.names();
    let called: Vec<String> = if candidates.iter().any(|name| name.contains(['$', '`'])) {
        names
    } else {
        names
            .into_iter()
            .filter(|name| candidates.contains(name))
            .collect()
    };
    for name in &called {
        if let Some(body) = scope.body(name)
            && scope.enter(name)
        {
            let mut inside = state.clone();
            inside.env.bind_positional(&[]);
            walk(&body, ctx, findings, inside, scope);
            scope.leave();
        }
    }
    !called.is_empty()
}

/// `export -f NAME` hands the body to child shells, which may call it with
/// any state, so it is walked with nothing known.
pub(super) fn exported_functions(
    words: &[Token],
    state: &State,
    ctx: &RiskContext,
    findings: &mut Vec<RiskFinding>,
    scope: &mut functions::Scope,
) {
    let exports = matches!(
        functions::program_word(words),
        Some("export" | "declare" | "typeset" | "readonly")
    ) && words
        .iter()
        .any(|word| word.is_flag() && !word.text.starts_with("--") && word.text.contains('f'));
    if !exports {
        return;
    }
    for word in words.iter().filter(|word| !word.is_flag()) {
        if let Some(body) = scope.body(&word.text)
            && scope.enter(&word.text)
        {
            let mut inside = unknown(state);
            inside.directories = vec![None];
            inside.env.bind_positional(&[]);
            walk(&body, ctx, findings, inside, scope);
            scope.leave();
        }
    }
}

/// `trap ACTION SIGNAL...` keeps ACTION to run later. A double-quoted action
/// is expanded now, so both the text and its expansion are kept.
pub(super) fn record_trap(segment: &[Token], state: &State, scope: &mut functions::Scope) {
    let words = command_words(segment);
    let Some(start) = words.iter().position(|word| word.text == "trap") else {
        return;
    };
    let mut args = words[start + 1..].iter().filter(|word| word.text != "--");
    let (Some(action), Some(_signal)) = (args.next(), args.next()) else {
        return;
    };
    if action.is_flag() || action.text == "-" || action.text.is_empty() {
        return;
    }
    scope.traps.push((action.text.clone(), state.env.clone()));
    if !action.literal_dollar {
        for expanded in state
            .env
            .expand_segment(std::slice::from_ref(action))
            .into_iter()
            .flatten()
        {
            if expanded.text != action.text {
                scope.traps.push((expanded.text, state.env.clone()));
            }
        }
    }
}

/// The program a command runs after wrappers (`env -i`, `sudo`, `timeout 5`)
/// and assignment prefixes, and the words after it.
pub(super) fn unwrap_program<'a>(
    program: &'a Token,
    args: &'a [Token],
) -> Option<(&'a Token, Vec<&'a Token>)> {
    let mut words = std::iter::once(program).chain(args).peekable();
    let mut wrapper: Option<String> = None;
    let program = loop {
        let word = words.next()?;
        let name = word.basename();
        if super::super::WRAPPER_COMMANDS.contains(&name.as_str()) {
            wrapper = Some(name);
        } else if word.is_flag() {
            if wrapper
                .as_deref()
                .is_some_and(|wrapper| super::super::wrapper_flag_takes_value(wrapper, &word.text))
            {
                words.next();
            }
        } else if !(vars::is_assignment_word(&word.text)
            || (wrapper.is_some() && word.text.bytes().all(|b| b.is_ascii_digit() || b == b'.')))
        {
            break word;
        }
    };
    Some((program, words.collect()))
}

/// A trap action may run after any command, with the state at that point.
pub(super) fn run_traps(
    state: &State,
    ctx: &RiskContext,
    findings: &mut Vec<RiskFinding>,
    scope: &mut functions::Scope,
) {
    if scope.in_trap || scope.traps.is_empty() {
        return;
    }
    scope.in_trap = true;
    for (action, set_with) in scope.traps.clone() {
        let mut now = state.clone();
        now.env.settle_branches(&set_with);
        walk_source(&action, ctx, findings, now, scope);
    }
    scope.in_trap = false;
}
