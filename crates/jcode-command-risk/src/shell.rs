use std::path::PathBuf;

use crate::lookup::{self, Trust};

use super::{
    RiskContext, RiskFinding, RiskLevel, SHELL_CONTROL_PREFIXES, Token, assess_segment, assign,
    command_words, functions, paths, push_finding, tokenize, vars,
};

mod calls;
mod plan;

const MAX_DIRECTORIES: usize = 16;

type Directories = Vec<Option<PathBuf>>;

#[derive(Clone)]
struct State {
    env: vars::VarEnv,
    directories: Directories,
    /// Whether this walk is inside a function body, where `local` works.
    in_function: bool,
    /// The walk covers the whole command, so its plan sees every function
    /// and assignment a literal loop body could meet.
    whole_command: bool,
    /// The whole command is in the closed grammar, so the walk may use the
    /// same-command values, substitutions and directory changes it models.
    /// Outside it, only a literal target counts.
    simple: bool,
}

impl State {
    fn join(&mut self, other: Self) {
        self.env.join(other.env);
        add_directories(&mut self.directories, other.directories);
        self.env.set_pwd(&self.directories);
    }
}

pub(super) fn collect_findings(command: &str, ctx: &RiskContext, findings: &mut Vec<RiskFinding>) {
    // The allow list decides whether the model may be used to clear a target. A
    // command outside it gets no same-command value, no substitution and no
    // assumed directory change.
    let simple = crate::grammar::in_closed_grammar(command);
    let state = State {
        env: vars::VarEnv::runtime(ctx),
        directories: vec![ctx.working_dir.clone()],
        in_function: false,
        whole_command: true,
        simple,
    };
    if simple {
        walk_source(
            command,
            ctx,
            findings,
            state,
            &mut functions::Scope::default(),
        );
        return;
    }
    // Conservative pass: no value may clear a target.
    let mut frozen = state.clone();
    frozen.env.freeze();
    frozen.directories = conservative_directories(command, ctx);
    walk_source(
        command,
        ctx,
        findings,
        frozen,
        &mut functions::Scope::default(),
    );
    // Detection pass: the model may only ever add a finding. It sees a
    // destructive word spelled through a variable that the conservative pass
    // cannot resolve, and every finding it adds raises the verdict.
    walk_source(
        command,
        ctx,
        findings,
        state,
        &mut functions::Scope::default(),
    );
}

/// Assess shell source as a shell starting in `state` would run it, and
/// return the state it leaves behind.
fn walk_source(
    source: &str,
    ctx: &RiskContext,
    findings: &mut Vec<RiskFinding>,
    state: State,
    scope: &mut functions::Scope,
) -> State {
    let segments = tokenize::segments_with_terminators(source);
    // `$(...)` bodies inside a word run with the variables around them, and
    // `walk` assesses them there. A body outside any word (a heredoc, a
    // backtick) is assessed here with a fresh shell.
    let mut outside = tokenize::embedded_substitutions(source);
    for (words, _) in &segments {
        for token in words
            .iter()
            .filter(|token| !token.literal_dollar && token.text.contains("$("))
        {
            for body in tokenize::embedded_substitutions(&token.text) {
                if let Some(index) = outside.iter().position(|known| *known == body) {
                    outside.swap_remove(index);
                }
            }
        }
    }
    let state = walk(&segments, ctx, findings, state, scope);
    // A backtick or heredoc body can call this command's functions, which
    // its own plan does not see.
    for body in outside {
        let mut fresh = State {
            env: vars::VarEnv::runtime(ctx),
            directories: vec![ctx.working_dir.clone()],
            in_function: false,
            whole_command: false,
            simple: state.simple,
        };
        if state.env.frozen() {
            fresh.env.freeze();
        }
        fresh.env.learn(&state.env.facts());
        walk_source(
            &body,
            ctx,
            findings,
            fresh,
            &mut functions::Scope::default(),
        );
    }
    state
}

/// The directories a command outside the closed grammar may run in: the
/// caller's own, and unknown as soon as the text mentions a directory change,
/// because an unmodelled word may not be the `cd` it spells.
fn conservative_directories(command: &str, ctx: &RiskContext) -> Directories {
    let mut directories = vec![ctx.working_dir.clone()];
    if tokenize::tokenize(command).iter().any(|token| {
        matches!(
            token.text.as_str(),
            "cd" | "pushd" | "popd" | "-C" | "--chdir" | "-D"
        )
    }) {
        directories.push(None);
    }
    directories
}

/// Assess `segments` as a shell starting in `state` would run them, and
/// return the state they leave behind.
fn walk(
    segments: &[(Vec<Token>, String)],
    ctx: &RiskContext,
    findings: &mut Vec<RiskFinding>,
    mut state: State,
    scope: &mut functions::Scope,
) -> State {
    let mut pending_name: Option<String> = None;
    let mut skip_until: Option<usize> = None;
    let mut frames = Vec::new();
    let mut compound = 0usize;
    let mut branch = None;
    let mut branch_depth = 0usize;
    let mut errexit = false;
    let mut links = Vec::new();
    let mut written = Vec::new();
    let mut skip_exit = false;
    let outer = state.env.facts();
    let plan = plan::Plan::new(segments, &outer);
    let facts = plan.facts();
    state.env.learn(&facts);
    let mut trust = Trust::Facts(&facts);
    // Code walked from here on (bodies, `eval`, substitutions) is part of a
    // larger command its own plan cannot see.
    let whole_command = std::mem::replace(&mut state.whole_command, false);
    let mut open_loops: Vec<(String, usize)> = Vec::new();
    if plan.unreadable() {
        state.env.untrust_variables();
    }
    if plan.variables_unknown() {
        // A nameref or an unreadable declaration writes any variable, but it
        // does not change what a command name runs.
        state.env.pin_all();
    }
    if plan.shell_startup() {
        push_finding(
            findings,
            RiskFinding {
                level: RiskLevel::Confirm,
                reason: "`BASH_ENV` or `ENV` is set in this command, so every child shell runs \
                         startup code that cannot be checked; unset it and run the shell \
                         directly instead"
                    .into(),
                target: Some("BASH_ENV".into()),
            },
        );
    }
    state.env.pin_unknown(plan.unknown_names());
    let mut modified_ifs = plan.assigns("IFS");
    // A function, trap or `eval` may turn errexit off before a `cd` fails.
    let errexit_trusted = plan.errexit_trusted();
    for (i, (segment, end)) in segments.iter().enumerate() {
        let end = end.as_str();
        if plan.path_changed_before(i) {
            state.env.note_path_change();
        }
        if skip_until.is_some_and(|last| i <= last) {
            continue;
        }
        // After its `done` a literal loop's variable is unknown again.
        while let Some(position) = open_loops.iter().position(|(_, done)| *done == i) {
            let (name, _) = open_loops.remove(position);
            state.env.pin_unknown([name.as_str()]);
        }
        // A `cd` inside a construct, body or trap moves the shell on some
        // passes only, so from there on the directory is unknown.
        if plan.directory_unknown_at(i) && state.directories != [None] {
            state.directories = vec![None];
            state.env.set_pwd(&state.directories);
        }
        if skip_exit && !segment.is_empty() {
            skip_exit = false;
            continue;
        }
        let words = command_words(segment);
        let texts: Vec<_> = words.iter().map(|token| token.text.as_str()).collect();
        let first = texts.first().copied();
        let defining_function = end == "("
            && segments
                .get(i + 1)
                .is_some_and(|(tokens, end)| tokens.is_empty() && end == ")");
        if defining_function && let Some(name) = texts.last() {
            pending_name = Some((*name).to_owned());
        }
        if first == Some("function")
            && let Some(name) = texts.get(1)
        {
            pending_name = Some((*name).to_owned());
        }
        if functions::program_word(&words) == Some("alias")
            && words.iter().any(|word| word.text.contains('='))
        {
            push_finding(
                findings,
                RiskFinding {
                    level: RiskLevel::Confirm,
                    reason: "`alias` can make any later command run something else; run the \
                             command directly instead"
                        .into(),
                    target: Some("alias".into()),
                },
            );
        }
        if pending_name.is_some()
            && segment.is_empty()
            && end == "("
            && let Some(last) = plan.body_end(i)
        {
            // `f() ( ... )`: a subshell body that runs when called.
            pending_name = None;
            walk_later(&segments[i..=last], i, &plan, &state, ctx, findings, scope);
            skip_until = Some(last);
            continue;
        }
        if pending_name.is_some()
            && !defining_function
            && !segment.is_empty()
            && !texts.contains(&"{")
        {
            // `f() ( ... )` has no brace body to record.
            pending_name = None;
        }
        // A body runs when the function is called, so it is assessed here,
        // once, with every value later code may change unknown.
        if texts.contains(&"{")
            && let Some(name) = pending_name.take()
        {
            let (body, last) = functions::extract_body(segments, i);
            walk_later(&body, i, &plan, &state, ctx, findings, scope);
            scope.define(&name, body);
            skip_until = Some(last);
            continue;
        }
        modified_ifs |= texts.iter().any(|arg| arg.starts_with("IFS="));
        // A word the gate gives a meaning to keeps it only while nothing in
        // the command defines it. When something does, this call may do
        // anything: the directory is unknown and its words establish nothing.
        let overridden = (!defining_function && first != Some("function"))
            .then(|| untrusted_word(&words, &trust))
            .flatten();
        let trusted = overridden.is_none();
        if let Some(name) = &overridden {
            push_finding(findings, lookup::redefined(name));
            if state.directories != [None] {
                state.directories = vec![None];
                state.env.set_pwd(&state.directories);
            }
        }
        if matches!(
            first,
            Some("if" | "for" | "while" | "until" | "case" | "select")
        ) {
            compound += 1;
        }
        if matches!(first, Some("fi" | "done" | "esac")) {
            compound = compound.saturating_sub(1);
        }
        let program = texts.iter().position(|word| {
            !SHELL_CONTROL_PREFIXES.contains(word)
                && !matches!(*word, "{" | "!" | "builtin" | "command")
        });
        if let Some(index) = program
            && texts[index] == "set"
            && trusted
        {
            let unconditional = index == 0
                && frames.is_empty()
                && compound == 0
                && branch.is_none()
                && matches!(end, ";" | "\n" | "");
            if let Some(enabled) = errexit_option(&texts[index + 1..], unconditional) {
                errexit = enabled && errexit_trusted;
            }
        }
        // `! cmd` inverts success: neither `&&`, `|| exit` nor errexit then
        // prove that `cmd` ran, so a negated `cd` leaves both directories.
        let negated = texts
            .iter()
            .take_while(|word| SHELL_CONTROL_PREFIXES.contains(word) || matches!(**word, "{" | "!"))
            .any(|word| *word == "!");
        let exit_on_failure = !negated
            && end == "||"
            && compound == 0
            && branch.is_none()
            && segments
                .iter()
                .skip(i + 1)
                .find(|(segment, end)| !segment.is_empty() || end != "\n")
                .is_some_and(|(next, end)| {
                    matches!(end.as_str(), ";" | "\n" | "") && is_exit(next, &trust)
                });
        let on_error_exit = errexit
            && !negated
            && frames.is_empty()
            && scope.is_empty()
            && branch.is_none()
            && matches!(end, ";" | "\n" | "");
        if matches!(end, "&&" | "||") && branch.is_none() && !exit_on_failure {
            branch = Some(state.clone());
            branch_depth = compound;
        }
        if let Some(finding) = super::unchecked_mktemp::finding(&words, &state.env) {
            push_finding(findings, finding);
        }
        let home = state.env.home();
        let cdpath = state.env.value("CDPATH").is_some();
        let mut changes = Vec::new();
        for expanded in state.env.expand_segment(segment) {
            for directory in &state.directories {
                let local = RiskContext {
                    working_dir: directory.clone(),
                    ..ctx.clone()
                };
                let mut local_findings = Vec::new();
                // `name()` writes a definition; its header word is not a call.
                if !defining_function {
                    assess_segment(&expanded, &local, &trust, state.simple, &mut local_findings);
                }
                inspect_paths(
                    segment,
                    &expanded,
                    &local,
                    &links,
                    modified_ifs,
                    &mut local_findings,
                );
                for finding in local_findings {
                    push_finding(findings, finding);
                }
                if !defining_function
                    && let Some(change) = directory_change(
                        &expanded,
                        &local,
                        home.as_deref(),
                        cdpath,
                        &trust,
                        state.simple,
                    )
                {
                    let change =
                        change.filter(|path| !links.iter().any(|link| path.starts_with(link)));
                    add_directories(&mut changes, [change]);
                }
                let expanded_words = command_words(&expanded);
                let mut program_words = expanded_words.as_ref();
                while assign::starts_with_assignment(program_words) {
                    program_words = &program_words[1..];
                }
                // A script the same command wrote is code no one has reviewed.
                // A script in a fresh clone is the repository's own code, like
                // any other script in a checkout, so cloning alone is not a
                // reason to refuse.
                if let [program, args @ ..] = program_words
                    && let Some(script) = executed_script(program, args)
                    && written.contains(&paths::expand(&script.text, &local))
                {
                    push_finding(findings, RiskFinding {
                        level: RiskLevel::Confirm,
                        reason: "this command runs a script written in the same call, which may modify files; inspect and run it separately instead".into(),
                        target: Some(script.text.clone()),
                    });
                }
                // Appending to a script writes it as much as truncating does.
                written.extend(
                    expanded
                        .iter()
                        .filter(|token| {
                            (token.is_truncating_redirect_target || token.appends)
                                && !super::is_safe_redirect_sink(&token.text)
                        })
                        .map(|target| paths::expand(&target.text, &local)),
                );
                if let [program, args @ ..] = program_words
                    && program.basename() == "ln"
                    && let Some(target) = args.last()
                {
                    links.push(paths::expand(&target.text, &local));
                }
            }
        }
        // `cd "$V"` with an unchecked `mktemp` V is `cd ""` on failure, which
        // stays in the current directory.
        let unchecked_cd = !changes.is_empty()
            && words
                .iter()
                .any(|word| state.env.unchecked_reference(&word.text).is_some());
        for token in segment
            .iter()
            .filter(|token| !token.literal_dollar && token.text.contains("$("))
        {
            for source in tokenize::embedded_substitutions(&token.text) {
                walk_source(&source, ctx, findings, state.clone(), scope);
            }
        }
        let succeeded = exit_on_failure || on_error_exit || (end == "&&" && !negated);
        // A pipeline element or background job runs in a subshell, so what it
        // changes does not reach the next command.
        let subshell = matches!(end, "&" | "|" | "|&")
            || segment.first().is_some_and(|token| token.receives_pipe);
        let program = (!defining_function)
            .then(|| functions::program_word(&words))
            .flatten()
            .map(str::to_owned);
        if trusted && program.as_deref() == Some("eval") {
            let after = calls::run_eval(segment, &state, ctx, findings, scope);
            if !subshell {
                state = after;
            }
            changes.clear();
        } else {
            if trusted {
                calls::exported_functions(&words, &state, ctx, findings, scope);
            }
            calls::stdin_scripts(
                segment,
                end == "(" && !defining_function,
                &state,
                ctx,
                findings,
                scope,
            );
            if trusted && program.as_deref() == Some("trap") {
                // The action runs later, so it may see any PATH change.
                let mut at_call = state.clone();
                if plan.path_changed_anywhere() {
                    at_call.env.note_path_change();
                }
                calls::record_trap(segment, &at_call, scope);
            }
            if trusted {
                state.env.absorb(
                    &words,
                    compound == 0 && !subshell && !matches!(end, "&" | "|" | "|&"),
                    succeeded,
                    state.in_function,
                );
            }
            if trusted && !defining_function && matches!(first, Some("." | "source")) {
                state.env.untrust_variables();
                // The file may define any word for the commands after it.
                trust = Trust::Nothing;
                errexit = false;
                modified_ifs = true;
                add_directories(&mut state.directories, [None]);
            }
        }
        // A function or `eval` may have assigned IFS.
        modified_ifs |= state.env.value("IFS").is_some();
        // A `cd` in a pipeline element or background job stays in its subshell.
        if subshell {
            changes.clear();
        }
        if !changes.is_empty() {
            if compound == 0 && !unchecked_cd && succeeded {
                state.directories = changes;
            } else {
                add_directories(&mut state.directories, changes);
            }
            state.env.set_pwd(&state.directories);
        }
        if exit_on_failure {
            skip_exit = true;
        }
        if end == "||"
            && !exit_on_failure
            && let Some(other) = branch.clone()
        {
            state.join(other);
        }
        // `a && for ...; do ...; done` keeps the list open until the loop ends.
        if !matches!(end, "&&" | "||")
            && !(segment.is_empty() && end == "\n")
            && compound <= branch_depth
            && let Some(other) = branch.take()
        {
            state.join(other);
        }
        match end {
            "(" => frames.push(state.clone()),
            ")" => {
                if let Some(previous) = frames.pop() {
                    state = previous;
                }
            }
            _ => {}
        }
        // A trap action may run after any command, with the state then.
        calls::run_traps(&state, ctx, findings, scope);
        if whole_command
            && state.simple
            && let Some((name, words, done)) = plan.literal_loop(i)
        {
            state.env.bind_loop(name, words);
            open_loops.push((name.clone(), *done));
        }
    }
    state
}

/// Assess code that runs later, a function body, once where it is written.
/// It runs with what the shell holds at the call, so every value later
/// straight-line code may change, `$1`.. and a later directory are unknown.
fn walk_later(
    body: &[(Vec<Token>, String)],
    at: usize,
    plan: &plan::Plan,
    state: &State,
    ctx: &RiskContext,
    findings: &mut Vec<RiskFinding>,
    scope: &mut functions::Scope,
) {
    let mut inside = state.clone();
    if plan.opaque_after(at) {
        inside.env.pin_all();
    }
    inside
        .env
        .pin_unknown(plan.assigned_after_any(at).chain(["1"]));
    if plan.moves_after(at) {
        inside.directories = vec![None];
        inside.env.set_pwd(&inside.directories);
    }
    // The body may run after any PATH assignment in the command.
    if plan.path_changed_anywhere() {
        inside.env.note_path_change();
    }
    inside.in_function = true;
    walk(body, ctx, findings, inside, scope);
}

/// The word this segment runs that a definition has taken over, if any.
/// `builtin` and `command` reach through a function, so their operand is
/// checked against the facts that defeat them too.
fn untrusted_word(words: &[Token], trust: &Trust) -> Option<String> {
    let mut at = 0;
    while words.get(at).is_some_and(|word| {
        SHELL_CONTROL_PREFIXES.contains(&word.text.as_str())
            || matches!(word.text.as_str(), "{" | "!")
            || assign::is_assignment_word(&word.text)
    }) {
        at += 1;
    }
    let word = words.get(at)?;
    if !trust.trusts(&word.text) {
        return Some(word.text.clone());
    }
    if !matches!(word.text.as_str(), "builtin" | "command") {
        return None;
    }
    at += 1;
    while words.get(at).is_some_and(Token::is_flag) {
        at += 1;
    }
    let next = words.get(at)?;
    (!trust.trusts_builtin(&next.text)).then(|| next.text.clone())
}

fn add_directories(dirs: &mut Directories, candidates: impl IntoIterator<Item = Option<PathBuf>>) {
    for dir in candidates {
        if !dirs.contains(&dir) {
            if dirs.len() < MAX_DIRECTORIES || dir.is_none() {
                dirs.push(dir);
            } else if !dirs.contains(&None) {
                dirs.push(None);
            }
        }
    }
}

/// The script an interpreter runs, unless it only checks syntax. Wrappers
/// such as `env -i PATH=... bun x.ts` still run the interpreter.
fn executed_script<'a>(program: &'a Token, args: &'a [Token]) -> Option<&'a Token> {
    let (program, args) = calls::unwrap_program(program, args)?;
    let name = program.basename();
    let shell = super::SHELL_COMMANDS.contains(&name.as_str());
    if !shell && !matches!(name.as_str(), "node" | "bun" | "python" | "python3") {
        return None;
    }
    if shell
        && args
            .iter()
            .any(|arg| matches!(arg.text.as_str(), "-n" | "--noexec"))
    {
        return None;
    }
    args.into_iter()
        .find(|arg| !arg.is_flag() && !arg.is_redirect_target)
}

fn is_exit(words: &[Token], trust: &Trust) -> bool {
    if !trust.trusts("exit") {
        return false;
    }
    match words {
        [word] => word.text == "exit",
        [word, status] => word.text == "exit" && status.text.parse::<u8>().is_ok(),
        _ => false,
    }
}

fn errexit_option(mut args: &[&str], can_enable: bool) -> Option<bool> {
    let mut effect = None;
    while let Some((&arg, rest)) = args.split_first() {
        if arg == "--" || !arg.starts_with(['-', '+']) {
            break;
        }
        args = rest;
        if let Some(flags) = arg
            .get(1..)
            .filter(|flags| flags.chars().all(|c| c.is_ascii_alphabetic()))
        {
            let enabled = arg.starts_with('-');
            if flags.contains('e') && (!enabled || can_enable) {
                effect = Some(enabled);
            }
            if flags.contains('o')
                && let Some((&option, rest)) = args.split_first()
            {
                args = rest;
                if option == "errexit" && (!enabled || can_enable) {
                    effect = Some(enabled);
                }
            }
        }
    }
    effect
}

fn inspect_paths(
    raw: &[Token],
    expanded: &[Token],
    ctx: &RiskContext,
    links: &[PathBuf],
    modified_ifs: bool,
    findings: &mut Vec<RiskFinding>,
) {
    let may_delete = expanded
        .iter()
        .any(|token| super::DESTRUCTIVE_COMMANDS.contains(&token.basename().as_str()));
    if let Some(index) = expanded
        .iter()
        .position(|token| super::SHELL_COMMANDS.contains(&token.basename().as_str()))
        && !expanded[index + 1..]
            .iter()
            .any(|token| matches!(token.text.as_str(), "-n" | "--noexec"))
        && let Some(script) = expanded[index + 1..]
            .iter()
            .find(|token| !token.is_flag() && !token.is_redirect_target)
        && script.text.contains('$')
        && !script.literal_dollar
    {
        push_finding(
            findings,
            RiskFinding {
                level: RiskLevel::Confirm,
                reason: format!(
                    "`{}` runs a script selected at runtime, which may modify files; use a literal script path instead",
                    expanded[index].text
                ),
                target: Some(script.text.clone()),
            },
        );
    }
    for (index, (raw, token)) in raw.iter().zip(expanded).enumerate() {
        if !(token.is_truncating_redirect_target || (may_delete && index > 0 && !token.is_flag())) {
            continue;
        }
        let path = paths::expand(&token.text, ctx);
        let through_link = links.iter().any(|link| path.starts_with(link));
        let may_split =
            raw.unquoted_dollar && (modified_ifs || token.text.contains([' ', '\t', '\n']));
        if through_link || may_split || (raw.literal_dollar && raw.text.contains('$')) {
            push_finding(
                findings,
                RiskFinding {
                    level: RiskLevel::Confirm,
                    reason: format!(
                        "`{}` cannot be proven to stay inside the temporary directory; name a literal target instead",
                        raw.text
                    ),
                    target: Some(raw.text.clone()),
                },
            );
        }
    }
}

fn directory_change(
    tokens: &[Token],
    ctx: &RiskContext,
    home: Option<&std::path::Path>,
    cdpath: bool,
    trust: &Trust,
    simple: bool,
) -> Option<Option<std::path::PathBuf>> {
    // Outside the closed grammar a word that looks like `cd` may not be the
    // builtin, so nothing here may move the directory. The caller already
    // treats its directory as unknown.
    if !simple {
        return None;
    }
    let mut words = tokens
        .iter()
        .filter(|token| !token.is_redirect_target)
        .peekable();
    let mut cdpath = cdpath;
    while words.peek().is_some_and(|token| {
        SHELL_CONTROL_PREFIXES.contains(&token.text.as_str())
            || matches!(token.text.as_str(), "{" | "!")
            || assign::starts_with_assignment(std::slice::from_ref(*token))
    }) {
        cdpath |= words
            .next()
            .is_some_and(|token| token.text.starts_with("CDPATH="));
    }
    let mut program = words.next()?;
    let mut trusted = trust.trusts(&program.text);
    loop {
        let name = program.text.as_str();
        // `time` runs the command in this shell, so `time cd` moves it.
        // `builtin` and `command` reach past a function to the builtin.
        let wrapper = match name {
            "builtin" | "command" => Some(true),
            "time" => Some(false),
            _ => None,
        };
        let Some(bypasses_functions) = wrapper else {
            if matches!(name, "cd" | "pushd" | "popd") && !trusted {
                return Some(None);
            }
            break;
        };
        if !trusted {
            return Some(None);
        }
        // Skip the wrapper's own options (`time -p`, `command -p`, `--`).
        let mut next = words.next()?;
        while next.is_flag() {
            next = words.next()?;
        }
        program = next;
        // The builtin reaches through a function, but not through a
        // disabled builtin or a forced PATH entry.
        trusted = if bypasses_functions {
            trust.trusts_builtin(&program.text)
        } else {
            trust.trusts(&program.text)
        };
    }
    match program.text.as_str() {
        "pushd" | "popd" => return Some(None),
        "cd" => {}
        _ => return None,
    }
    while words
        .peek()
        .is_some_and(|token| matches!(token.text.as_str(), "-L" | "-P" | "-Pe"))
    {
        words.next();
    }
    if words.peek().is_some_and(|token| token.text == "--") {
        words.next();
    }
    let Some(target) = words.next() else {
        return Some(home.map(std::path::Path::to_path_buf));
    };
    if target.literal_dollar
        || words.next().is_some()
        || target.text.is_empty()
        || target.text.starts_with('-')
        || target.text.contains(['$', '`', '*', '?', '[', '{'])
        || (target.text.starts_with('~')
            && (ctx.home_dir.is_none() || (target.text != "~" && !target.text.starts_with("~/"))))
    {
        return Some(None);
    }
    let path = paths::expand(&target.text, ctx);
    if paths::disposable_escape(&target.text, ctx) {
        return Some(None);
    }
    // With CDPATH set, `cd name` may enter a directory found on CDPATH; with
    // `cdable_vars`, it may enter the directory the variable `name` names.
    let explicit = target.text.starts_with(['/', '~'])
        || matches!(target.text.as_str(), "." | "..")
        || target.text.starts_with("./")
        || target.text.starts_with("../");
    if (cdpath || trust.cd_targets_unknown()) && !explicit {
        return Some(None);
    }
    Some(path.is_absolute().then_some(path))
}
