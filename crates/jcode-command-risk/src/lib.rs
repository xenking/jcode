//! Deterministic risk classification for shell commands.
//!
//! # Why this exists
//!
//! jcode executes `bash` tool calls with no gate of its own: the only check in
//! `ToolRegistry::execute` is an opt-in external `pre_tool` hook, which is off
//! by default. A model that decides to run `rm -rf ~` is obeyed immediately.
//! That is issue #604, where a user lost their home directory.
//!
//! # Design
//!
//! This crate is **stage 1** of a two-stage cascade: a cheap, deterministic,
//! high-recall filter. It never calls a model and never touches the network, so
//! it costs nothing on the overwhelmingly common safe path. Stage 2 (the
//! reflection gate) only runs when this returns something other than
//! [`RiskLevel::Safe`].
//!
//! Two deliberate choices:
//!
//! 1. **Classify by blast radius, not by command name.** A denylist of
//!    `rm -rf` misses `find -delete`, `shred`, `truncate`, `dd`, and `>file`.
//!    We ask "what would this destroy, and can it be undone" instead.
//! 2. **Bias hard toward recall.** A false positive costs one reflection turn.
//!    A false negative costs a home directory. When parsing is ambiguous we
//!    escalate rather than allow.
//!
//! # Trust is granted, never withdrawn
//!
//! Seven review rounds answered each way a shell construct could make a trusted
//! spelling mean something else with a longer deny list, and each round found
//! the next construct. The burden is therefore inverted: [`in_closed_grammar`]
//! states the small closed language the model implements, and only a command
//! wholly inside it may use the model. Everything else is judged
//! conservatively, where a destructive target has to be a literal path.
//!
//! # Threat model
//!
//! The gate catches accidental destruction by a cooperative agent. It is not
//! a sandbox and does not stop deliberate bypasses. Commands outside the closed
//! grammar get the existing strict checks, without same-command proofs that
//! could clear a destructive target. Unknown destructive targets require
//! reflection. The hard deny applies only to recognized protected targets.
//! The gate does not inspect arbitrary programs or external scripts. It does
//! not fully model shell startup state, command lookup, or filesystem aliases
//! such as hard links. Filesystem checks are snapshots, not protection against
//! changes between classification and execution.
//!
//! # Same-command variables
//!
//! A target spelled `$R/out.ndjson` is unknowable in general, but the shell
//! idiom that assigns `R` earlier on the same line is not a guess: the value is
//! right there. The assessor follows literal assignments and checked directory
//! changes, and models the output of `mktemp` when its success and destination
//! are known. Unknown targets require confirmation. A temporary path is exempt
//! only when its existing ancestors stay inside the disposable directory.
//! The filesystem check is a snapshot, not an execution sandbox.

mod assign;
mod checkout;
mod functions;
mod gate;
mod grammar;
mod lookup;
mod mutations;
mod paths;
mod push_policy;
mod shell;
mod tokenize;
mod unchecked_mktemp;
mod vars;
mod word_ops;
mod write_targets;

pub use gate::{GateOutcome, Justification, gate};
pub use grammar::in_closed_grammar;
pub use paths::{ProtectedPaths, is_catastrophic_target};
pub use push_policy::GitPushPolicy;
pub use tokenize::{Token, tokenize};
pub use write_targets::write_targets;

/// How dangerous a command looks, and therefore how much scrutiny it earns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RiskLevel {
    /// No destructive potential detected. Run immediately, no overhead.
    Safe,
    /// Destructive but bounded (inside the working directory, recoverable via
    /// git, or under a temp dir). Run, but record it.
    Low,
    /// Destructive target cannot be determined statically. Requires the model
    /// to re-justify against the user's actual request before running.
    Confirm,
    /// Would destroy the user's home, root, or credentials, or breaks the
    /// owner's [`GitPushPolicy`]. Never runs, and no amount of model
    /// justification can unlock it.
    Catastrophic,
}

impl RiskLevel {
    /// Whether execution may proceed without a reflection turn.
    pub fn runs_immediately(self) -> bool {
        matches!(self, RiskLevel::Safe | RiskLevel::Low)
    }

    /// Whether any confirmation could ever unlock this.
    pub fn is_absolute_deny(self) -> bool {
        matches!(self, RiskLevel::Catastrophic)
    }
}

/// A specific reason a command was flagged, used to explain the refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskFinding {
    pub level: RiskLevel,
    /// Human-readable explanation, shown to the model verbatim.
    pub reason: String,
    /// The concrete path or argument that triggered this, when there is one.
    pub target: Option<String>,
}

/// The full verdict for one command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskAssessment {
    pub level: RiskLevel,
    pub findings: Vec<RiskFinding>,
}

impl RiskAssessment {
    /// Whether the command may run without confirmation or refusal.
    pub fn runs_immediately(&self) -> bool {
        self.level.runs_immediately()
    }

    fn safe() -> Self {
        Self {
            level: RiskLevel::Safe,
            findings: Vec::new(),
        }
    }

    fn from_findings(findings: Vec<RiskFinding>) -> Self {
        let level = findings
            .iter()
            .map(|f| f.level)
            .max()
            .unwrap_or(RiskLevel::Safe);
        Self { level, findings }
    }

    /// The refusal text shown to the model, phrased to force a comparison
    /// against what the user actually asked for rather than a yes/no reflex.
    pub fn explanation(&self) -> String {
        let mut out = String::new();
        for finding in &self.findings {
            out.push_str("- ");
            out.push_str(&finding.reason);
            if let Some(target) = &finding.target {
                out.push_str(&format!(" (target: {target})"));
            }
            out.push('\n');
        }
        out
    }
}

/// Context needed to judge blast radius. Supplied by the caller because this
/// crate deliberately does no I/O of its own beyond path inspection.
#[derive(Debug, Clone, Default)]
pub struct RiskContext {
    /// The tool call's working directory, if any.
    pub working_dir: Option<std::path::PathBuf>,
    /// The user's home directory.
    pub home_dir: Option<std::path::PathBuf>,
    /// Dedicated scratch directory supplied to the command.
    pub scratch_dir: Option<std::path::PathBuf>,
    /// The session's private temporary directory (`TMPDIR`).
    pub temp_dir: Option<std::path::PathBuf>,
    /// The owner's push rules. The default restricts nothing.
    pub git_push: GitPushPolicy,
    /// Set by [`assess`] when the command sets a `GIT_DIR`-like variable
    /// anywhere, which moves git to a repository this process cannot see
    /// from its own environment. Leave it `false`.
    #[doc(hidden)]
    pub git_env_overridden: bool,
}

impl RiskContext {
    pub fn from_env(working_dir: Option<std::path::PathBuf>) -> Self {
        Self {
            working_dir,
            home_dir: dirs_home(),
            scratch_dir: env_path("JCODE_SCRATCH_DIR"),
            temp_dir: env_path("TMPDIR"),
            git_push: GitPushPolicy::default(),
            git_env_overridden: false,
        }
    }
}

fn env_path(name: &str) -> Option<std::path::PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
}

fn dirs_home() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(std::path::PathBuf::from)
}

/// Commands that destroy data as their primary purpose.
///
/// Presence here does not by itself mean danger: `rm` inside the working
/// directory is routine. It means "inspect the targets".
const DESTRUCTIVE_COMMANDS: &[&str] = &[
    "rm", "rmdir", "shred", "unlink", "truncate", "dd", "mkfs", "fdisk", "parted", "wipefs", "srm",
];

/// Commands that run another command. The real program is one of their
/// arguments, so `sudo rm -rf ~` must be unwrapped before classification or the
/// destructive verb is never seen at all.
const WRAPPER_COMMANDS: &[&str] = &[
    "sudo", "doas", "env", "nice", "ionice", "time", "timeout", "nohup", "xargs", "command",
    "builtin", "exec", "setsid", "stdbuf", "chroot", "su", "watch", "eval",
];

/// Shell grammar words that may prefix the actual command in a segment.
const SHELL_CONTROL_PREFIXES: &[&str] = &[
    "then", "do", "else", "elif", "if", "while", "until", "case", "in", "select",
];

/// Whether a wrapper option consumes the following word. Option spelling is
/// wrapper-specific: `nice -n 10` takes a value, while `sudo -n ls` does not.
fn wrapper_flag_takes_value(wrapper: &str, flag: &str) -> bool {
    match wrapper {
        "sudo" | "doas" => matches!(flag, "-u" | "--user" | "-g" | "--group" | "-C"),
        "env" => matches!(flag, "-u" | "--unset" | "-C" | "--chdir"),
        "nice" => matches!(flag, "-n" | "--adjustment"),
        "ionice" => matches!(
            flag,
            "-c" | "--class" | "-n" | "--classdata" | "-p" | "--pid"
        ),
        "timeout" => matches!(flag, "-s" | "--signal" | "-k" | "--kill-after"),
        "xargs" => matches!(
            flag,
            "-n" | "--max-args" | "-P" | "--max-procs" | "-s" | "--max-chars"
        ),
        "chroot" => matches!(flag, "--userspec" | "--groups"),
        _ => false,
    }
}

/// Shells, which take their program from a string argument we cannot parse
/// reliably. Treated as opaque rather than assumed safe.
const SHELL_COMMANDS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "fish"];

/// Commands that are destructive only with specific flags.
const CONDITIONALLY_DESTRUCTIVE: &[(&str, &[&str])] =
    &[("git", &["clean"]), ("chmod", &["-R"]), ("chown", &["-R"])];

/// Assess a single shell command string.
///
/// This is the crate's entry point and is intentionally total: any input,
/// including garbage, produces an assessment rather than an error.
pub fn assess(command: &str, ctx: &RiskContext) -> RiskAssessment {
    let mut findings = Vec::new();
    // The command moves git elsewhere or rewrites a remote before it pushes,
    // so the repository on disk is not the one the push will use.
    let lowered = command.to_lowercase();
    let overridden = [
        "git_dir=",
        "git_work_tree=",
        "git_common_dir=",
        "git_config",
        "set-url",
        "remote add",
        "remote rename",
        "remote remove",
        "remote rm",
        "pushurl",
        "alias.",
        "insteadof",
    ]
    .iter()
    .any(|name| lowered.contains(name));
    let ctx = &RiskContext {
        git_env_overridden: overridden,
        ..ctx.clone()
    };
    shell::collect_findings(command, ctx, &mut findings);
    if findings.is_empty() {
        return RiskAssessment::safe();
    }
    RiskAssessment::from_findings(findings)
}

pub(crate) fn command_words(tokens: &[Token]) -> std::borrow::Cow<'_, [Token]> {
    if tokens.iter().any(|token| token.is_redirect_target) {
        tokens
            .iter()
            .filter(|token| !token.is_redirect_target)
            .cloned()
            .collect::<Vec<_>>()
            .into()
    } else {
        tokens.into()
    }
}

fn push_finding(findings: &mut Vec<RiskFinding>, finding: RiskFinding) {
    if !findings.contains(&finding) {
        findings.push(finding);
    }
}

fn assess_segment(
    tokens: &[Token],
    ctx: &RiskContext,
    simple: bool,
    findings: &mut Vec<RiskFinding>,
) {
    // Shell redirects happen even when a wrapper only prints information.
    for target in tokens.iter().filter(|t| t.is_truncating_redirect_target) {
        if !is_safe_redirect_sink(&target.text) {
            let expanded = paths::expand(&target.text, ctx);
            if let Some(finding) = paths::classify_target(&expanded, &target.text, false, ctx) {
                findings.push(finding);
            }
        }
    }
    // Strip wrapper programs (`sudo`, `env`, `xargs`, ...) so the destructive
    // verb underneath is the one we classify. Without this, any common prefix
    // is a complete bypass.
    let words = command_words(tokens);
    let mut tokens = words.as_ref();
    while tokens.len() > 1
        && tokens.first().is_some_and(|token| {
            SHELL_CONTROL_PREFIXES.contains(&token.text.as_str())
                // `{ rm -rf ~; }` and `! rm -rf ~` still run `rm`.
                || matches!(token.text.as_str(), "{" | "!")
        })
    {
        tokens = &tokens[1..];
    }
    // `X=1 rm -rf ~` puts an assignment where the program name belongs. Skip
    // those words, or the destructive verb is never seen at all.
    while tokens.len() > 1 && assign::starts_with_assignment(tokens) {
        tokens = &tokens[1..];
    }
    let mut wrapped_by: Option<String> = None;
    let mut chdir: Option<Option<std::path::PathBuf>> = None;
    loop {
        let Some(first) = tokens.first() else {
            // Ran off the end while unwrapping: the payload is invisible.
            if let Some(wrapper) = wrapped_by {
                findings.push(RiskFinding {
                    level: RiskLevel::Confirm,
                    reason: format!(
                        "`{wrapper}` runs another command that could not be \
                         identified statically"
                    ),
                    target: None,
                });
            }
            return;
        };
        let name = first.basename();
        if !WRAPPER_COMMANDS.contains(&name.as_str()) {
            break;
        }
        // `command -v/-V` describes names, including names of wrappers. Only
        // inspect the option prefix, never options belonging to its payload.
        if name == "command"
            && tokens
                .iter()
                .skip(1)
                .take_while(|t| t.is_flag() && t.text != "--")
                .any(|t| {
                    !t.text.starts_with("--") && t.text[1..].chars().any(|c| matches!(c, 'v' | 'V'))
                })
        {
            return;
        }
        wrapped_by = Some(name.clone());
        // Skip the wrapper plus its own options and `VAR=value` assignments,
        // landing on the wrapped program. Options that take a separate value
        // (`nice -n 10`, `timeout 5`) must consume that value too.
        let rest = &tokens[1..];
        let mut idx = 0;
        while idx < rest.len() {
            let token = &rest[idx];
            // `env -C DIR` and `sudo -D DIR` run the program in DIR.
            let chdir_flag = match name.as_str() {
                "env" => ["-C", "--chdir"],
                "sudo" => ["-D", "--chdir"],
                _ => ["", ""],
            };
            if !chdir_flag[0].is_empty() {
                let value = if chdir_flag.contains(&token.text.as_str()) {
                    idx += 1;
                    rest.get(idx).map(|value| value.text.as_str())
                } else {
                    token.text.strip_prefix("--chdir=").or_else(|| {
                        token
                            .text
                            .strip_prefix(chdir_flag[0])
                            .filter(|v| !v.is_empty())
                    })
                };
                if let Some(value) = value {
                    let path = paths::expand(value, ctx);
                    // Outside the closed grammar the wrapper may not be the
                    // program it spells, so the directory its payload runs in
                    // is unknown rather than the named one.
                    chdir = Some(if simple {
                        (path.is_absolute() && !value.contains(['$', '`', '*', '?', '~']))
                            .then_some(path)
                    } else {
                        None
                    });
                    idx += 1;
                    continue;
                }
            }
            if name == "env"
                && (token.text.starts_with("--split-string")
                    || (token.text.starts_with('-')
                        && !token.text.starts_with("--")
                        && token.text.contains('S')))
            {
                findings.push(RiskFinding {
                    level: RiskLevel::Confirm,
                    reason: "`env` split-string payload cannot be identified statically".into(),
                    target: None,
                });
                return;
            }
            if token.is_operator || token.text.contains('=') {
                idx += 1;
                continue;
            }
            if token.is_flag() {
                idx += 1;
                // A short flag known to take an argument consumes the next word.
                if wrapper_flag_takes_value(&name, &token.text) && idx < rest.len() {
                    idx += 1;
                }
                continue;
            }
            // A bare number is an operand of the wrapper itself (`timeout 5`),
            // not the program to run.
            if token.text.chars().all(|c| c.is_ascii_digit() || c == '.') {
                idx += 1;
                continue;
            }
            break;
        }
        if (matches!(name.as_str(), "env" | "time" | "exec") && idx == rest.len())
            || (name == "sudo"
                && rest
                    .iter()
                    .all(|word| matches!(word.text.as_str(), "-l" | "-n"))
                && rest.iter().any(|word| word.text == "-l"))
        {
            return;
        }
        tokens = &rest[idx..];
    }
    let moved;
    let ctx = match chdir {
        Some(directory) => {
            moved = RiskContext {
                working_dir: directory,
                ..ctx.clone()
            };
            &moved
        }
        None => ctx,
    };

    let Some(program) = tokens.first() else {
        // A wrapper with nothing recognizable after it hides its payload.
        if let Some(wrapper) = wrapped_by {
            findings.push(RiskFinding {
                level: RiskLevel::Confirm,
                reason: format!(
                    "`{wrapper}` runs another command that could not be \
                     identified statically"
                ),
                target: None,
            });
        }
        return;
    };
    let program_name = program.basename();

    mutations::assess_other_mutations(&program_name, tokens, ctx, findings);

    if program_name == "find" {
        assess_find(tokens, ctx, simple, findings);
        return;
    }

    // A shell invoked with an inline script is opaque to this parser. Assess
    // the script text too, so `sh -c "rm -rf ~"` is not a free pass. The
    // script is shell source, so its own variables and functions count.
    if SHELL_COMMANDS.contains(&program_name.as_str()) {
        for token in tokens.iter().skip(1).filter(|t| !t.is_flag()) {
            shell::collect_findings(&token.text, ctx, findings);
        }
        return;
    }

    let is_destructive = DESTRUCTIVE_COMMANDS.contains(&program_name.as_str());
    let conditional_flags = CONDITIONALLY_DESTRUCTIVE
        .iter()
        .find(|(name, _)| *name == program_name)
        .map(|(_, flags)| *flags);

    if program_name == "git" {
        findings.extend(irreversible_git_finding(tokens));
        findings.extend(push_policy::finding(tokens, ctx));
    }

    let triggered = if is_destructive {
        true
    } else if let Some(flags) = conditional_flags {
        tokens.iter().any(|t| flags.contains(&t.text.as_str()))
    } else {
        false
    };

    if !triggered {
        return;
    }

    let targets: Vec<&Token> = tokens
        .iter()
        .skip(1)
        .filter(|t| !t.is_flag() && !t.is_operator)
        .collect();

    // A destructive command fed by a pipe takes its operands from the previous
    // command's output, which we cannot enumerate. `find ~ -type f | xargs rm`
    // is a real deletion of home contents that neither segment reveals on its
    // own, so escalate rather than trust the visible arguments.
    if triggered && tokens.first().is_some_and(|t| t.receives_pipe) {
        findings.push(RiskFinding {
            level: RiskLevel::Confirm,
            reason: format!(
                "`{program_name}` takes its operands from the preceding pipe, so the set of \
                 affected paths cannot be checked before it runs; list the paths explicitly \
                 instead of piping them in"
            ),
            target: Some(program_name.clone()),
        });
    }

    // A destructive program with no parsable target is more suspicious, not
    // less: we could not see what it would touch.
    if triggered && targets.is_empty() {
        findings.push(RiskFinding {
            level: RiskLevel::Confirm,
            reason: format!(
                "`{program_name}` is destructive but no target token could be read, so its \
                 blast radius is unknown; name the path explicitly so it can be checked"
            ),
            target: Some(program_name.clone()),
        });
        return;
    }

    // Flags belonging to a read-only command are not deletion flags. In
    // particular, the `r` in `find -printf` must not turn a redirect into a
    // recursive deletion.
    let recursive = triggered && tokens.iter().any(|t| t.is_recursive_flag());

    for target in targets {
        // `dd`-style `key=value` operands hide the path from a naive scan.
        let raw = target
            .text
            .split_once('=')
            .filter(|(key, _)| matches!(*key, "of" | "if" | "seek" | "conv"))
            .map(|(_, value)| value)
            .unwrap_or(&target.text);
        let expanded = paths::expand(raw, ctx);
        if let Some(finding) = paths::classify_target(&expanded, raw, recursive, ctx) {
            findings.push(finding);
        }
    }
}

/// Interactive git operations that discard work or rewrite published history.
/// These are irreversible in the same way `rm -rf` is: the blobs are gone, and
/// no later command brings them back.
fn irreversible_git_finding(tokens: &[Token]) -> Option<RiskFinding> {
    let mut args = tokens[1..].iter();
    let subcommand = loop {
        let token = args.next()?;
        if matches!(
            token.text.as_str(),
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env"
        ) {
            args.next()?;
        } else if !token.is_flag() && !token.is_operator {
            break token;
        }
    };
    match subcommand.text.as_str() {
        "reset" if tokens.iter().any(|token| token.text == "--hard") => Some(RiskFinding {
            level: RiskLevel::Confirm,
            reason: "`git reset --hard` discards uncommitted work irreversibly; commit or \
                     stash it first, or reset a narrower path instead"
                .into(),
            target: Some("--hard".into()),
        }),
        "push" => {
            let force = tokens
                .iter()
                .find(|token| is_force_push_token(&token.text))?;
            Some(RiskFinding {
                level: RiskLevel::Confirm,
                reason: format!(
                    "`git push {}` rewrites published history; push a normal ref instead, or \
                     ask the user before forcing",
                    force.text
                ),
                target: Some(force.text.clone()),
            })
        }
        "clean" if !args.next().is_some_and(|token| matches!(token.text.as_str(), "--dry-run" | "-n")) => Some(RiskFinding {
            level: RiskLevel::Confirm,
            reason: "`git clean` can permanently remove untracked files; preview it with \
                     `git clean -n` first, or name the paths explicitly instead"
                .into(),
            target: Some("git clean".into()),
        }),
        "worktree" if args.next().is_some_and(|t| t.text == "remove") && tokens.iter().any(|t| matches!(t.text.as_str(), "--force" | "-f")) => Some(RiskFinding {
            level: RiskLevel::Confirm,
            reason: "`git worktree remove --force` can discard uncommitted work; inspect the worktree first instead".into(),
            target: Some("git worktree remove".into()),
        }),
        "branch" if force_deletes_branch(args.as_slice()) => Some(RiskFinding {
            level: RiskLevel::Confirm,
            reason: "`git branch -D` deletes a branch even when its commits are merged nowhere; \
                     use `git branch -d`, which refuses to drop unmerged work"
                .into(),
            target: Some("git branch -D".into()),
        }),
        "checkout" | "restore" if discards_whole_tree(&subcommand.text, args.as_slice()) => {
            Some(RiskFinding {
                level: RiskLevel::Confirm,
                reason: format!(
                    "`git {} .` discards every uncommitted change in the tree irreversibly; \
                     commit or stash first, or name the files to restore",
                    subcommand.text
                ),
                target: Some(format!("git {} .", subcommand.text)),
            })
        }
        _ => None,
    }
}

/// `branch -D`, or `--delete` combined with `--force` in any spelling.
fn force_deletes_branch(args: &[Token]) -> bool {
    let short = |letter: char| {
        args.iter().any(|t| {
            t.text.starts_with('-') && !t.text.starts_with("--") && t.text[1..].contains(letter)
        })
    };
    let long = |name: &str| args.iter().any(|t| t.text == name);
    short('D') || ((short('d') || long("--delete")) && (short('f') || long("--force")))
}

/// `checkout .` / `checkout -- .` / `restore .` overwrite the whole working
/// tree from the index or a commit. `restore --staged .` alone only unstages.
fn discards_whole_tree(subcommand: &str, args: &[Token]) -> bool {
    let whole_tree = args
        .iter()
        .any(|t| matches!(t.text.as_str(), "." | "./" | ":/"));
    if !whole_tree {
        return false;
    }
    if subcommand == "checkout" {
        return true;
    }
    let has = |names: &[&str]| args.iter().any(|t| names.contains(&t.text.as_str()));
    !has(&["--staged", "-S"]) || has(&["--worktree", "-W"])
}

fn is_force_push_token(text: &str) -> bool {
    matches!(text, "--force" | "--force-if-includes" | "--mirror" | "--delete")
        || (text.starts_with('-') && !text.starts_with("--") && text[1..].contains('f'))
        || text.starts_with("--force-with-lease")
        // `push origin +main` is a forced refspec.
        || (text.starts_with('+') && text.len() > 1)
}

/// Find actions run a separate argv. Search roots are deletion targets only
/// for -delete or a destructive action, not for read-only inspection.
fn assess_find(tokens: &[Token], ctx: &RiskContext, simple: bool, findings: &mut Vec<RiskFinding>) {
    let roots: Vec<_> = tokens
        .iter()
        .skip(1)
        .skip_while(|t| matches!(t.text.as_str(), "-H" | "-L" | "-P" | "--"))
        .take_while(|t| !t.is_flag() && !t.is_operator && !matches!(t.text.as_str(), "!" | "("))
        .filter(|t| !t.is_truncating_redirect_target)
        .collect();
    let classify_roots = |findings: &mut Vec<RiskFinding>| {
        for raw in roots
            .iter()
            .map(|t| t.text.as_str())
            .chain(roots.is_empty().then_some("."))
        {
            let expanded = paths::expand(raw, ctx);
            if let Some(finding) = paths::classify_target(&expanded, raw, true, ctx) {
                findings.push(finding);
            }
        }
    };
    let mut index = 1;
    while index < tokens.len() {
        match tokens[index].text.as_str() {
            "-delete" => {
                classify_roots(findings);
                if tokens
                    .iter()
                    .any(|word| matches!(word.text.as_str(), "-L" | "-follow"))
                {
                    findings.push(RiskFinding {
                        level: RiskLevel::Confirm,
                        reason: "`find -delete` may follow symlinks out of scratch; use physical traversal instead".into(),
                        target: Some("-delete".into()),
                    });
                }
            }
            "-fprint" | "-fprint0" | "-fprintf" | "-fls" => {
                if let Some(target) = tokens.get(index + 1) {
                    if !is_safe_redirect_sink(&target.text) {
                        let expanded = paths::expand(&target.text, ctx);
                        if let Some(finding) =
                            paths::classify_target(&expanded, &target.text, false, ctx)
                        {
                            findings.push(finding);
                        }
                    }
                } else {
                    findings.push(RiskFinding {
                        level: RiskLevel::Confirm,
                        reason: "`find` writes its output to a target that could not be \
                                 identified statically; name the output file explicitly"
                            .into(),
                        target: Some("-fprint".into()),
                    });
                }
                index += if tokens[index].text == "-fprintf" {
                    2
                } else {
                    1
                };
            }
            // These predicates consume literal data, not another action.
            "-name" | "-iname" | "-path" | "-ipath" | "-wholename" | "-iwholename" | "-regex"
            | "-iregex" | "-lname" | "-ilname" | "-printf" => index += 1,
            "-exec" | "-execdir" | "-ok" | "-okdir" => {
                let start = index + 1;
                let end = tokens[start..]
                    .iter()
                    .position(|t| matches!(t.text.as_str(), ";" | "+"))
                    .map(|offset| start + offset)
                    .unwrap_or(tokens.len());
                let payload = &tokens[start..end];
                if !read_only_find_payload(payload) || end == tokens.len() {
                    let mut nested = Vec::new();
                    // `find -exec` runs its payload as a new program, so a
                    // function or alias in this command cannot reach it.
                    assess_segment(payload, ctx, simple, &mut nested);
                    if payload.iter().any(|t| t.text.contains("{}")) {
                        for root in roots
                            .iter()
                            .map(|t| t.text.as_str())
                            .chain(roots.is_empty().then_some("."))
                        {
                            let substituted: Vec<_> = payload
                                .iter()
                                .map(|token| {
                                    let mut token = token.clone();
                                    token.text = token.text.replace("{}", root);
                                    token
                                })
                                .collect();
                            assess_segment(&substituted, ctx, simple, &mut nested);
                        }
                    }
                    findings.extend(nested);
                    let payload_program = payload
                        .first()
                        .map(|token| token.basename())
                        .unwrap_or_default();
                    findings.push(RiskFinding {
                        level: RiskLevel::Confirm,
                        reason: format!(
                            "`find -exec` runs `{payload_program}`, which may modify files, so \
                             the effect cannot be determined statically; use a read-only program \
                             there or list the files explicitly"
                        ),
                        target: Some(payload_program),
                    });
                }
                index = end;
            }
            _ => {}
        }
        index += 1;
    }
}

/// Programs whose only effect is to read their operands and print a
/// description of them. A `find -exec` running one of these inspects the search
/// roots instead of modifying them, so walking even a protected root
/// (`~/.ssh`, `/`) stays harmless.
///
/// Anything that can write, rename or execute is deliberately absent: `rm`,
/// `mv`, `cp`, `chmod`, `tee`, `xargs`, `sh`, and any unknown program.
const READ_ONLY_FIND_PAYLOADS: &[&str] = &[
    "cat",
    "readlink",
    "stat",
    "wc",
    "head",
    "tail",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "jq",
    "ls",
    "file",
    "du",
    "md5",
    "md5sum",
    "shasum",
    "sha256sum",
    "b3sum",
    "basename",
    "dirname",
    "echo",
    "printf",
    "test",
    "[",
];

/// Options that turn an otherwise read-only program into something that writes
/// or executes, so the program cannot be trusted as a `find` payload.
fn find_payload_option_escapes(program: &str, args: &[&str]) -> bool {
    match program {
        // `rg --pre COMMAND` runs a program for every file it searches.
        "rg" => args
            .iter()
            .any(|arg| *arg == "--pre" || arg.starts_with("--pre=")),
        // `file -C` compiles the magic database in place. Short options may be
        // bundled (`-bC`), and `--compile` is the long spelling.
        "file" => args.iter().any(|arg| {
            *arg == "--compile"
                || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('C'))
        }),
        _ => false,
    }
}

fn read_only_find_payload(tokens: &[Token]) -> bool {
    let Some(program) = tokens.first() else {
        return false;
    };
    let args: Vec<_> = tokens.iter().skip(1).map(|t| t.text.as_str()).collect();
    let program = program.basename();
    // Sed can execute commands or write files even without -i. Recognize only
    // simple print scripts rather than guessing about arbitrary code.
    if program == "sed" {
        let script_index = if args.first() == Some(&"-n") { 1 } else { 0 };
        let Some(script) = args.get(script_index) else {
            return false;
        };
        return script.ends_with('p')
            && script[..script.len() - 1]
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, ',' | '$'))
            && args[script_index + 1..]
                .iter()
                .all(|arg| !arg.starts_with('-'));
    }
    READ_ONLY_FIND_PAYLOADS.contains(&program.as_str())
        && !find_payload_option_escapes(&program, &args)
}

/// Conventional bit buckets are safe *redirect* destinations. They remain
/// protected when explicitly passed to a destructive command such as `rm`.
fn is_safe_redirect_sink(raw: &str) -> bool {
    matches!(raw, "/dev/null" | "/dev/stdout" | "/dev/stderr" | "NUL")
}

#[cfg(test)]
#[path = "assess_tests.rs"]
mod assess_tests;
