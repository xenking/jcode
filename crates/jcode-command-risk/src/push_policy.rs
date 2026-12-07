//! The owner's `git push` policy: an allow list of remotes and a freeze.
//!
//! Unlike the rest of this crate, which asks whether a command destroys data,
//! this is a hard rule the owner set. A push to a remote outside the list, or
//! any push while the freeze flag exists, is denied, and no justification
//! unlocks it.
//!
//! The authority is git itself: jcode injects a `pre-push` hook into every
//! tool process, git hands that hook the URL it is really about to push to
//! (after `pushurl`, `insteadOf`, aliases, `GIT_DIR` and its own default
//! remote rules), and the hook asks [`GitPushPolicy::refusal`]. This module
//! never tries to work out where a command would push. Its command check is
//! an early, friendlier refusal for the three spellings that need no git: a
//! freeze, a literal URL operand, and the flags that switch the hook off.

use std::path::PathBuf;

use super::{RiskContext, RiskFinding, RiskLevel, Token};

/// The owner's push rules. The default restricts nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitPushPolicy {
    /// Remote patterns a push may target, such as `github.com/owner/*`. Empty
    /// allows every remote. See [`GitPushPolicy::allows`] for the matching.
    pub allowed_remotes: Vec<String>,
    /// The freeze flag file. Every push is refused while it exists.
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

    /// Why a push must not run, or `None` when the policy lets it through.
    /// `remote` and `url` are what git resolved for one destination; a push
    /// with no destination yet (`url` is `None`) is judged by the freeze only.
    pub fn refusal(&self, remote: Option<&str>, url: Option<&str>) -> Option<String> {
        if let Some(flag) = self.freeze.as_ref().filter(|flag| flag.exists()) {
            return Some(format!(
                "pushes are frozen while `{}` exists (the user said stop); commit locally, \
                 only the user removes the freeze",
                flag.display()
            ));
        }
        let url = url?;
        if self.allowed_remotes.is_empty() || self.allows(url) {
            return None;
        }
        Some(format!(
            "`git push` targets {}{url}, outside the allowed remotes (`[safety] \
             git_push_allowed_remotes` = {}); never push to someone else's repository, \
             fork it to an allowed owner and push there",
            remote.map_or(String::new(), |remote| format!("remote `{remote}` at ")),
            self.allowed_remotes.join(", ")
        ))
    }
}

/// Environment variable carrying the allowed remote patterns to the hook, one
/// per line.
pub const ALLOWED_REMOTES_ENV: &str = "JCODE_GIT_PUSH_ALLOWED_REMOTES";
/// Environment variable carrying the freeze flag path to the hook.
pub const FREEZE_ENV: &str = "JCODE_GIT_PUSH_FREEZE";

impl GitPushPolicy {
    /// Whether any rule is set, so a tool process needs the hook at all.
    pub fn is_active(&self) -> bool {
        self.restricts()
    }

    /// The policy as environment pairs for a tool process and its pre-push hook.
    pub fn to_env(&self) -> Vec<(&'static str, String)> {
        let mut pairs = vec![(ALLOWED_REMOTES_ENV, self.allowed_remotes.join("\n"))];
        if let Some(flag) = &self.freeze {
            pairs.push((FREEZE_ENV, flag.display().to_string()));
        }
        pairs
    }

    /// The policy a pre-push hook reads back from its environment.
    pub fn from_env() -> Self {
        let allowed = std::env::var(ALLOWED_REMOTES_ENV).unwrap_or_else(|_| String::new());
        Self {
            allowed_remotes: allowed
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(str::to_owned)
                .collect(),
            freeze: std::env::var_os(FREEZE_ENV)
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
        }
    }
}

/// The early finding for one `git` invocation, when the policy refuses it
/// without asking git.
pub(crate) fn finding(tokens: &[Token], ctx: &RiskContext) -> Option<RiskFinding> {
    let policy = &ctx.git_push;
    if !policy.restricts() {
        return None;
    }
    let push = Push::parse(tokens)?;
    let reason = if push.skips_hooks {
        Some(
            "`git push` is run with `--no-verify` or its own `core.hooksPath`, which switches \
             off the check of the push policy; push without it"
                .to_owned(),
        )
    } else {
        policy.refusal(None, push.url.as_deref())
    };
    reason.map(|reason| RiskFinding {
        level: RiskLevel::Catastrophic,
        reason,
        target: push.url,
    })
}

/// A parsed `git [globals] push [options] [remote]`.
struct Push {
    /// The remote when it is spelled as a URL or path. A bare name is left to
    /// git, which knows what it means.
    url: Option<String>,
    /// The command switches the pre-push hook off.
    skips_hooks: bool,
}

impl Push {
    fn parse(tokens: &[Token]) -> Option<Self> {
        let mut words = tokens[1..]
            .iter()
            .filter(|t| !t.is_operator && !t.is_redirect_target)
            .map(|t| t.text.as_str());
        let mut skips_hooks = false;
        loop {
            let word = words.next()?;
            match word {
                "-c" => {
                    let setting = words.next()?.to_lowercase();
                    skips_hooks |= setting.starts_with("core.hookspath");
                }
                "--config-env" => {
                    skips_hooks |= words.next()?.to_lowercase().starts_with("core.hookspath");
                }
                "-C" | "--git-dir" | "--work-tree" | "--namespace" => {
                    words.next()?;
                }
                _ if word
                    .to_lowercase()
                    .starts_with("--config-env=core.hookspath") =>
                {
                    skips_hooks = true;
                }
                _ if word.starts_with('-') => {}
                "push" => break,
                _ => return None,
            }
        }
        let mut remote = None;
        while let Some(word) = words.next() {
            match word {
                "--no-verify" => skips_hooks = true,
                "--repo" => remote = words.next().map(str::to_owned),
                "-o" | "--push-option" | "--receive-pack" | "--exec" => {
                    words.next();
                }
                _ if word.starts_with("--repo=") => remote = Some(word["--repo=".len()..].into()),
                _ if word.starts_with('-') => {}
                _ => {
                    remote.get_or_insert_with(|| word.to_owned());
                    break;
                }
            }
        }
        words.for_each(|word| skips_hooks |= word == "--no-verify");
        Some(Self {
            url: remote.filter(|remote| remote.contains([':', '/'])),
            skips_hooks,
        })
    }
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
    fn the_policy_round_trips_through_the_environment() {
        let policy = GitPushPolicy {
            allowed_remotes: vec!["github.com/owner/*".into(), "gitlab.com/g/*".into()],
            freeze: Some(PathBuf::from("/h/push-freeze")),
        };
        let pairs = policy.to_env();
        assert_eq!(pairs[0].1, "github.com/owner/*\ngitlab.com/g/*");
        assert_eq!(pairs[1], (FREEZE_ENV, "/h/push-freeze".to_owned()));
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
