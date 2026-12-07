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
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use jcode_command_risk::GitPushPolicy;

/// The flag file whose existence freezes every push.
pub const PUSH_FREEZE_FILE: &str = "push-freeze";
/// Argument that turns the jcode binary into the hook.
pub const ARG: &str = "__git-pre-push";

const HOOK_BIN_ENV: &str = "JCODE_GIT_HOOK_BIN";
const ORIGINAL_COUNT_ENV: &str = "JCODE_GIT_HOOK_ORIG_COUNT";
const HOOK_DIR: &str = "git-hooks";
const HOOK_SCRIPT: &str = "#!/bin/sh\n[ -n \"$JCODE_GIT_HOOK_BIN\" ] || exit 0\nexec \"$JCODE_GIT_HOOK_BIN\" __git-pre-push \"$@\"\n";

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

/// `session_environment` plus the hook environment, for one tool process.
pub fn inject(
    mut session_environment: std::collections::HashMap<String, String>,
) -> std::collections::HashMap<String, String> {
    session_environment.extend(environment());
    session_environment
}

/// Environment for a tool process so that any `git push` runs the hook.
/// Empty when the hook cannot be installed, in which case the command gate's
/// literal checks are all that remains.
pub fn environment() -> Vec<(String, String)> {
    build_environment().unwrap_or_else(|error| {
        crate::logging::warn(&format!("git push hook not injected: {error:#}"));
        Vec::new()
    })
}

fn build_environment() -> anyhow::Result<Vec<(String, String)>> {
    let dir = install_script(&crate::storage::jcode_dir()?)?;
    let binary = std::env::current_exe()?;
    // A nested jcode inherits an injected environment: keep the first count so
    // the hook's own restore never points back at itself.
    let original: usize = std::env::var(ORIGINAL_COUNT_ENV)
        .or_else(|_| std::env::var("GIT_CONFIG_COUNT"))
        .map_or(0, |count| count.parse().unwrap_or(0));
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

/// Write the hook script when it is missing or stale; return its directory.
fn install_script(home: &Path) -> anyhow::Result<PathBuf> {
    let dir = home.join(HOOK_DIR);
    let script = dir.join("pre-push");
    if std::fs::read_to_string(&script).is_ok_and(|current| current == HOOK_SCRIPT) {
        return Ok(dir);
    }
    std::fs::create_dir_all(&dir)?;
    std::fs::write(&script, HOOK_SCRIPT)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(dir)
}

/// The hook itself. git runs `pre-push <remote> <url>` with the refs on
/// stdin, once per destination URL. Returns the process exit code.
pub fn run(args: Vec<OsString>) -> i32 {
    let text = |index: usize| {
        args.get(index)
            .map(|arg| arg.to_string_lossy().into_owned())
    };
    let (remote, url) = (text(0), text(1));
    if let Some(reason) = GitPushPolicy::from_env().refusal(remote.as_deref(), url.as_deref()) {
        eprintln!("error: This push is blocked and cannot be confirmed.\n\n- {reason}");
        return 1;
    }
    let mut refs = Vec::new();
    if let Err(error) = std::io::stdin().read_to_end(&mut refs) {
        eprintln!("error: could not read the pushed refs: {error}");
        return 1;
    }
    chain_repository_hook(&args, &refs)
}

/// Injecting `core.hooksPath` hides the repository's own `pre-push`, so run it
/// here with the configuration git would have used without the injection.
fn chain_repository_hook(args: &[OsString], refs: &[u8]) -> i32 {
    let original: usize =
        std::env::var(ORIGINAL_COUNT_ENV).map_or(0, |count| count.parse().unwrap_or(0));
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
    locate.args(["rev-parse", "--git-path", "hooks/pre-push"]);
    restore(&mut locate);
    let output = match locate.stderr(Stdio::null()).output() {
        Ok(output) => output,
        Err(error) => {
            eprintln!("error: could not look for the repository pre-push hook: {error}");
            return 1;
        }
    };
    let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    if !output.status.success() || !path.is_file() {
        return 0;
    }
    let mut hook = Command::new(&path);
    hook.args(args).stdin(Stdio::piped());
    restore(&mut hook);
    let Ok(mut child) = hook.spawn() else {
        eprintln!(
            "error: could not run the repository pre-push hook {}",
            path.display()
        );
        return 1;
    };
    if let Some(mut stdin) = child.stdin.take()
        && let Err(error) = stdin.write_all(refs)
    {
        eprintln!("error: could not pass the pushed refs to the repository hook: {error}");
        return 1;
    }
    child.wait().map_or(1, |status| status.code().unwrap_or(1))
}
