use std::collections::BTreeMap;
use std::path::PathBuf;

use super::{
    RiskContext, RiskFinding, RiskLevel, SHELL_CONTROL_PREFIXES, Token, assess_segment,
    command_words, functions, paths, push_finding, tokenize, vars,
};

const MAX_DIRECTORIES: usize = 16;

type Directories = Vec<Option<PathBuf>>;

#[derive(Clone)]
struct State {
    env: vars::VarEnv,
    directories: Directories,
}

impl State {
    fn join(&mut self, other: Self) {
        self.env.join(other.env);
        add_directories(&mut self.directories, other.directories);
        self.env.set_pwd(&self.directories);
    }
}

pub(super) fn collect_findings(command: &str, ctx: &RiskContext, findings: &mut Vec<RiskFinding>) {
    let state = State {
        env: vars::VarEnv::runtime(ctx),
        directories: vec![ctx.working_dir.clone()],
    };
    walk(command, ctx, findings, state);
}

/// Assess `command` as a shell starting in `state` would run it.
fn walk(command: &str, ctx: &RiskContext, findings: &mut Vec<RiskFinding>, mut state: State) {
    let segments = tokenize::segments_with_terminators(command);
    // `$(...)` bodies run with the variables of the word they sit in. Any body
    // not found in a word (a heredoc, a backtick) is assessed at the end.
    let mut substitutions = tokenize::embedded_substitutions(command);
    let defined = functions::definitions(&segments);
    let call_arguments = functions::call_arguments(&segments, &defined);
    let mut effects: BTreeMap<String, functions::Effects> = BTreeMap::new();
    let mut body: Option<(String, State, bool, bool)> = None;
    let mut pending_name: Option<String> = None;
    let mut frames = Vec::new();
    let mut compound = 0usize;
    let mut branch = None;
    let mut branch_depth = 0usize;
    let mut errexit = false;
    let mut links = Vec::new();
    let mut written = Vec::new();
    let mut skip_exit = false;
    let mut modified_ifs = false;
    let mut functions = Vec::new();
    let mut loops = Vec::new();
    let mut function_depth = 0usize;
    for (i, (segment, end)) in segments.iter().enumerate() {
        let end = end.as_str();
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
            functions.push((*name).to_owned());
            pending_name = Some((*name).to_owned());
            state.env.shadow(name);
        }
        if first == Some("function")
            && let Some(name) = texts.get(1)
        {
            functions.push((*name).to_owned());
            pending_name = Some((*name).to_owned());
            state.env.shadow(name);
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
            && !defining_function
            && !segment.is_empty()
            && !texts.contains(&"{")
        {
            // `f() ( ... )` has no brace body to bind.
            pending_name = None;
        }
        // A body runs only when called. Walk it once here with `$1`..`$9`
        // bound to the calls' arguments, then restore the caller's state.
        if texts.contains(&"{")
            && let Some(name) = pending_name.take()
        {
            if function_depth == 0 {
                let mut inside = state.clone();
                inside
                    .env
                    .bind_positional(call_arguments.get(&name).map_or(&[][..], Vec::as_slice));
                body = Some((
                    name,
                    std::mem::replace(&mut state, inside),
                    modified_ifs,
                    errexit,
                ));
            }
            function_depth += 1;
        } else if function_depth > 0 && first == Some("{") {
            function_depth += 1;
        }
        let closes_body = function_depth > 0 && first == Some("}");
        if closes_body {
            function_depth -= 1;
        }
        modified_ifs |= texts.iter().any(|arg| arg.starts_with("IFS="));
        if matches!(
            first,
            Some("if" | "for" | "while" | "until" | "case" | "select")
        ) {
            compound += 1;
            if first == Some("for") {
                loops.push((compound, state.env.clone()));
            }
        }
        if matches!(first, Some("fi" | "done" | "esac")) {
            if first == Some("done")
                && loops.last().is_some_and(|(depth, _)| *depth == compound)
                && let Some((_, before)) = loops.pop()
            {
                state.env.join(before);
            }
            compound = compound.saturating_sub(1);
        }
        let program = texts.iter().position(|word| {
            !SHELL_CONTROL_PREFIXES.contains(word)
                && !matches!(*word, "{" | "!" | "builtin" | "command")
        });
        if let Some(index) = program
            && texts[index] == "set"
        {
            let unconditional = index == 0
                && frames.is_empty()
                && compound == 0
                && branch.is_none()
                && matches!(end, ";" | "\n" | "");
            if let Some(enabled) = errexit_option(&texts[index + 1..], unconditional) {
                errexit = enabled;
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
                    matches!(end.as_str(), ";" | "\n" | "") && is_exit(next)
                });
        let on_error_exit = errexit
            && !negated
            && frames.is_empty()
            && functions.is_empty()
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
        let mut changes = Vec::new();
        for expanded in state.env.expand_segment(segment) {
            for directory in &state.directories {
                let local = RiskContext {
                    working_dir: directory.clone(),
                    ..ctx.clone()
                };
                let mut local_findings = Vec::new();
                assess_segment(&expanded, &local, &mut local_findings);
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
                if let Some(change) = directory_change(&expanded, &local, home.as_deref()) {
                    let change =
                        change.filter(|path| !links.iter().any(|link| path.starts_with(link)));
                    add_directories(&mut changes, [change]);
                }
                let expanded_words = command_words(&expanded);
                let mut program_words = expanded_words.as_ref();
                while vars::starts_with_assignment(program_words) {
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
                if let Some(index) = substitutions.iter().position(|known| *known == source) {
                    substitutions.swap_remove(index);
                    walk(&source, ctx, findings, state.clone());
                }
            }
        }
        let succeeded = exit_on_failure || on_error_exit || (end == "&&" && !negated);
        state.env.absorb(
            &words,
            (compound == 0 || loops.last().is_some_and(|(depth, _)| *depth == compound))
                && !matches!(end, "&" | "|" | "|&"),
            succeeded,
        );
        let called = functions::program_word(&words)
            .filter(|program| !defining_function && functions.iter().any(|name| name == program));
        if let Some(effect) = called
            .and_then(|name| effects.get(name))
            .filter(|effect| !effect.changes_lookup)
        {
            state.env.forget(&effect.assigned);
            errexit = false;
            modified_ifs |= effect.changes_ifs;
            if effect.changes_directory {
                add_directories(&mut state.directories, [None]);
                state.env.set_pwd(&state.directories);
            }
        } else if called.is_some()
            || (!defining_function && matches!(first, Some("." | "source" | "eval")))
        {
            state.env.invalidate();
            errexit = false;
            modified_ifs = true;
            add_directories(&mut state.directories, [None]);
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
        if closes_body
            && function_depth == 0
            && let Some((name, caller, caller_ifs, caller_errexit)) = body.take()
        {
            let effect = functions::Effects {
                assigned: state.env.changed_since(&caller.env),
                changes_directory: state.directories != caller.directories,
                changes_ifs: modified_ifs && !caller_ifs,
                changes_lookup: state.env.lookup_changed() && !caller.env.lookup_changed(),
            };
            effects.insert(name, effect);
            state = caller;
            modified_ifs = caller_ifs;
            errexit = caller_errexit;
        }
    }

    for source in substitutions {
        collect_findings(&source, ctx, findings);
    }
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
    let mut words = std::iter::once(program).chain(args).peekable();
    let mut wrapper: Option<String> = None;
    let program = loop {
        let word = words.next()?;
        let name = word.basename();
        if super::WRAPPER_COMMANDS.contains(&name.as_str()) {
            wrapper = Some(name);
        } else if word.is_flag() {
            if wrapper
                .as_deref()
                .is_some_and(|wrapper| super::wrapper_flag_takes_value(wrapper, &word.text))
            {
                words.next();
            }
        } else if !(vars::is_assignment_word(&word.text)
            || (wrapper.is_some() && word.text.bytes().all(|b| b.is_ascii_digit() || b == b'.')))
        {
            break word;
        }
    };
    let args: Vec<&Token> = words.collect();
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

fn is_exit(words: &[Token]) -> bool {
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
) -> Option<Option<std::path::PathBuf>> {
    let mut words = tokens
        .iter()
        .filter(|token| !token.is_redirect_target)
        .peekable();
    while words.peek().is_some_and(|token| {
        SHELL_CONTROL_PREFIXES.contains(&token.text.as_str())
            || matches!(token.text.as_str(), "{" | "!")
            || vars::starts_with_assignment(std::slice::from_ref(*token))
    }) {
        words.next();
    }
    let mut program = words.next()?;
    while matches!(program.text.as_str(), "builtin" | "command") {
        program = words.next()?;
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
    Some(path.is_absolute().then_some(path))
}
