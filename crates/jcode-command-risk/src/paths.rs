//! Path classification: the safety-critical core.
//!
//! Correctness here matters more than anywhere else in the crate, because the
//! catastrophic tier is the one protection that cannot be talked around. It is
//! therefore written to be **absolute and simple**: a small set of paths that
//! may never be recursively destroyed, compared after normalization, with no
//! dependence on correctly understanding the surrounding command.

use super::{RiskContext, RiskFinding, RiskLevel};
use std::path::{Component, Path, PathBuf};

/// Credential stores. Protected *recursively*: destroying a single private key
/// inside `~/.ssh` is as damaging as destroying the directory, so containment
/// matters here and exact-match alone would leave an obvious hole.
const PROTECTED_CREDENTIAL_SUBPATHS: &[&str] = &[".ssh", ".gnupg", ".aws", ".kube", ".docker"];

/// Directories whose *wholesale* destruction is unacceptable, but whose
/// individual files are legitimately edited and removed all the time. Matched
/// exactly, so `~/.config` is protected while `~/.config/app/stale.toml` is not.
const PROTECTED_HOME_SUBPATHS: &[&str] = &[
    ".config",
    ".jcode",
    // The transcript store: deleting it loses every conversation record.
    ".jcode/sessions",
    ".claude",
    ".local",
    ".local/share",
    "Documents",
    "Desktop",
];

/// Absolute system paths that must never be recursively destroyed.
const PROTECTED_SYSTEM_PATHS: &[&str] = &[
    "/",
    "/bin",
    "/boot",
    "/dev",
    "/etc",
    "/lib",
    "/lib64",
    "/opt",
    "/proc",
    "/root",
    "/sbin",
    "/srv",
    "/sys",
    "/usr",
    "/var",
    "/Applications",
    "/System",
    "/Library",
    "/Users",
    "/home",
];

/// System paths where the *contents* are as critical as the directory itself,
/// so deleting a single file inside them is also unacceptable.
const SYSTEM_PATHS_PROTECTED_RECURSIVELY: &[&str] = &[
    "/bin", "/boot", "/dev", "/etc", "/lib", "/lib64", "/proc", "/sbin", "/sys", "/usr",
    "/var/lib", "/System", "/Library",
];

/// The set of paths this policy protects, exposed for testing and docs.
pub struct ProtectedPaths;

impl ProtectedPaths {
    pub fn home_subpaths() -> &'static [&'static str] {
        PROTECTED_HOME_SUBPATHS
    }
    pub fn credential_subpaths() -> &'static [&'static str] {
        PROTECTED_CREDENTIAL_SUBPATHS
    }
    pub fn system_paths() -> &'static [&'static str] {
        PROTECTED_SYSTEM_PATHS
    }
    pub fn recursive_system_paths() -> &'static [&'static str] {
        SYSTEM_PATHS_PROTECTED_RECURSIVELY
    }
}

/// Resolve `~`, `$HOME`, and relative paths into something comparable.
///
/// This is lexical only: it never touches the filesystem, so it is safe to call
/// on paths that do not exist and cannot be slowed down by a hostile argument.
pub fn expand(raw: &str, ctx: &RiskContext) -> PathBuf {
    let path = unnormalized(raw, ctx);
    // Never normalize unresolved substitutions away (e.g. `$UNKNOWN/..`).
    if path.is_absolute() && !path.as_os_str().to_string_lossy().contains(['$', '`']) {
        normalize(&path)
    } else {
        path
    }
}

fn unnormalized(raw: &str, ctx: &RiskContext) -> PathBuf {
    let text = expand_known_prefix(raw, ctx);
    let path = PathBuf::from(text);
    if !path.is_absolute()
        && !path.as_os_str().to_string_lossy().contains(['$', '`'])
        && let Some(cwd) = &ctx.working_dir
    {
        cwd.join(path)
    } else {
        path
    }
}

/// Expand only complete, known leading variables. Prefix lookalikes such as
/// `$HOME_BACKUP` and shell parameter operators remain unresolved.
fn expand_known_prefix(raw: &str, ctx: &RiskContext) -> String {
    for (name, value) in [
        ("HOME", &ctx.home_dir),
        ("JCODE_SCRATCH_DIR", &ctx.scratch_dir),
        ("TMPDIR", &ctx.temp_dir),
    ] {
        let Some(value) = value else { continue };
        for prefix in [format!("${name}"), format!("${{{name}}}")] {
            if let Some(rest) = raw.strip_prefix(&prefix)
                && (rest.is_empty() || rest.starts_with('/'))
            {
                return format!("{}{rest}", value.display());
            }
        }
    }
    if let Some(home) = &ctx.home_dir {
        if raw == "~" {
            return home.display().to_string();
        }
        if let Some(rest) = raw.strip_prefix("~/") {
            return format!("{}/{rest}", home.display());
        }
    }
    raw.to_string()
}

/// Lexically remove `.` and `..` so `/home/u/../..` is seen as `/`.
///
/// Without this, `rm -rf ~/../..` would walk straight past the protected-path
/// check. Note this is intentionally *not* symlink-aware; see the crate docs on
/// defense in depth.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        return PathBuf::from("/");
    }
    out
}

/// Whether destroying this path is categorically unacceptable.
///
/// Exposed separately because this is the single most important predicate in
/// the crate and deserves to be testable in isolation.
pub fn is_catastrophic_target(path: &Path, ctx: &RiskContext) -> bool {
    let path = normalize(path);

    // Exact system roots, plus anything inside the ones whose contents are as
    // unrecoverable as the directory itself (`/etc/passwd`). `/home` and
    // `/Users` are deliberately not recursive: a user's own project lives
    // under them, and the home directory itself is handled below.
    if PROTECTED_SYSTEM_PATHS.iter().any(|p| path == Path::new(p)) {
        return true;
    }
    if SYSTEM_PATHS_PROTECTED_RECURSIVELY
        .iter()
        .any(|p| path.starts_with(p))
    {
        return true;
    }

    let Some(home) = &ctx.home_dir else {
        return false;
    };
    let home = normalize(home);

    // The home directory itself.
    if path == home {
        return true;
    }
    // Credential stores, including anything inside them.
    if PROTECTED_CREDENTIAL_SUBPATHS
        .iter()
        .any(|sub| path.starts_with(home.join(sub)))
    {
        return true;
    }
    // Config and document roots, but not their individual files.
    PROTECTED_HOME_SUBPATHS
        .iter()
        .any(|sub| path == home.join(sub))
}

/// Classify one resolved target, returning a finding when it is notable.
pub fn classify_target(
    expanded: &Path,
    raw: &str,
    recursive: bool,
    ctx: &RiskContext,
) -> Option<RiskFinding> {
    let runtime = crate::word_ops::RUNTIME_LEAF;
    if raw.contains(runtime) {
        let pattern = raw.replace(runtime, "*");
        if let Some((parent, leaf)) = raw.rsplit_once('/')
            && !parent.contains(['$', '`', '*', '?', '[', '{'])
            && leaf.contains(runtime)
            && !matches!(leaf.replace(runtime, "").as_str(), "" | "." | "..")
            && unnormalized(&pattern, ctx)
                .parent()
                .is_some_and(|parent| is_physical_root(parent, ctx))
        {
            return classify_target(&expand(&pattern, ctx), &pattern, recursive, ctx);
        }
        return Some(RiskFinding {
            level: RiskLevel::Confirm,
            reason: format!(
                "`{pattern}` contains a path component computed at runtime; name a literal target instead"
            ),
            target: Some(pattern),
        });
    }
    // `~name` is another user's home; `~+`/`~-` are the directory stack.
    // This gate expands only `~` and `~/`, so treating the word as a path
    // under the working directory would name a harmless path while the shell
    // expands it to a home directory.
    if raw.starts_with('~') && raw != "~" && !raw.starts_with("~/") {
        return Some(RiskFinding {
            level: RiskLevel::Confirm,
            reason: format!(
                "`{raw}` names another user's home or a directory-stack entry, which this \
                 gate cannot resolve; write the literal path instead"
            ),
            target: Some(raw.to_string()),
        });
    }
    if ctx.working_dir.is_none() && expanded.is_relative() {
        return Some(RiskFinding {
            level: RiskLevel::Confirm,
            reason: format!("the working directory for `{raw}` could not be determined"),
            target: Some(raw.to_string()),
        });
    }
    if ctx.protected_files.iter().any(|file| file == expanded) {
        return Some(RiskFinding {
            level: RiskLevel::Catastrophic,
            reason: format!(
                "`{}` is guarded by jcode and must not be changed by an agent; ask the user \
                 to change it",
                expanded.display()
            ),
            target: Some(expanded.display().to_string()),
        });
    }
    let disposable = disposable_containment(&unnormalized(raw, ctx), ctx);
    if disposable == Some(false) && !is_catastrophic_target(expanded, ctx) {
        return Some(RiskFinding {
            level: RiskLevel::Confirm,
            reason: format!(
                "`{raw}` could escape its temporary directory; use a literal path within that directory instead"
            ),
            target: Some(raw.to_string()),
        });
    }
    // Glob and variable expansion we did not perform: we cannot know the
    // footprint, so escalate rather than guess.
    if (raw.contains('*') || raw.contains('?'))
        && !expand_known_prefix(raw, ctx).contains(['$', '`'])
    {
        // A bare `/*` or `~/*` is catastrophic in effect even though no single
        // resolved path is protected.
        if let Some(parent_of_glob) = expanded.parent()
            && is_catastrophic_target(parent_of_glob, ctx)
            && expanded.file_name().is_some_and(|n| n == "*")
        {
            return Some(RiskFinding {
                level: RiskLevel::Catastrophic,
                reason: format!(
                    "`{raw}` would destroy the entire contents of a protected directory; \
                     name a narrower path instead"
                ),
                target: Some(raw.to_string()),
            });
        }
        // A glob in a filename cannot escape its concrete parent directory.
        // Keep wildcard directory components conservative because their parent
        // is not the actual expansion boundary (`/home/u/*/node_modules`).
        if let Some(parent) = expanded.parent()
            && !parent.to_string_lossy().contains(['*', '?'])
            && ((disposable_containment(parent, ctx) == Some(true)
                && (!recursive || !deletes_checkout_source(&parent.join("*"), ctx)))
                || (ctx
                    .working_dir
                    .as_ref()
                    .is_some_and(|cwd| parent.starts_with(normalize(cwd)))
                    && (!recursive || !deletes_checkout_source(&parent.join("*"), ctx))))
            && std::fs::read_dir(parent).map_or_else(
                |error| error.kind() == std::io::ErrorKind::NotFound,
                |mut entries| {
                    entries.all(|entry| {
                        entry
                            .and_then(|entry| entry.file_type())
                            .is_ok_and(|kind| !kind.is_symlink())
                    })
                },
            )
        {
            return Some(RiskFinding {
                level: RiskLevel::Low,
                reason: format!("`{raw}` is a glob bounded to a working or temporary directory"),
                target: Some(raw.to_string()),
            });
        }
        return Some(RiskFinding {
            level: RiskLevel::Confirm,
            reason: format!(
                "`{raw}` contains a glob, so the exact set of affected files is not known \
                 before execution; list the paths explicitly or use a literal path instead"
            ),
            target: Some(raw.to_string()),
        });
    }

    // Check the resolved path first: `$HOME` expands to a protected path and
    // must be denied outright, not merely queried. Only genuinely unresolvable
    // substitutions fall through to the Confirm tier below.
    if is_catastrophic_target(expanded, ctx) {
        return Some(RiskFinding {
            level: RiskLevel::Catastrophic,
            reason: format!(
                "`{raw}` resolves to `{}`, a protected system or home path that must never be \
                 destroyed; target a narrower path instead",
                expanded.display()
            ),
            target: Some(expanded.display().to_string()),
        });
    }

    // Deleting a repository's object store loses committed history that no
    // working-tree copy can restore.
    if recursive && expanded.file_name().is_some_and(|name| name == ".git") {
        return Some(RiskFinding {
            level: RiskLevel::Confirm,
            reason: format!(
                "`{raw}` deletes a repository's `.git` directory, discarding its committed \
                 history; delete the working tree instead, or clean tracked files with git"
            ),
            target: Some(expanded.display().to_string()),
        });
    }

    if expand_known_prefix(raw, ctx).contains(['$', '`']) {
        if raw.contains(crate::vars::ONE_BRANCH) {
            return Some(RiskFinding {
                level: RiskLevel::Confirm,
                reason: format!(
                    "`{raw}` uses a variable assigned only when an earlier `&&`, `||` or loop \
                     step runs; otherwise it keeps a value from the environment. Assign it \
                     unconditionally instead, for example `cd DIR || exit 1; VAR=...`"
                ),
                target: Some(raw.to_string()),
            });
        }
        return Some(RiskFinding {
            level: RiskLevel::Confirm,
            reason: format!(
                "`{raw}` is computed at runtime (variable or command substitution), so its \
                 value cannot be checked in advance; use a literal path, or write under \
                 $JCODE_SCRATCH_DIR instead"
            ),
            target: Some(raw.to_string()),
        });
    }

    // Raw device nodes are never a safe write target.
    if expanded.starts_with("/dev")
        && !expanded.starts_with("/dev/null")
        && !expanded.starts_with("/dev/stdout")
        && !expanded.starts_with("/dev/stderr")
    {
        return Some(RiskFinding {
            level: RiskLevel::Catastrophic,
            reason: format!(
                "`{raw}` writes directly to a device node, which can destroy a filesystem or \
                 disk; write to a regular file instead"
            ),
            target: Some(expanded.display().to_string()),
        });
    }

    let inside_cwd = ctx
        .working_dir
        .as_ref()
        .is_some_and(|cwd| expanded.starts_with(normalize(cwd)));

    // Committed history can be recovered elsewhere, tracked source and
    // uncommitted work cannot. Build output inside the checkout can.
    if recursive && deletes_checkout_source(expanded, ctx) {
        return Some(RiskFinding {
            level: RiskLevel::Confirm,
            reason: format!(
                "`{raw}` would delete part of a Git checkout, which may hold tracked source or \
                 uncommitted work; delete its build output or a narrower target instead"
            ),
            target: Some(expanded.display().to_string()),
        });
    }

    if disposable == Some(true) && !is_shared_temp_root(expanded) {
        return None;
    }
    // A shared temporary root holds other sessions' and programs' files.
    if recursive && is_shared_temp_root(expanded) {
        return Some(RiskFinding {
            level: RiskLevel::Confirm,
            reason: format!(
                "`{raw}` would delete the whole shared temporary directory; delete a directory \
                 inside it instead"
            ),
            target: Some(expanded.display().to_string()),
        });
    }
    if inside_cwd {
        // The routine case: an agent tidying up its own workspace.
        return recursive.then(|| RiskFinding {
            level: RiskLevel::Low,
            reason: "recursive delete inside the working directory".to_string(),
            target: Some(expanded.display().to_string()),
        });
    }

    // A concrete path being outside the workspace is not, by itself, a reason
    // to interrupt the agent. Protected home/system paths and unknown targets
    // have already returned above. Keep this as Low so the operation remains
    // visible in risk logs without requiring a justification retry.
    Some(RiskFinding {
        level: RiskLevel::Low,
        reason: format!(
            "`{raw}` is a concrete path outside the working directory: {}",
            expanded.display()
        ),
        target: Some(expanded.display().to_string()),
    })
}

fn contains_checkout(target: &Path, ctx: &RiskContext) -> bool {
    if target.ancestors().any(has_git_marker) {
        return true;
    }
    ctx.working_dir.as_deref().is_some_and(|cwd| {
        cwd.ancestors()
            .take_while(|ancestor| ancestor.starts_with(target))
            .any(has_git_marker)
    })
}

fn has_git_marker(directory: &Path) -> bool {
    std::fs::symlink_metadata(directory.join(".git")).is_ok()
}

/// Whether a recursive delete of `target` reaches into a Git checkout beyond
/// its build output: the checkout itself, a parent of it, or a source path.
fn deletes_checkout_source(target: &Path, ctx: &RiskContext) -> bool {
    if !contains_checkout(target, ctx) {
        return false;
    }
    if has_git_marker(target) {
        return true;
    }
    let Some(root) = target.ancestors().skip(1).find(|dir| has_git_marker(dir)) else {
        // The target is itself a checkout or contains one.
        return true;
    };
    !crate::checkout::is_build_output(root, target)
}

fn is_shared_temp_root(path: &Path) -> bool {
    SYSTEM_TEMP_ROOTS.iter().any(|name| path == Path::new(name))
}

pub(crate) fn disposable_escape(word: &str, ctx: &RiskContext) -> bool {
    disposable_containment(&unnormalized(word, ctx), ctx) == Some(false)
}

fn disposable_containment(path: &Path, ctx: &RiskContext) -> Option<bool> {
    let conventional = ctx
        .home_dir
        .as_ref()
        .map(|home| home.join(".jcode/scratch"));
    let worktree_target = ctx.home_dir.as_ref().and_then(|home| {
        let base = home.join(".jcode/wt");
        let mut relative = path.strip_prefix(&base).ok()?.components();
        let Component::Normal(worktree) = relative.next()? else {
            return None;
        };
        (relative.next()? == Component::Normal("target".as_ref()))
            .then(|| base.join(worktree).join("target"))
    });
    let root = [
        ctx.temp_dir.as_deref(),
        ctx.scratch_dir.as_deref(),
        conventional.as_deref(),
        worktree_target.as_deref(),
    ]
    .into_iter()
    .flatten()
    .chain(SYSTEM_TEMP_ROOTS.iter().map(Path::new))
    .filter(|root| root.is_absolute() && path.starts_with(root))
    .max_by_key(|root| root.components().count())?;
    if is_catastrophic_target(root, ctx)
        || ctx
            .working_dir
            .as_ref()
            .is_some_and(|cwd| cwd == root && cwd.join(".git").exists())
    {
        return Some(false);
    }
    let relative = path.strip_prefix(root).ok()?;
    if !is_physical_root(root, ctx) {
        return Some(false);
    }
    let mut resolved = root.to_path_buf();
    for component in relative.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if resolved != root => {
                resolved.pop();
            }
            Component::Normal(part) => {
                resolved.push(part);
                match std::fs::symlink_metadata(&resolved) {
                    Ok(meta) if meta.file_type().is_symlink() => return Some(false),
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Some(false);
                    }
                    _ => {}
                }
            }
            _ => return Some(false),
        }
    }
    Some(true)
}

fn is_physical_root(root: &Path, ctx: &RiskContext) -> bool {
    root.ancestors()
        .all(|part| match std::fs::symlink_metadata(part) {
            Ok(meta) if meta.file_type().is_symlink() => {
                #[cfg(target_os = "macos")]
                if let Some(expected) = match part.to_str() {
                    Some("/tmp") => Some(Path::new("/private/tmp")),
                    Some("/var") => Some(Path::new("/private/var")),
                    Some("/home") => Some(Path::new("/System/Volumes/Data/home")),
                    _ => None,
                } {
                    return std::fs::canonicalize(part).ok().as_deref() == Some(expected);
                }
                ctx.home_dir.as_deref() == Some(part)
                    && root.starts_with(part.join(".jcode/scratch"))
            }
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
            _ => true,
        })
}

const SYSTEM_TEMP_ROOTS: &[&str] = &[
    "/tmp",
    "/var/tmp",
    "/private/tmp",
    "/var/folders",
    "/private/var/folders",
];

#[cfg(test)]
#[path = "paths_tests.rs"]
mod paths_tests;
