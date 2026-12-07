//! Enforcement of the owner's push policy by git itself.
//!
//! Parsing a command to guess where `git push` will go cannot be made sound:
//! `pushurl`, `insteadOf`, aliases, `GIT_DIR`, `--config-env` and git's own
//! default-remote rules all change the answer after the text is read. So every
//! tool process starts with a `pre-push` hook injected through git's
//! environment configuration (`GIT_CONFIG_COUNT`), git hands that hook the URL
//! it is really about to push to, and the hook asks the policy.
//!
//! Threat model: this prevents mistakes by a cooperating agent. An agent that
//! deliberately unsets the injected environment or runs git with its own
//! `core.hooksPath` is out of scope. The command gate refuses the plain
//! spellings (`--no-verify`, `-c core.hooksPath=...`) as a courtesy.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use jcode_command_risk::GitPushPolicy;

/// The flag file whose existence freezes every push.
pub const PUSH_FREEZE_FILE: &str = "push-freeze";
/// Argument that turns the jcode binary into the hook.
pub const ARG: &str = "__git-hook";

const HOOK_BIN_ENV: &str = "JCODE_GIT_HOOK_BIN";
const ORIGINAL_COUNT_ENV: &str = "JCODE_GIT_HOOK_ORIG_COUNT";
const HOOK_DIR: &str = "git-hooks";
/// Every shim runs the jcode binary with its own hook name.
const HOOK_SCRIPT: &str = "#!/bin/sh\n[ -n \"$JCODE_GIT_HOOK_BIN\" ] || exit 0\nexec \"$JCODE_GIT_HOOK_BIN\" __git-hook \"${0##*/}\" \"$@\"\n";
/// Git hooks. `core.hooksPath` replaces the whole hooks directory, so each
/// one gets a shim that chains to the repository's own hook of that name.
const HOOK_NAMES: &[&str] = &[
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "pre-commit",
    "pre-merge-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "pre-rebase",
    "post-checkout",
    "post-merge",
    "pre-push",
    "pre-auto-gc",
    "post-rewrite",
    "reference-transaction",
    "push-to-checkout",
    "post-index-change",
    "sendemail-validate",
    "pre-receive",
    "update",
    "post-receive",
    "post-update",
    "proc-receive",
];

/// The owner's push rules: `[safety] git_push_allowed_remotes`, and a freeze
/// while `$JCODE_HOME/push-freeze` exists.
pub fn policy() -> GitPushPolicy {
    GitPushPolicy {
        allowed_remotes: crate::config::config()
            .safety
            .git_push_allowed_remotes
            .clone(),
        freeze: match crate::storage::jcode_dir() {
            Ok(home) => Some(home.join(PUSH_FREEZE_FILE)),
            Err(_) => None,
        },
    }
}

/// Files a tool process must not delete or overwrite: the freeze flag, the
/// injected hook and the daemon's budget ledger. The bash gate refuses the
/// plain spellings; a deliberate bypass is out of scope, as for the hook.
pub fn guarded_files() -> Vec<PathBuf> {
    let Ok(home) = crate::storage::jcode_dir() else {
        return Vec::new();
    };
    let ledger = home.join(jcode_base::worker_budget::LEDGER_FILENAME);
    let mut files = vec![
        home.join(PUSH_FREEZE_FILE),
        home.join(HOOK_DIR).join("pre-push"),
    ];
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = ledger.clone().into_os_string();
        name.push(suffix);
        files.push(PathBuf::from(name));
    }
    files.push(ledger);
    files
}

/// The session's environment plus the hook environment, for one tool process.
pub fn session_env(session_id: &str) -> std::collections::HashMap<String, String> {
    let mut environment_pairs = crate::session_env::session_env(session_id);
    // Settings the session itself supplies come first; the hook is appended.
    let session_count = environment_pairs
        .get("GIT_CONFIG_COUNT")
        .map(|count| count.parse().unwrap_or(0));
    environment_pairs.extend(environment_after(session_count));
    environment_pairs
}

/// Environment for a tool process so that any `git push` runs the hook.
/// Empty when the hook cannot be installed, in which case the command gate's
/// literal checks are all that remains.
pub fn environment() -> Vec<(String, String)> {
    environment_after(None)
}

fn environment_after(session_count: Option<usize>) -> Vec<(String, String)> {
    build_environment(session_count).unwrap_or_else(|error| {
        crate::logging::warn(&format!("git push hook not injected: {error:#}"));
        Vec::new()
    })
}

fn build_environment(session_count: Option<usize>) -> anyhow::Result<Vec<(String, String)>> {
    let dir = install_script(&crate::storage::jcode_dir()?)?;
    let binary = std::env::current_exe()?;
    // A nested jcode inherits an injected environment: keep the first count so
    // the hook's own restore never points back at itself.
    let original: usize = session_count.unwrap_or_else(|| {
        jcode_env::var(ORIGINAL_COUNT_ENV)
            .or_else(|_| jcode_env::var("GIT_CONFIG_COUNT"))
            .map_or(0, |count| count.parse().unwrap_or(0))
    });
    let mut pairs: Vec<(String, String)> = policy()
        .to_env()
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    pairs.extend([
        (HOOK_BIN_ENV.into(), binary.display().to_string()),
        (ORIGINAL_COUNT_ENV.into(), original.to_string()),
        ("GIT_CONFIG_COUNT".into(), (original + 1).to_string()),
        (
            format!("GIT_CONFIG_KEY_{original}"),
            "core.hooksPath".into(),
        ),
        (
            format!("GIT_CONFIG_VALUE_{original}"),
            dir.display().to_string(),
        ),
    ]);
    Ok(pairs)
}

/// Write the shims when they are missing or stale; return their directory.
fn install_script(home: &Path) -> anyhow::Result<PathBuf> {
    let dir = home.join(HOOK_DIR);
    if std::fs::read_to_string(dir.join("pre-push")).is_ok_and(|current| current == HOOK_SCRIPT)
        && HOOK_NAMES.iter().all(|name| dir.join(name).is_file())
    {
        return Ok(dir);
    }
    std::fs::create_dir_all(&dir)?;
    for name in HOOK_NAMES {
        let script = dir.join(name);
        std::fs::write(&script, HOOK_SCRIPT)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(dir)
}

/// The hook itself: `__git-hook <name> <hook args...>`. Only `pre-push`
/// consults the policy; git hands it `<remote> <url>`, once per destination.
/// Returns the process exit code.
pub fn run(args: Vec<OsString>) -> i32 {
    let text = |index: usize| {
        args.get(index)
            .map(|arg| arg.to_string_lossy().into_owned())
    };
    let Some(name) = text(0) else {
        return 0;
    };
    if name == "pre-push"
        && let Some(reason) =
            GitPushPolicy::from_env().refusal(text(1).as_deref(), text(2).as_deref())
    {
        eprintln!("error: This push is blocked and cannot be confirmed.\n\n- {reason}");
        return 1;
    }
    chain_repository_hook(&name, &args[1.min(args.len())..])
}

/// Whether git would run `path` as a hook: a file with an execute bit.
fn is_runnable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Injecting `core.hooksPath` hides the repository's own hooks, so run the one
/// of this name here with the configuration git would have used without the
/// injection. Git ignores a hook that is not executable, and so does this.
/// Stdin and stdout pass straight through.
fn chain_repository_hook(name: &str, args: &[OsString]) -> i32 {
    let original: usize =
        jcode_env::var(ORIGINAL_COUNT_ENV).map_or(0, |count| count.parse().unwrap_or(0));
    let restore = |command: &mut Command| {
        command.env_remove(format!("GIT_CONFIG_KEY_{original}"));
        command.env_remove(format!("GIT_CONFIG_VALUE_{original}"));
        if original == 0 {
            command.env_remove("GIT_CONFIG_COUNT");
        } else {
            command.env("GIT_CONFIG_COUNT", original.to_string());
        }
        command.env_remove(HOOK_BIN_ENV);
    };
    let mut locate = Command::new("git");
    locate.args(["rev-parse", "--git-path", &format!("hooks/{name}")]);
    restore(&mut locate);
    let output = match locate.stderr(Stdio::null()).output() {
        Ok(output) => output,
        Err(error) => {
            eprintln!("error: could not look for the repository {name} hook: {error}");
            return 1;
        }
    };
    let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    if !output.status.success() || !is_runnable(&path) {
        return 0;
    }
    let mut hook = Command::new(&path);
    hook.args(args);
    restore(&mut hook);
    let mut status = hook.status();
    // Git runs an executable hook that has no shebang through the shell.
    if status
        .as_ref()
        .is_err_and(|error| error.raw_os_error() == Some(8))
    {
        let mut shell = Command::new("sh");
        shell.arg(&path).args(args);
        restore(&mut shell);
        status = shell.status();
    }
    match status {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!(
                "error: could not run the repository {name} hook {}: {error}",
                path.display()
            );
            1
        }
    }
}
