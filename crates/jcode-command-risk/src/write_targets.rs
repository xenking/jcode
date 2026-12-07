//! The paths a shell command names as places it may write.
//!
//! The assessor asks whether a command destroys data. Some callers instead
//! need to know whether a command writes to one specific file, such as a
//! configuration file an agent must not change. Matching the command text
//! for the file name refuses every command that merely mentions it, a report
//! or a commit message included. This reads the command's structure instead:
//! redirect destinations, and the operands of every program not known to
//! only read them.

use std::path::PathBuf;

use super::{
    RiskContext, SHELL_COMMANDS, Token, WRAPPER_COMMANDS, assign, command_words, paths, tokenize,
};

/// How deep `sh -c '...'` scripts are followed.
const MAX_NESTING: usize = 4;

/// Programs that only read their operands. Anything absent is assumed to
/// write to every operand it is given.
const READ_ONLY_PROGRAMS: &[&str] = &["less", "more", "diff", "cmp", "realpath"];

/// Every path `command` may write: redirect destinations (`>`, `>>`) and the
/// operands of programs that are not known to be read-only, resolved against
/// the context's directory and any literal `cd` earlier in the command.
/// Operands with an unknown variable stay unexpanded.
pub fn write_targets(command: &str, ctx: &RiskContext) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    collect(command, ctx.clone(), &mut Vars::new(), &mut targets, 0);
    targets
}

/// Variables a command assigned on the way, by name.
type Vars = std::collections::HashMap<String, String>;

/// `$NAME` and `${NAME}` replaced by what the command assigned earlier. A
/// name never assigned stays as written.
fn substitute(text: &str, vars: &Vars) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 1..];
        let (name, after) = if let Some(braced) = tail.strip_prefix('{') {
            braced.split_once('}').unwrap_or(("", tail))
        } else {
            let end = tail
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(tail.len());
            tail.split_at(end)
        };
        match vars.get(name) {
            Some(value) if !name.is_empty() => out.push_str(value),
            _ => out.push_str(&rest[at..rest.len() - after.len()]),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Programs that run an inline script whose file accesses cannot be read.
fn is_interpreter(name: &str) -> bool {
    [
        "python",
        "node",
        "ruby",
        "perl",
        "php",
        "deno",
        "bun",
        "osascript",
        "lua",
        "awk",
        "gawk",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
}

/// Forks one walk may spend following both outcomes of `&&` and `||`.
const MAX_FORKS: usize = 8;

/// The shell state the walk carries from one segment to the next.
#[derive(Clone)]
struct Walk {
    ctx: RiskContext,
    vars: Vars,
    /// States to return to at each `)`: a subshell never changes its parent.
    enclosing: Vec<(RiskContext, Vars)>,
    /// A pipeline element or background job ran in a copy of the shell.
    restore: Option<(RiskContext, Vars)>,
    previous_end: String,
}

fn collect(
    command: &str,
    ctx: RiskContext,
    vars: &mut Vars,
    targets: &mut Vec<PathBuf>,
    depth: usize,
) {
    // A backtick body spans several words, so it is read from the command.
    if depth < MAX_NESTING && command.contains('`') {
        for body in command.split('`').skip(1).step_by(2) {
            collect(body, ctx.clone(), &mut vars.clone(), targets, depth + 1);
        }
    }
    let segments = tokenize::segments_with_terminators(command);
    let walk = Walk {
        ctx,
        vars: vars.clone(),
        enclosing: Vec::new(),
        restore: None,
        previous_end: String::new(),
    };
    walk_segments(&segments, walk, targets, depth, &mut MAX_FORKS.clone());
}

/// What runs after `&&` or `||` may not have run, so the rest is also followed
/// from the state before it: `false && cd /tmp` leaves the shell where it was.
fn fork(
    conditional: bool,
    walk: &Walk,
    rest: &[(Vec<Token>, String)],
    targets: &mut Vec<PathBuf>,
    depth: usize,
    forks: &mut usize,
) {
    if conditional && *forks > 0 {
        *forks -= 1;
        walk_segments(rest, walk.clone(), targets, depth, forks);
    }
}

fn walk_segments(
    segments: &[(Vec<Token>, String)],
    mut w: Walk,
    targets: &mut Vec<PathBuf>,
    depth: usize,
    forks: &mut usize,
) {
    for (index, (segment, terminator)) in segments.iter().enumerate() {
        if let Some((before, bindings)) = w.restore.take() {
            w.ctx = before;
            w.vars = bindings;
        }
        let conditional = matches!(w.previous_end.as_str(), "&&" | "||");
        w.previous_end = terminator.clone();
        match terminator.as_str() {
            "(" => w.enclosing.push((w.ctx.clone(), w.vars.clone())),
            ")" => w.restore = w.enclosing.pop(),
            "|" | "|&" | "&" => w.restore = Some((w.ctx.clone(), w.vars.clone())),
            _ => {}
        }
        if segment.first().is_some_and(|word| word.receives_pipe) && w.restore.is_none() {
            w.restore = Some((w.ctx.clone(), w.vars.clone()));
        }
        if segment.is_empty() {
            continue;
        }
        let segment: Vec<Token> = segment
            .iter()
            .cloned()
            .map(|mut word| {
                if !word.literal_dollar {
                    word.text = substitute(&word.text, &w.vars);
                }
                word
            })
            .collect();
        let assigned = command_words(&segment);
        let assigned = assigned
            .strip_prefix(&[segment[0].clone()][..])
            .filter(|_| matches!(segment[0].text.as_str(), "export" | "declare" | "local"))
            .unwrap_or(assigned.as_ref());
        if !assigned.is_empty()
            && assigned
                .iter()
                .all(|word| assign::is_assignment_word(&word.text))
        {
            let bind = |walk: &mut Walk| {
                for word in assigned {
                    if let Some((name, value)) = assign::split_assignment(&word.text) {
                        walk.vars.insert(name.to_owned(), value.to_owned());
                    }
                }
            };
            let rest = &segments[index + 1..];
            fork(conditional, &w, rest, targets, depth, forks);
            bind(&mut w);
        }
        // A command substitution runs, in a copy of this shell, before the
        // word it sits in is used.
        if depth < MAX_NESTING {
            for word in segment.iter().filter(|word| !word.literal_dollar) {
                for body in tokenize::embedded_substitutions(&word.text) {
                    collect(
                        &body,
                        w.ctx.clone(),
                        &mut w.vars.clone(),
                        targets,
                        depth + 1,
                    );
                }
            }
        }
        targets.extend(
            segment
                .iter()
                .filter(|t| t.is_redirect_target && (t.is_truncating_redirect_target || t.appends))
                .map(|t| paths::expand(&t.text, &w.ctx)),
        );
        let words = command_words(&segment);
        let mut words = words.as_ref();
        while words.first().is_some_and(|word| {
            matches!(
                word.text.as_str(),
                "{" | "!" | "then" | "do" | "else" | "if" | "while"
            )
        }) || (words.len() > 1 && assign::starts_with_assignment(words))
        {
            words = &words[1..];
        }
        // `eval` runs its operands as shell source.
        if words.first().is_some_and(|word| word.basename() == "eval") {
            if depth < MAX_NESTING {
                let script = words[1..]
                    .iter()
                    .map(|word| word.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                collect(
                    &script,
                    w.ctx.clone(),
                    &mut w.vars.clone(),
                    targets,
                    depth + 1,
                );
            }
            continue;
        }
        // `sudo tee FILE`: the wrapped program writes, so skip the wrapper and
        // its options. A wrapper's own option values only widen the set.
        while words
            .first()
            .is_some_and(|word| WRAPPER_COMMANDS.contains(&word.basename().as_str()))
        {
            words = &words[1..];
            while words.first().is_some_and(|word| word.is_flag()) {
                words = &words[1..];
            }
        }
        let Some((program, args)) = words.split_first() else {
            continue;
        };
        let name = program.basename();
        if name == "cd" {
            // `cd -P dir` and `cd -L -- dir` change to `dir` like a bare `cd dir`.
            let operands: Vec<_> = args
                .iter()
                .skip_while(|arg| matches!(arg.text.as_str(), "-L" | "-P" | "-e" | "-@"))
                .filter(|arg| arg.text != "--")
                .collect();
            if operands.is_empty()
                && let Some(home) = w.ctx.home_dir.clone()
            {
                // A bare `cd` goes home.
                fork(
                    conditional,
                    &w,
                    &segments[index + 1..],
                    targets,
                    depth,
                    forks,
                );
                w.ctx.working_dir = Some(home);
            } else if let [dir] = operands[..] {
                let path = paths::expand(&dir.text, &w.ctx);
                if !path.to_string_lossy().contains(['$', '`']) {
                    let change = |walk: &mut Walk| walk.ctx.working_dir = Some(path.clone());
                    let rest = &segments[index + 1..];
                    fork(conditional, &w, rest, targets, depth, forks);
                    change(&mut w);
                }
            }
            continue;
        }
        if SHELL_COMMANDS.contains(&name.as_str()) {
            if depth < MAX_NESTING {
                let scripts = args
                    .iter()
                    .filter(|arg| !arg.is_flag())
                    .map(|arg| arg.text.clone())
                    .chain(
                        segment
                            .iter()
                            .filter_map(|word| word.heredoc_body.as_ref())
                            .map(|(body, _)| body.clone()),
                    );
                for script in scripts {
                    collect(
                        &script,
                        w.ctx.clone(),
                        &mut w.vars.clone(),
                        targets,
                        depth + 1,
                    );
                }
            }
            continue;
        }
        if name == "git" {
            // `-C dir` moves git before it writes, so outputs are relative to it.
            let mut git_ctx = w.ctx.clone();
            let mut words = args.iter().map(|arg| arg.text.as_str());
            while let Some(word) = words.next() {
                match word {
                    "-C" => {
                        if let Some(dir) = words.next() {
                            git_ctx.working_dir = Some(paths::expand(dir, &git_ctx));
                        }
                    }
                    "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env" => {
                        words.next();
                    }
                    _ if word.starts_with('-') => {}
                    _ => break,
                }
            }
            targets.extend(git_outputs(args).map(|path| paths::expand(path, &git_ctx)));
            continue;
        }
        if READ_ONLY_PROGRAMS.contains(&name.as_str()) || super::read_only_find_payload(words) {
            continue;
        }
        // An interpreter's inline program is opaque: any path it spells may be
        // written, so every path-like fragment of it counts as a target.
        if is_interpreter(&name) {
            for arg in args.iter().filter(|arg| !arg.is_flag() && !arg.is_operator) {
                for fragment in arg
                    .text
                    .split(|c: char| !(c.is_ascii_alphanumeric() || "_./~$-+{}".contains(c)))
                    .filter(|f| f.contains(['/', '.']))
                {
                    targets.push(paths::expand(fragment, &w.ctx));
                }
            }
        }
        // `find ROOT -name NAME -delete` mutates ROOT/.../NAME, so pair every
        // root with every name pattern.
        if name == "find" {
            let roots: Vec<&str> = args
                .iter()
                .take_while(|arg| !arg.text.starts_with(['-', '!', '(']))
                .map(|arg| arg.text.as_str())
                .collect();
            for pair in args.windows(2) {
                if matches!(
                    pair[0].text.as_str(),
                    "-name" | "-iname" | "-path" | "-ipath"
                ) {
                    for root in &roots {
                        let joined = format!("{}/{}", root.trim_end_matches('/'), pair[1].text);
                        targets.push(paths::expand(&joined, &w.ctx));
                    }
                }
            }
        }
        for arg in args.iter().filter(|arg| !arg.is_operator) {
            let text = arg.text.as_str();
            // `--output=FILE` and `dd of=FILE` hide the path behind a key.
            let value = text.split_once('=').map_or(text, |(_, value)| value);
            if value.is_empty() || (value == text && arg.is_flag()) {
                continue;
            }
            targets.push(paths::expand(value, &w.ctx));
        }
    }
}

/// The files a `git` invocation writes outside the work tree: the value of
/// `--output`, `-o` (`format-patch`, `archive`) and `--file`, and the bundle
/// `git bundle create` names. Every other git word only reads or edits the
/// repository it runs in.
fn git_outputs(args: &[super::Token]) -> impl Iterator<Item = &str> {
    let words: Vec<&str> = args.iter().map(|arg| arg.text.as_str()).collect();
    let mut found = Vec::new();
    for (index, word) in words.iter().enumerate() {
        if let Some((key, value)) = word.split_once('=')
            && matches!(key, "--output" | "--file")
        {
            found.push(value);
        } else if matches!(*word, "--output" | "--file" | "-o")
            && let Some(value) = words.get(index + 1)
        {
            found.push(*value);
        } else if *word == "create"
            && index > 0
            && words[index - 1] == "bundle"
            && let Some(value) = words.get(index + 1)
        {
            found.push(*value);
        }
    }
    found.into_iter()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn targets(command: &str) -> Vec<PathBuf> {
        let ctx = RiskContext {
            working_dir: Some("/repo".into()),
            home_dir: Some("/home/u".into()),
            ..Default::default()
        };
        write_targets(command, &ctx)
    }

    fn names(command: &str, path: &str) -> bool {
        targets(command)
            .iter()
            .any(|target| target == Path::new(path))
    }

    #[test]
    fn redirects_copies_and_in_place_edits_are_targets() {
        for (command, path) in [
            ("echo x >> ~/.cfg", "/home/u/.cfg"),
            ("printf x > \"$HOME/.cfg\"", "/home/u/.cfg"),
            ("cp a ~/.cfg", "/home/u/.cfg"),
            ("sudo -n tee ~/.cfg < /dev/null", "/home/u/.cfg"),
            ("sed -i '' s/a/b/ ~/.cfg", "/home/u/.cfg"),
            ("cd ~ && tee .cfg", "/home/u/.cfg"),
            ("dd if=/dev/zero of=~/.cfg", "/home/u/.cfg"),
            ("bash -c 'echo > ~/.cfg'", "/home/u/.cfg"),
            ("X=1 rm notes", "/repo/notes"),
            ("git diff --output=\"$HOME/.cfg\"", "/home/u/.cfg"),
            ("git -C /srv log --output ~/.cfg", "/home/u/.cfg"),
            ("git format-patch -1 -o ~/.cfg", "/home/u/.cfg"),
            ("git config --file ~/.cfg a.b c", "/home/u/.cfg"),
            ("git bundle create ~/.cfg HEAD", "/home/u/.cfg"),
            ("cd \"$HOME\" && printf x > .cfg", "/home/u/.cfg"),
            ("cd ${HOME}/sub && tee .cfg", "/home/u/sub/.cfg"),
            ("cd -P \"$HOME/sub\" && printf x > .cfg", "/home/u/sub/.cfg"),
            ("cd -L -- ~/sub && tee .cfg", "/home/u/sub/.cfg"),
            ("F=\"$HOME/.cfg\"; printf x > \"$F\"", "/home/u/.cfg"),
            ("export D=~/sub; cd $D && tee .cfg", "/home/u/sub/.cfg"),
            ("A=$HOME; B=$A/.cfg; tee ${B}", "/home/u/.cfg"),
            ("F=~/.cfg; (F=/tmp/r); tee $F", "/home/u/.cfg"),
            ("printf %s \"$(printf x > ~/.cfg)\"", "/home/u/.cfg"),
            ("echo `tee ~/.cfg`", "/home/u/.cfg"),
            ("cd ~/sub; false && cd /tmp; tee .cfg", "/home/u/sub/.cfg"),
            ("cd ~/sub; false || cd /tmp; tee .cfg", "/home/u/sub/.cfg"),
            (
                "F=~/.cfg; false && F=/tmp/r; printf x > \"$F\"",
                "/home/u/.cfg",
            ),
            ("bash <<'EOF'\nprintf x > ~/.cfg\nEOF", "/home/u/.cfg"),
            (
                "python3 -c 'open(\"/home/u/.cfg\",\"w\").write(\"x\")'",
                "/home/u/.cfg",
            ),
            ("node -e \"fs.writeFileSync('~/.cfg','x')\"", "/home/u/.cfg"),
            ("eval 'printf x > \"$HOME/.cfg\"'", "/home/u/.cfg"),
            ("find ~ -name .cfg -delete", "/home/u/.cfg"),
            ("cd /tmp; cd; tee .cfg", "/home/u/.cfg"),
            ("cd ~/sub; (cd /tmp); tee .cfg", "/home/u/sub/.cfg"),
            ("cd ~/sub; cd /tmp | cat; tee .cfg", "/home/u/sub/.cfg"),
            ("cd ~/sub; cd /tmp & tee .cfg", "/home/u/sub/.cfg"),
            ("(cd /tmp; tee .cfg)", "/tmp/.cfg"),
            (
                "git -C \"$HOME/sub\" diff --output=.cfg",
                "/home/u/sub/.cfg",
            ),
            ("git -C ~ -C sub diff --output .cfg", "/home/u/sub/.cfg"),
        ] {
            assert!(names(command, path), "{command}: {:?}", targets(command));
        }
    }

    #[test]
    fn text_that_only_mentions_a_path_is_not_a_target() {
        for command in [
            "cat > report.md <<'EOF'\nsee ~/.cfg\nEOF",
            "echo 'see ~/.cfg' > report.md",
            "cat ~/.cfg > copy",
            "grep -c x ~/.cfg",
            "git commit -m ~/.cfg",
            "diff ~/.cfg other",
        ] {
            assert!(
                !names(command, "/home/u/.cfg"),
                "{command}: {:?}",
                targets(command)
            );
        }
    }
}
