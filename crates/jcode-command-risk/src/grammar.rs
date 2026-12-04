//! The closed grammar that licenses the assessor's loosening.
//!
//! Trust is granted by an allow list. A command earns the model's loosening
//! (variable values, modelled substitutions, a tracked directory) only when
//! every command word, at every nesting level, is either an external program
//! the gate gives no meaning to, or a shell word used in a form the model
//! implements exactly. Anything else is outside the grammar, and a command
//! outside it is judged conservatively: a destructive target must be literal
//! (or spelled with the caller's own `HOME`/`TMPDIR`/scratch prefix), with no
//! same-command value, no substitution and no assumed directory change.
//!
//! Why an allow list. Six review rounds answered each way a shell construct
//! could make a trusted spelling mean something else by adding that construct
//! to a deny list: a function here, `command -v` there, an option on a wrapper.
//! Each round found the next construct. The list of ways bash can reinterpret a
//! word is not finite in practice, so this module inverts the burden: the
//! model states what it implements, and everything else falls back.
//!
//! The grammar can therefore be wrong only by being too small. A word or form
//! it misses loses the loosening; it can never grant one. Adding an entry means
//! the model implements that form completely, including every option the
//! command accepts, because an option the model does not parse is exactly how
//! `command -p export HOME=/root` and `builtin source` broke the old design.

use crate::tokenize::{self, Token};
use crate::{assign, command_words};

/// Shell words and programs whose name carries meaning for the assessor.
///
/// Either the gate reads the word (`cd`, `mktemp`, the shells it parses) or the
/// word can change what the rest of the command runs, assigns or enters. A word
/// outside this list is an external program with no meaning to the gate, so no
/// construct can make it mean something else.
///
/// Only the forms named in [`program_ok`] are admitted; every other use of a
/// word in this list is outside the grammar.
const SHELL_WORDS: &[&str] = &[
    // Reserved words. The structural ones are handled by `words_ok`.
    "if",
    "then",
    "else",
    "elif",
    "fi",
    "for",
    "while",
    "until",
    "do",
    "done",
    "case",
    "esac",
    "in",
    "function",
    "select",
    "time",
    "coproc",
    "[[",
    "]]",
    "{",
    "}",
    "!",
    // Builtins that change what a later word runs, assigns, reads or enters.
    "alias",
    "unalias",
    "hash",
    "enable",
    "shopt",
    "command",
    "builtin",
    "exec",
    "eval",
    "source",
    ".",
    "trap",
    "read",
    "mapfile",
    "readarray",
    "getopts",
    "let",
    "declare",
    "typeset",
    "local",
    "readonly",
    "export",
    "unset",
    "printf",
    "pushd",
    "popd",
    // Builtins with a modelled plain form.
    "cd",
    "set",
    "env",
    "exit",
    "return",
    "shift",
    "break",
    "continue",
    "echo",
    "true",
    "false",
    "test",
    "[",
    ":",
    "pwd",
    "wait",
    "jobs",
    "kill",
    "umask",
    "ulimit",
    "type",
    "dirs",
    "times",
    "caller",
    "logout",
    "suspend",
    "bind",
    "complete",
    "compgen",
    "fc",
    "disown",
    "bg",
    "fg",
];

/// External programs that run their payload as a child with another identity or
/// in another root, and whose own options the model only partly reads. The gate
/// unwraps them to find the payload, so a wrapper standing at the front of the
/// command must not be treated as an ordinary program.
const PRIVILEGED_WRAPPERS: &[&str] = &["sudo", "doas"];

/// Whether `command` is built only from the grammar the assessor models.
///
/// Exposed so a test can state the rule itself: inserting any construct outside
/// the grammar into an allowed command must turn this false.
pub fn in_closed_grammar(command: &str) -> bool {
    if command.contains("<(") || command.contains(">(") {
        // Process substitution is a redirection the tokenizer flattens away.
        return false;
    }
    source(command)
}

fn source(text: &str) -> bool {
    let segments = tokenize::segments_with_terminators(text);
    let mut frames: Vec<Frame> = Vec::new();
    let mut in_double_bracket = false;
    let mut open_paren = false;
    for (words, end) in &segments {
        if !terminator_ok(end)
            || words.iter().any(|word| {
                stateful_expansion(&word.text)
                    || word
                        .heredoc_body
                        .as_ref()
                        .is_some_and(|(body, quoted)| !quoted && stateful_expansion(body))
            })
        {
            return false;
        }
        // `((` starts an arithmetic command, which assigns variables the model
        // does not evaluate.
        if words.is_empty() && end == "(" {
            if open_paren {
                return false;
            }
            open_paren = true;
        } else {
            open_paren = false;
        }
        if in_double_bracket {
            if !conditional_ok(words) {
                return false;
            }
            // Inside `[[ ... ]]` bash evaluates a pattern, not a command.
            if words.iter().any(|word| word.text == "]]") {
                in_double_bracket = false;
            }
            continue;
        }
        if !segment(words, end, &mut frames, &mut in_double_bracket) {
            return false;
        }
    }
    frames.is_empty()
        && !in_double_bracket
        && tokenize::embedded_substitutions(text)
            .into_iter()
            .all(|body| source(&body))
}

// Expansions are checked before redirections and shell syntax are stripped.
// The tokenizer loses per-character quoting, so ambiguous matches also fall back.
fn stateful_expansion(text: &str) -> bool {
    text.contains("$((")
        || text.contains("$[")
        || text.split("${").skip(1).any(|part| {
            let part = part.strip_prefix('#').unwrap_or(part);
            let operator = part.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_');
            operator.starts_with(['=', '[', '!'])
                || (operator.starts_with(':') && !operator[1..].starts_with(['-', '+', '?']))
        })
}

fn conditional_ok(words: &[Token]) -> bool {
    !words.iter().any(|word| {
        matches!(
            word.text.as_str(),
            "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" | "-v" | "-R"
        )
    })
}

fn terminator_ok(end: &str) -> bool {
    matches!(
        end,
        "" | ";" | "\n" | "&&" | "||" | "|" | "|&" | "&" | "(" | ")"
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Frame {
    If,
    Loop,
    Group,
    Subshell,
}

fn segment(
    words: &[Token],
    end: &str,
    frames: &mut Vec<Frame>,
    in_double_bracket: &mut bool,
) -> bool {
    let words = command_words(words);
    // `f() { ...; }`, `f() ( ... )` and `A=(1 2)` all put `(` after words, and
    // `time (` puts a wrapper there. Only the wrapper form is modelled: a
    // definition changes what a word runs, and an array is a variable whose
    // shape the value model does not track.
    if end == "("
        && !words
            .iter()
            .all(|word| matches!(word.text.as_str(), "time" | "-p" | "!"))
    {
        return false;
    }
    if !words_ok(&words, frames, in_double_bracket) {
        return false;
    }
    match end {
        "(" => {
            frames.push(Frame::Subshell);
            true
        }
        ")" => frames.pop() == Some(Frame::Subshell),
        _ => true,
    }
}

/// The keyword prefixes and the command a segment runs.
fn words_ok(words: &[Token], frames: &mut Vec<Frame>, in_double_bracket: &mut bool) -> bool {
    let mut at = 0;
    loop {
        let Some(word) = words.get(at) else {
            return true;
        };
        let rest = &words[at + 1..];
        match word.text.as_str() {
            "!" => at += 1,
            "do" => {
                if !matches!(frames.last(), Some(Frame::Loop)) {
                    return false;
                }
                at += 1;
            }
            "then" | "else" => {
                if !matches!(frames.last(), Some(Frame::If)) {
                    return false;
                }
                at += 1;
            }
            "if" => {
                frames.push(Frame::If);
                return condition(rest);
            }
            "elif" => {
                if !matches!(frames.last(), Some(Frame::If)) {
                    return false;
                }
                return condition(rest);
            }
            "while" | "until" => {
                frames.push(Frame::Loop);
                return condition(rest);
            }
            "for" => {
                if !for_header(&words[at..]) {
                    return false;
                }
                frames.push(Frame::Loop);
                return true;
            }
            "fi" => return frames.pop() == Some(Frame::If) && rest.is_empty(),
            "done" => return frames.pop() == Some(Frame::Loop) && rest.is_empty(),
            "{" => {
                frames.push(Frame::Group);
                at += 1;
            }
            "}" => return frames.pop() == Some(Frame::Group) && rest.is_empty(),
            "[[" => {
                // The tokenizer splits on the `&&` and `||` a pattern may
                // contain, so the region ends at the segment holding `]]`.
                *in_double_bracket = !rest.iter().any(|word| word.text == "]]");
                return conditional_ok(rest)
                    && (*in_double_bracket || rest.last().is_some_and(|word| word.text == "]]"));
            }
            "case" | "esac" | "select" | "function" | "coproc" | "]]" | "in" => return false,
            _ => return command(&words[at..]),
        }
    }
}

/// `if`/`while`/`until`/`elif` take a command whose status decides the branch.
fn condition(words: &[Token]) -> bool {
    // `if ! cmd` is the negation the walk models: it only inverts status.
    let words: Vec<Token> = words
        .iter()
        .skip_while(|word| word.text == "!")
        .cloned()
        .collect();
    if words.is_empty() {
        return false;
    }
    if words.first().is_some_and(|word| word.text == "[[")
        && words.last().is_some_and(|word| word.text == "]]")
    {
        return conditional_ok(&words);
    }
    command(&words)
}

/// `for NAME in <words>`: the iteration set may be any words the grammar reads,
/// because the loop variable itself is bound only when the model can evaluate
/// the list, and stays unknown otherwise.
fn for_header(words: &[Token]) -> bool {
    let [_, name, keyword, list @ ..] = words else {
        return false;
    };
    assign::is_identifier(&name.text) && keyword.text == "in" && !list.is_empty()
}

/// One simple command: assignment prefixes and a program the grammar models.
fn command(words: &[Token]) -> bool {
    let words = command_words(words);
    let mut at = 0;
    while words
        .get(at)
        .is_some_and(|word| assign::is_assignment_word(&word.text))
    {
        at += 1;
    }
    let Some(program) = words.get(at) else {
        return true;
    };
    program_ok(&program.text, &words[at + 1..])
}

fn program_ok(name: &str, args: &[Token]) -> bool {
    // A word with a literal slash names a file. Bash never resolves a file to a
    // builtin, a function or an alias, and the program runs as a child, so it
    // cannot change this shell's words, values or directory.
    if name.contains('/') {
        return !name.contains(['`', '*', '?']);
    }
    // A bare computed or globbed name is not a name: `$CMD` could stand for
    // `source` or `eval`, which run in this shell.
    if name.is_empty() || name.contains(['$', '`', '*', '?', '=']) {
        return false;
    }
    if name != "[" && name.contains(['[', ']']) {
        return false;
    }
    if PRIVILEGED_WRAPPERS.contains(&name) {
        return false;
    }
    if !SHELL_WORDS.contains(&name) {
        // An external program the gate gives no meaning to. This includes the
        // shells and the plain child-process wrappers (`xargs`, `timeout`,
        // `nice`, `nohup`, ...): each runs its payload in a separate process,
        // so nothing it does reaches this shell's model. The walk still
        // assesses the payload and the script text it is given.
        return true;
    }
    // A wrapper's payload is a command too, and is validated here.
    match name {
        "env" => {
            return match env_payload(args) {
                Ok(Some(index)) => command(&args[index..]),
                Ok(None) => true,
                Err(()) => false,
            };
        }
        "time" => {
            return match time_payload(args) {
                Ok(Some(index)) => command(&args[index..]),
                Ok(None) => args.is_empty(),
                Err(()) => false,
            };
        }
        _ => {}
    }
    match name {
        "cd" => cd(args),
        "export" | "typeset" | "declare" | "local" | "readonly" | "unset" => declaration(args),
        "set" => set(args),
        "printf" => printf(args),
        "test" | "[" => !args
            .iter()
            .any(|arg| matches!(arg.text.as_str(), "-v" | "-R")),
        "trap" => trap(args),
        "exit" => args.len() <= 1,
        // Builtins that write no variable the gate reads, enter no directory
        // and run nothing: their name is the whole of their modelled effect.
        "echo" | "true" | "false" | ":" | "pwd" | "return" | "shift" | "break" | "continue"
        | "wait" | "jobs" | "kill" | "umask" | "ulimit" | "type" | "dirs" | "times" | "caller"
        | "logout" | "suspend" | "bind" | "complete" | "compgen" | "fc" | "disown" | "bg"
        | "fg" => true,
        _ => false,
    }
}

fn printf(args: &[Token]) -> bool {
    let args = if args.first().is_some_and(|arg| arg.text == "--") {
        &args[1..]
    } else {
        args
    };
    let Some(format) = args.first().map(|arg| arg.text.as_str()) else {
        return true;
    };
    // Only a fixed format, never a computed option or a conversion like `%n`
    // that can write to the current shell.
    if format.starts_with(['-', '~'])
        || format.contains(['$', '`', '*', '?', '['])
        || (format.contains('{') && (format.contains(',') || format.contains("..")))
    {
        return false;
    }
    let mut rest = format;
    while let Some((_, conversion)) = rest.split_once('%') {
        let conversion = if conversion.starts_with('%') {
            conversion
        } else {
            conversion.trim_start_matches(|c: char| c.is_ascii_digit() || "-+ #.'*".contains(c))
        };
        if !conversion.starts_with(|c| "%bcdiouxXeEfFgGaAqs".contains(c)) {
            return false;
        }
        rest = &conversion[1..];
    }
    true
}

fn cd(args: &[Token]) -> bool {
    let mut target = false;
    for arg in args {
        match arg.text.as_str() {
            "-L" | "-P" | "-Pe" | "--" => {}
            _ if arg.is_flag() => return false,
            _ if !target => target = true,
            _ => return false,
        }
    }
    true
}

/// A declaration with no option and plain `NAME`/`NAME=value` operands. Every
/// option form (`-n`, `-a`, `-r`, `-p`, `-f`, `-x`, ...) changes what the
/// declaration does in a way the model reads separately, so none is admitted.
fn declaration(args: &[Token]) -> bool {
    args.iter().all(|arg| {
        !arg.is_flag()
            && (assign::is_identifier(&arg.text) || assign::is_assignment_word(&arg.text))
    })
}

/// `set` with the options the model tracks (errexit, nounset, xtrace, pipefail).
fn set(args: &[Token]) -> bool {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let text = arg.text.as_str();
        if text == "--" {
            // `set -- a b` writes the positional parameters, which the model
            // tracks like any other value.
            return true;
        }
        if text == "-o" || text == "+o" {
            if !option_name(iter.next()) {
                return false;
            }
        } else if let Some(letters) = text.strip_prefix(['-', '+']) {
            // `set -euo pipefail`: a bundled `o` takes the next word.
            let mut open = false;
            for letter in letters.chars() {
                match letter {
                    'e' | 'u' | 'x' => {}
                    'o' if !open => open = true,
                    _ => return false,
                }
            }
            if open && !option_name(iter.next()) {
                return false;
            }
        } else {
            return false;
        }
    }
    true
}

/// `trap ACTION SIGNAL...` with a literal action and literal signals. The action
/// runs in this shell, later, so it is shell code in its own right: every word
/// in it has to be one the model reads, and `Lookup` scans it for definitions.
/// An action assembled at runtime (`trap "$X" DEBUG`) is outside the grammar.
fn trap(args: &[Token]) -> bool {
    let mut words = args.iter().filter(|arg| arg.text != "--" && !arg.is_flag());
    let Some(action) = words.next() else {
        return true;
    };
    if action.text == "-" {
        return true;
    }
    if action.text.is_empty() || !source(&action.text) {
        return false;
    }
    words.all(|signal| {
        !signal.text.is_empty()
            && signal
                .text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}

fn option_name(option: Option<&Token>) -> bool {
    matches!(
        option.map(|option| option.text.as_str()),
        Some("errexit" | "nounset" | "xtrace" | "pipefail")
    )
}

/// `time [-p] command` returns where its payload starts. The wrapper runs the
/// payload in this shell. `time VAR=value` with no command leaves the
/// assignment behind, which the value model does not fold in, so it is outside.
fn time_payload(args: &[Token]) -> Result<Option<usize>, ()> {
    let start = match args.first() {
        Some(first) if first.text == "-p" => 1,
        Some(first) if first.is_flag() => return Err(()),
        _ => 0,
    };
    let rest = &args[start..];
    if rest.is_empty() {
        return Ok(None);
    }
    Ok(rest
        .iter()
        .any(|arg| !assign::is_assignment_word(&arg.text))
        .then_some(start))
}

/// Where `env`'s payload starts, after the options whose effect the model reads
/// (`-i`, `-u NAME`, `-C DIR`, `NAME=value`). The payload runs as a child
/// process and is still code, so the caller holds it to the grammar. `-S`
/// splits a string into words the model would not see, so it is outside.
fn env_payload(args: &[Token]) -> Result<Option<usize>, ()> {
    let mut iter = args.iter().enumerate();
    while let Some((index, arg)) = iter.next() {
        match arg.text.as_str() {
            "-i" | "--ignore-environment" | "--" => {}
            "-u" | "--unset" | "-C" | "--chdir" => {
                iter.next().ok_or(())?;
            }
            _ if arg.text.starts_with("--unset=")
                || arg.text.starts_with("--chdir=")
                || assign::is_assignment_word(&arg.text) => {}
            _ if arg.is_flag() => return Err(()),
            // The first other word starts the payload.
            _ => return Ok(Some(index)),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_modelled_forms_are_in_the_grammar() {
        for command in [
            "cd /tmp/x && rm -rf .ssh",
            "for w in a b; do rm -rf /tmp/wt/$w/target; done",
            "if test -d /tmp/x; then rm -rf /tmp/x; fi",
            "if [[ -d /tmp/x ]]; then rm -rf /tmp/x; fi",
            "V=$(mktemp -d) || exit 1; rm -rf \"$V/x\"",
            "set -euo pipefail; rm -rf /tmp/x",
            "export A=/tmp/x; unset B; rm -rf /tmp/x",
            "set -- a b; rm -rf /tmp/x",
            "env A=1 rm -rf /tmp/x",
            "env -i PATH=/bin rm -rf /tmp/x",
            "time rm -rf /tmp/x",
            "cat <<'EOF' > /tmp/x\nrm -rf ~\nEOF",
            "( cd /tmp/x && rm -rf y )",
            "{ rm -rf /tmp/x; }",
            "true && rm -rf /tmp/x || exit 1",
            "for i in {1..3}; do rm -rf /tmp/$i; done",
            "[[ -d /tmp && -d /var ]] && rm -rf /tmp/x",
        ] {
            assert!(in_closed_grammar(command), "{command}");
        }
    }

    #[test]
    fn every_unmodelled_form_is_outside() {
        for command in [
            "command -v cd /tmp && rm -rf .ssh",
            "builtin source /tmp/setup.sh; cd /tmp && rm -rf .ssh",
            "HOME=/tmp/x; command -p export HOME=/root; rm -rf \"$HOME/.ssh\"",
            "f() { rm -rf /tmp/x; }",
            "trap \"$C\" EXIT",
            "eval 'rm -rf /tmp/x'",
            "source ./env.sh; rm -rf /tmp/x",
            "sudo rm -rf /tmp/x",
            "coproc rm -rf /tmp/x",
            "read V <<< x; rm -rf \"$V/x\"",
            "declare -n r=V; rm -rf \"$r/x\"",
            "A=(1 2); rm -rf /tmp/x",
            "env -S 'rm -rf /tmp/x'",
            "set -a; rm -rf /tmp/x",
            "printf -v V %s x; rm -rf \"$V/x\"",
            "ev=eval; $ev 'rm -rf /tmp/x'",
        ] {
            assert!(!in_closed_grammar(command), "{command}");
        }
    }
}
