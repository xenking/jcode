//! The owner's `git push` policy: an allow list of remotes and a freeze.
//!
//! Unlike the rest of this crate, which asks whether a command destroys data,
//! this is a hard rule the owner set. A push to a remote outside the list, or
//! any push while the freeze flag exists, is denied, and no justification
//! unlocks it.
//!
//! The repository a push runs in comes from the assessor's own directory
//! tracking (`cd DIR && git push`, `git -C DIR push`), so quoted and
//! same-command variable spellings resolve like the shell resolves them. The
//! remote is read from the command when it is spelled out, and otherwise git
//! is asked in that directory, exactly as `git push` itself would decide it.
//! Anything that still cannot be resolved is refused, because the rule cannot
//! be checked.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{RiskContext, RiskFinding, RiskLevel, Token, paths};

/// The owner's push rules. The default restricts nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitPushPolicy {
    /// Remote patterns a push may target, such as `github.com/owner/*`. Empty
    /// allows every remote. See [`GitPushPolicy::allows`] for the matching.
    pub allowed_remotes: Vec<String>,
    /// The freeze flag file, set only while it exists. Every push is refused.
    pub freeze: Option<PathBuf>,
}

impl GitPushPolicy {
    fn restricts(&self) -> bool {
        self.freeze.is_some() || !self.allowed_remotes.is_empty()
    }

    /// Whether `url` matches an allowed pattern.
    ///
    /// Both sides are reduced to `host/path` first: the scheme, user, port
    /// and a trailing `.git` are dropped, and scp-style `host:path` becomes
    /// `host/path`. So `github.com/owner/*` matches the HTTPS, SSH and scp
    /// spellings of every repository of `owner`. `*` matches any run of
    /// characters and the comparison ignores case. A local path is matched as
    /// the path itself.
    pub fn allows(&self, url: &str) -> bool {
        let url = normalize_remote(url);
        self.allowed_remotes
            .iter()
            .any(|pattern| glob_matches(&normalize_remote(pattern), &url))
    }
}

/// The finding for one `git` invocation, when the policy refuses it.
pub(crate) fn finding(tokens: &[Token], ctx: &RiskContext) -> Option<RiskFinding> {
    let policy = &ctx.git_push;
    if !policy.restricts() {
        return None;
    }
    let push = Push::parse(tokens, ctx)?;
    if let Some(flag) = &policy.freeze {
        return Some(refusal(
            format!(
                "pushes are frozen while `{}` exists (the user said stop); commit locally, \
                 only the user removes the freeze",
                flag.display()
            ),
            None,
        ));
    }
    if policy.allowed_remotes.is_empty() {
        return None;
    }
    let patterns = policy.allowed_remotes.join(", ");
    let resolved = if ctx.git_env_overridden {
        Err("this command sets a `GIT_*` variable or rewrites a remote, so the repository git pushes to is not the one on disk".into())
    } else {
        push.resolve()
    };
    match resolved {
        Ok(target) => {
            let foreign = target.urls.iter().find(|url| !policy.allows(url))?;
            Some(refusal(
                format!(
                    "`git push` targets remote `{}` ({foreign}) in {}, outside the allowed \
                     remotes (`[safety] git_push_allowed_remotes` = {patterns}); never push to \
                     someone else's repository, fork it to an allowed owner and push there",
                    target.remote,
                    target.repo.display()
                ),
                Some(foreign.clone()),
            ))
        }
        Err(why) => Some(refusal(
            format!(
                "the `git push` target could not be resolved ({why}), so the allowed remotes \
                 (`[safety] git_push_allowed_remotes` = {patterns}) cannot be checked; run it as \
                 `cd <literal path> && git push ...` or `git -C <literal path> push ...`"
            ),
            None,
        )),
    }
}

fn refusal(reason: String, target: Option<String>) -> RiskFinding {
    RiskFinding {
        level: RiskLevel::Catastrophic,
        reason,
        target,
    }
}

/// A parsed `git [globals] push [options] [remote]`.
struct Push {
    /// The repository directory, `None` when it cannot be known statically.
    repo: Option<PathBuf>,
    /// Global options git must see again when asked about this repository.
    globals: Vec<String>,
    /// The remote as spelled, `None` for git's default push remote.
    remote: Option<String>,
}

/// Where a push goes. Git pushes to every push URL of a remote.
struct Target {
    repo: PathBuf,
    remote: String,
    urls: Vec<String>,
}

impl Push {
    fn parse(tokens: &[Token], ctx: &RiskContext) -> Option<Self> {
        let mut words = tokens[1..]
            .iter()
            .filter(|t| !t.is_operator && !t.is_redirect_target)
            .map(|t| t.text.as_str());
        let mut repo = ctx.working_dir.clone();
        let mut globals = Vec::new();
        let mut aliases: Vec<String> = Vec::new();
        loop {
            let word = words.next()?;
            match word {
                "-C" => {
                    let dir = words.next()?;
                    repo = change_dir(repo, dir, ctx);
                }
                "-c" | "--config-env" | "--git-dir" | "--work-tree" | "--namespace" => {
                    globals.push(word.to_owned());
                    let value = words.next()?.to_owned();
                    // `-c alias.publish=push` makes `publish` a push.
                    if let Some(alias) = value
                        .strip_prefix("alias.")
                        .and_then(|rest| rest.split_once('='))
                        && alias.1.split_whitespace().next() == Some("push")
                    {
                        aliases.push(alias.0.to_owned());
                    }
                    globals.push(value);
                }
                _ if word.starts_with("--config-env=")
                    || word.starts_with("--git-dir=")
                    || word.starts_with("--work-tree=")
                    || word.starts_with("--namespace=") =>
                {
                    globals.push(word.to_owned());
                }
                _ if word.starts_with('-') => {}
                "push" => break,
                _ if aliases.iter().any(|alias| alias == word) => break,
                _ => return None,
            }
        }
        // A positional repository wins over `--repo`, whatever their order.
        let (mut remote, mut positional) = (None, None);
        while let Some(word) = words.next() {
            match word {
                "--repo" => remote = words.next().map(str::to_owned),
                "-o" | "--push-option" | "--receive-pack" | "--exec" => {
                    words.next();
                }
                _ if word.starts_with("--repo=") => remote = Some(word["--repo=".len()..].into()),
                _ if word.starts_with('-') => {}
                _ => {
                    positional = Some(word.to_owned());
                    break;
                }
            }
        }
        Some(Self {
            repo,
            globals,
            remote: positional.or(remote),
        })
    }

    fn resolve(self) -> Result<Target, String> {
        let repo = self
            .repo
            .ok_or("the repository directory is not known before the command runs")?;
        // `--config-env` reads this command's own environment, which the
        // resolution cannot see, so it could name any destination.
        if self.globals.iter().any(|g| g.starts_with("--config-env")) {
            return Err("`--config-env` takes its value from an environment variable".into());
        }
        let git = |args: &[&str]| git_output(&repo, &self.globals, args);
        let remote = match self.remote {
            Some(remote) if remote.contains(['$', '`']) => {
                return Err(format!("the remote `{remote}` is computed at runtime"));
            }
            Some(remote) => remote,
            None => default_push_remote(&git),
        };
        // A configured remote wins over a URL reading, whatever it is named.
        let configured = git(&["remote", "get-url", "--push", "--all", &remote]);
        let urls = match configured {
            Some(urls) => urls.lines().map(str::to_owned).collect(),
            None if remote.contains([':', '/']) => vec![rewrite_push_url(&remote, &git)],
            None => {
                return Err(format!(
                    "git has no remote `{remote}` in {}",
                    repo.display()
                ));
            }
        };
        Ok(Target { repo, remote, urls })
    }
}

fn change_dir(base: Option<PathBuf>, dir: &str, ctx: &RiskContext) -> Option<PathBuf> {
    if dir.contains(['$', '`', '*', '?']) {
        return None;
    }
    let local = RiskContext {
        working_dir: base,
        ..ctx.clone()
    };
    let path = paths::expand(dir, &local);
    path.is_absolute().then_some(path)
}

/// The URL git pushes to when the command spells one out. A remote name gets
/// this from `git remote get-url --push`, but a spelled URL is rewritten by
/// the `url.<base>.pushInsteadOf` rules, or else `insteadOf`, with the longest
/// matching prefix winning, so the literal text is not where the push goes.
fn rewrite_push_url(url: &str, git: &dyn Fn(&[&str]) -> Option<String>) -> String {
    let Some(config) = git(&[
        "config",
        "-z",
        "--get-regexp",
        r"^url\..*\.(insteadof|pushinsteadof)$",
    ]) else {
        return url.to_owned();
    };
    let (mut push, mut plain): (Vec<_>, Vec<_>) = (Vec::new(), Vec::new());
    for entry in config.split('\0') {
        let Some((key, prefix)) = entry.split_once('\n') else {
            continue;
        };
        let Some((base, variable)) = key.strip_prefix("url.").and_then(|k| k.rsplit_once('.'))
        else {
            continue;
        };
        let rules = if variable == "pushinsteadof" {
            &mut push
        } else {
            &mut plain
        };
        rules.push((prefix, base));
    }
    let longest = |rules: &[(&str, &str)]| {
        rules
            .iter()
            .filter(|(prefix, _)| !prefix.is_empty() && url.starts_with(prefix))
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(prefix, base)| format!("{base}{}", &url[prefix.len()..]))
    };
    longest(&push)
        .or_else(|| longest(&plain))
        .unwrap_or_else(|| url.to_owned())
}

/// The remote a bare `git push` uses, in git's own order of precedence. A
/// repository whose only remote is not called `origin` pushes to that one.
fn default_push_remote(git: &dyn Fn(&[&str]) -> Option<String>) -> String {
    let branch = git(&["symbolic-ref", "--short", "-q", "HEAD"]);
    let branch_key = |key: &str| {
        branch
            .as_deref()
            .and_then(|branch| git(&["config", &format!("branch.{branch}.{key}")]))
    };
    branch_key("pushRemote")
        .or_else(|| git(&["config", "remote.pushDefault"]))
        .or_else(|| branch_key("remote"))
        .or_else(|| git(&["remote"]).filter(|remotes| remotes.lines().count() == 1))
        .unwrap_or_else(|| "origin".into())
}

fn git_output(repo: &Path, globals: &[String], args: &[&str]) -> Option<String> {
    let Ok(output) = Command::new("git")
        .current_dir(repo)
        .args(globals)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return None;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.trim();
    (output.status.success() && !text.is_empty()).then(|| text.to_owned())
}

/// Reduce a remote URL or pattern to lowercase `host/path`.
fn normalize_remote(raw: &str) -> String {
    let raw = raw.trim();
    let rest = if let Some((_, rest)) = raw.split_once("://") {
        // Drop `user@` and `:port` from the authority.
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let host = host.split_once(':').map_or(host, |(h, _)| h);
        format!("{host}/{path}")
    } else if let Some((authority, path)) = raw.split_once(':')
        && !authority.contains('/')
        && !raw.starts_with(['/', '.'])
    {
        // scp style: `user@host:path`.
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        format!("{host}/{path}")
    } else {
        raw.to_owned()
    };
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    rest.to_lowercase()
}

/// `*` matches any run of characters, every other character itself.
fn glob_matches(pattern: &str, text: &str) -> bool {
    let Some((first, tail)) = pattern.split_once('*') else {
        return pattern == text;
    };
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = tail.split('*').collect();
    let Some((last, middle)) = parts.split_last() else {
        return true;
    };
    for part in middle {
        match rest.find(part) {
            Some(index) => rest = &rest[index + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_spellings_reduce_to_host_and_path() {
        for url in [
            "https://github.com/Owner/Repo.git",
            "https://user@github.com/owner/repo",
            "ssh://git@github.com:22/owner/repo.git",
            "git@github.com:owner/repo.git",
            "github.com/owner/repo/",
        ] {
            assert_eq!(normalize_remote(url), "github.com/owner/repo", "{url}");
        }
        assert_eq!(normalize_remote("/srv/git/repo.git"), "/srv/git/repo");
        assert_eq!(normalize_remote("file:///srv/git/repo"), "/srv/git/repo");
        assert_eq!(normalize_remote("../repo.git"), "../repo");
    }

    #[test]
    fn patterns_match_whole_owner_namespaces_only() {
        let policy = GitPushPolicy {
            allowed_remotes: vec!["github.com/owner/*".into(), "gitlab.com/group/*".into()],
            freeze: None,
        };
        for url in [
            "https://github.com/owner/repo.git",
            "git@github.com:owner/repo.git",
            "https://gitlab.com/group/sub/repo.git",
        ] {
            assert!(policy.allows(url), "{url}");
        }
        for url in [
            "https://github.com/owner-evil/repo.git",
            "https://github.com/other/owner.git",
            "https://github.com/owner",
            "https://evil.com/github.com/owner/repo",
            "/srv/github.com/owner/repo",
        ] {
            assert!(!policy.allows(url), "{url}");
        }
    }

    #[test]
    fn glob_anchors_both_ends() {
        assert!(glob_matches("a*c", "abc"));
        assert!(glob_matches("a*", "a"));
        assert!(!glob_matches("a*c", "abcd"));
        assert!(glob_matches("*b*", "abc"));
        assert!(!glob_matches("ab", "abc"));
        assert!(glob_matches("ab", "ab"));
        assert!(!glob_matches("a*bc*bc", "abc"));
    }
}
