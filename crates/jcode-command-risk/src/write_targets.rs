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
    RiskContext, SHELL_COMMANDS, WRAPPER_COMMANDS, assign, command_words, paths, tokenize,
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

fn collect(
    command: &str,
    mut ctx: RiskContext,
    vars: &mut Vars,
    targets: &mut Vec<PathBuf>,
    depth: usize,
) {
    // A subshell, a pipeline element and a background job each run in a copy
    // of the shell, so a `cd` inside one never reaches the commands after it.
    let mut enclosing: Vec<(RiskContext, Vars)> = Vec::new();
    let mut restore: Option<(RiskContext, Vars)> = None;
    // Directories the shell may also be in, because a `cd` after `&&` or `||`
    // may not have run.
    let mut alternates: Vec<Option<PathBuf>> = Vec::new();
    let mut previous_end = String::new();
    // A backtick body spans several words, so it is read from the command.
    if depth < MAX_NESTING && command.contains('`') {
        for body in command.split('`').skip(1).step_by(2) {
            collect(body, ctx.clone(), &mut vars.clone(), targets, depth + 1);
        }
    }
    for (segment, terminator) in tokenize::segments_with_terminators(command) {
        let conditional = matches!(previous_end.as_str(), "&&" | "||");
        previous_end = terminator.clone();
        if let Some((before, bindings)) = restore.take() {
            ctx = before;
            *vars = bindings;
        }
        match terminator.as_str() {
            "(" => enclosing.push((ctx.clone(), vars.clone())),
            ")" => restore = enclosing.pop(),
            "|" | "|&" | "&" => restore = Some((ctx.clone(), vars.clone())),
            _ => {}
        }
        if segment.first().is_some_and(|word| word.receives_pipe) && restore.is_none() {
            restore = Some((ctx.clone(), vars.clone()));
        }
        if segment.is_empty() {
            continue;
        }
        let segment: Vec<_> = segment
            .into_iter()
            .map(|mut word| {
                if !word.literal_dollar {
                    word.text = substitute(&word.text, vars);
                }
                word
            })
            .collect();
        let assigned = command_words(&segment);
        let assigned = assigned
            .strip_prefix(&[segment[0].clone()][..])
            .filter(|_| matches!(segment[0].text.as_str(), "export" | "declare" | "local"))
            .unwrap_or(assigned.as_ref());
        if !assigned.is_empty() && assigned.iter().all(|w| assign::is_assignment_word(&w.text)) {
            for word in assigned {
                if let Some((name, value)) = assign::split_assignment(&word.text) {
                    vars.insert(name.to_owned(), value.to_owned());
                }
            }
        }
        // A command substitution runs, in a copy of this shell, before the
        // word it sits in is used.
        if depth < MAX_NESTING {
            for word in segment.iter().filter(|word| !word.literal_dollar) {
                for body in tokenize::embedded_substitutions(&word.text) {
                    collect(&body, ctx.clone(), &mut vars.clone(), targets, depth + 1);
                }
            }
        }
        let places: Vec<RiskContext> = std::iter::once(ctx.clone())
            .chain(alternates.iter().map(|dir| RiskContext {
                working_dir: dir.clone(),
                ..ctx.clone()
            }))
            .collect();
        for place in &places {
            targets.extend(
                segment
                    .iter()
                    .filter(|t| {
                        t.is_redirect_target && (t.is_truncating_redirect_target || t.appends)
                    })
                    .map(|t| paths::expand(&t.text, place)),
            );
        }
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
            if let [dir] = operands[..] {
                let path = paths::expand(&dir.text, &ctx);
                if !path.to_string_lossy().contains(['$', '`']) {
                    if conditional {
                        alternates.push(ctx.working_dir.clone());
                    } else {
                        alternates.clear();
                    }
                    ctx.working_dir = Some(path);
                }
            }
            continue;
        }
        if SHELL_COMMANDS.contains(&name.as_str()) {
            if depth < MAX_NESTING {
                for script in args.iter().filter(|arg| !arg.is_flag()) {
                    collect(
                        &script.text,
                        ctx.clone(),
                        &mut vars.clone(),
                        targets,
                        depth + 1,
                    );
                }
            }
            continue;
        }
        if name == "git" {
            // `-C dir` moves git before it writes, so outputs are relative to it.
            for place in &places {
                let mut git_ctx = place.clone();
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
            }
            continue;
        }
        if READ_ONLY_PROGRAMS.contains(&name.as_str()) || super::read_only_find_payload(words) {
            continue;
        }
        for arg in args.iter().filter(|arg| !arg.is_operator) {
            let text = arg.text.as_str();
            // `--output=FILE` and `dd of=FILE` hide the path behind a key.
            let value = text.split_once('=').map_or(text, |(_, value)| value);
            if value.is_empty() || (value == text && arg.is_flag()) {
                continue;
            }
            targets.extend(places.iter().map(|place| paths::expand(value, place)));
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
