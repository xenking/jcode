use std::path::PathBuf;

use super::{
    RiskContext, RiskFinding, RiskLevel, SHELL_CONTROL_PREFIXES, Token, assess_segment,
    command_words, paths, push_finding, tokenize, vars,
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
    }
}

pub(super) fn collect_findings(command: &str, ctx: &RiskContext, findings: &mut Vec<RiskFinding>) {
    let segments = tokenize::segments_with_terminators(command);
    let isolation_requested = segments
        .iter()
        .flat_map(|(words, _)| words)
        .any(|word| !word.is_redirect_target && word.text.starts_with("HOME="));
    let mut state = State {
        env: vars::VarEnv::runtime(ctx),
        directories: vec![ctx.working_dir.clone()],
    };
    let mut frames = Vec::new();
    let mut compound = 0usize;
    let mut branch = None;
    let mut errexit = false;
    let mut links = Vec::new();
    let mut written = Vec::new();
    let mut skip_exit = false;
    let mut modified_ifs = false;
    let mut functions = Vec::new();
    let mut loops = Vec::new();
    let mut cloned_checkout = false;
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
        let exit_on_failure = end == "||"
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
            && frames.is_empty()
            && functions.is_empty()
            && branch.is_none()
            && matches!(end, ";" | "\n" | "");
        if matches!(end, "&&" | "||") && branch.is_none() && !exit_on_failure {
            branch = Some(state.clone());
        }
        let local = local_context(ctx, &state.directories);
        for finding in state.env.check_reassignments(&words, &local, &links) {
            push_finding(findings, finding);
        }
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
                let group_output = !frames.is_empty()
                    || i.checked_sub(1)
                        .is_some_and(|previous| segments[previous].1 == ")");
                if isolation_requested || group_output {
                    for target in expanded.iter().filter(|target| {
                        target.is_truncating_redirect_target
                            && !super::is_safe_redirect_sink(&target.text)
                            && !paths::is_proven_disposable_word(&target.text, &local)
                    }) {
                        local_findings.push(RiskFinding {
                            level: RiskLevel::Confirm,
                            reason: format!("`{}` is a write outside a proven temporary directory; place the output in scratch instead", target.text),
                            target: Some(target.text.clone()),
                        });
                    }
                }
                for finding in local_findings {
                    push_finding(findings, finding);
                }
                if let Some(change) = directory_change(&expanded, &local) {
                    let change =
                        change.filter(|path| !links.iter().any(|link| path.starts_with(link)));
                    if directory_change(segment, &local) == Some(None)
                        && change.as_ref().is_some_and(|path| {
                            !paths::is_proven_disposable_word(&path.to_string_lossy(), &local)
                        })
                    {
                        add_directories(&mut changes, [None]);
                    }
                    add_directories(&mut changes, [change]);
                }
                let expanded_words = command_words(&expanded);
                let mut program_words = expanded_words.as_ref();
                while vars::starts_with_assignment(program_words) {
                    program_words = &program_words[1..];
                }
                if let [program, args @ ..] = program_words
                    && (super::SHELL_COMMANDS.contains(&program.basename().as_str())
                        || matches!(
                            program.basename().as_str(),
                            "node" | "bun" | "python" | "python3"
                        ))
                    && let Some(script) = args.iter().find(|arg| !arg.is_flag())
                    && (written.contains(&paths::expand(&script.text, &local))
                        || (cloned_checkout
                            && super::SHELL_COMMANDS.contains(&program.basename().as_str())
                            && !args.iter().any(|arg| arg.text == "-n")))
                {
                    push_finding(findings, RiskFinding {
                        level: RiskLevel::Confirm,
                        reason: "this command runs a script written or cloned in the same call, which may modify files; inspect and run it separately instead".into(),
                        target: Some(script.text.clone()),
                    });
                }
                if let [program, action, ..] = program_words
                    && program.basename() == "git"
                    && action.text == "clone"
                {
                    cloned_checkout = true;
                }
                written.extend(
                    expanded
                        .iter()
                        .filter(|token| {
                            token.is_truncating_redirect_target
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
        state.env.absorb(
            &words,
            &local,
            (compound == 0 || loops.last().is_some_and(|(depth, _)| *depth == compound))
                && !matches!(end, "&" | "|" | "|&"),
            exit_on_failure || on_error_exit || end == "&&",
        );
        if !defining_function
            && first.is_some_and(|program| {
                matches!(program, "." | "source" | "eval")
                    || functions.iter().any(|name| name == program)
            })
        {
            state.env.invalidate();
            errexit = false;
            modified_ifs = true;
            add_directories(&mut state.directories, [None]);
        }
        if !changes.is_empty() {
            if compound == 0 && (end == "&&" || exit_on_failure || on_error_exit) {
                state.directories = changes;
            } else {
                if changes
                    .iter()
                    .flatten()
                    .any(|path| paths::is_proven_disposable_word(&path.to_string_lossy(), &local))
                {
                    add_directories(&mut state.directories, [None]);
                }
                add_directories(&mut state.directories, changes);
            }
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
        if !matches!(end, "&&" | "||")
            && !(segment.is_empty() && end == "\n")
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
    }

    for source in tokenize::embedded_substitutions(command) {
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

fn local_context(ctx: &RiskContext, dirs: &Directories) -> RiskContext {
    RiskContext {
        working_dir: (dirs.len() == 1).then(|| dirs[0].clone()).flatten(),
        ..ctx.clone()
    }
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
        && let Some(script) = raw[index + 1..]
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
        } else if raw.text.contains('$')
            && raw.text != token.text
            && !token.text.contains('$')
            && !paths::is_proven_disposable_word(&token.text, ctx)
            && !super::is_safe_redirect_sink(&token.text)
        {
            push_finding(
                findings,
                RiskFinding {
                    level: RiskLevel::Confirm,
                    reason: format!(
                        "`{}` is computed at runtime outside a temporary directory; name a literal target instead",
                        raw.text
                    ),
                    target: Some(raw.text.clone()),
                },
            );
        }
    }
}

fn directory_change(tokens: &[Token], ctx: &RiskContext) -> Option<Option<std::path::PathBuf>> {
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
        return Some(ctx.home_dir.clone());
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
