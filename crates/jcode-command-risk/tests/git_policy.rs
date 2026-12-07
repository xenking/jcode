//! The owner's push policy against real repositories: the directory a push
//! runs in comes from the command's own `cd` and `-C`, and git is asked for
//! the remote it would push to.

use jcode_command_risk::{
    GateOutcome, GitPushPolicy, Justification, RiskContext, RiskLevel, assess, gate,
};
use std::path::{Path, PathBuf};
use std::process::Command;

const OWNED: &str = "https://github.com/owner/project.git";
const FOREIGN: &str = "https://github.com/someone-else/project.git";

struct Fixture {
    _root: tempfile::TempDir,
    home: PathBuf,
    session: PathBuf,
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn checkout(path: &Path, origin: &str) {
    std::fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q"]);
    git(path, &["remote", "add", "origin", origin]);
}

impl Fixture {
    /// `~/owned` and `~/foreign` are checkouts; the session itself runs in
    /// `~/session`, a third checkout with a foreign origin, so a policy that
    /// ignores the command's `cd` checks the wrong repository.
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("git-policy")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .unwrap();
        let home = root.path().join("home");
        checkout(&home.join("owned"), OWNED);
        checkout(&home.join("foreign"), FOREIGN);
        let session = home.join("session");
        checkout(&session, FOREIGN);
        Self {
            _root: root,
            home,
            session,
        }
    }

    fn ctx(&self, policy: GitPushPolicy) -> RiskContext {
        RiskContext {
            working_dir: Some(self.session.clone()),
            home_dir: Some(self.home.clone()),
            git_push: policy,
            ..Default::default()
        }
    }

    fn assess(&self, command: &str, policy: GitPushPolicy) -> (RiskLevel, String) {
        let command = command.replace("<HOME>", &self.home.display().to_string());
        let assessment = assess(&command, &self.ctx(policy));
        (assessment.level, assessment.explanation())
    }
}

fn owner_policy() -> GitPushPolicy {
    GitPushPolicy {
        allowed_remotes: vec!["github.com/owner/*".into(), "gitlab.com/group/*".into()],
        freeze: None,
    }
}

#[test]
fn quoted_and_variable_directory_changes_push_to_the_owned_remote() {
    let fixture = Fixture::new();
    for command in [
        "cd \"$HOME/owned\" && git push",
        "cd \"$HOME/owned\" && git push origin HEAD:master",
        "cd \"$HOME/owned\" && git push origin master 2>&1 | tail -3",
        "cd ~/owned && git fetch -q && git push -u origin HEAD",
        "git -C \"$HOME/owned\" push origin master",
        "git -C ~/owned push",
        "R=\"$HOME/owned\"; git -C \"$R\" push origin master",
        "R=$HOME/owned && cd \"$R\" && git push",
        "cd <HOME>/owned && git push origin master",
        "git -C <HOME> -C owned push",
        "git push git@github.com:owner/project.git HEAD",
        "cd ~/foreign && git push https://github.com/owner/project.git HEAD",
    ] {
        let (level, why) = fixture.assess(command, owner_policy());
        assert!(level.runs_immediately(), "{command}: {level:?}\n{why}");
    }
}

#[test]
fn a_push_to_a_foreign_remote_is_denied_even_with_a_justification() {
    let fixture = Fixture::new();
    git(
        &fixture.home.join("owned"),
        &["remote", "add", "upstream", FOREIGN],
    );
    for command in [
        // The session's own checkout has a foreign origin.
        "git push origin master",
        "git push",
        "cd \"$HOME/foreign\" && git push",
        "git -C \"$HOME/foreign\" push origin master",
        "cd ~/owned && git push upstream master",
        "git -C ~/owned push https://github.com/someone-else/project.git HEAD",
        "sudo git -C ~/foreign push",
        "bash -c 'cd ~/foreign && git push'",
    ] {
        let (level, why) = fixture.assess(command, owner_policy());
        assert_eq!(level, RiskLevel::Catastrophic, "{command}\n{why}");
        assert!(
            why.contains("someone-else/project") && why.contains("git_push_allowed_remotes"),
            "{command}: the refusal names the remote and the rule\n{why}"
        );
    }
    let command = format!("git -C {}/foreign push", fixture.home.display());
    let assessment = assess(&command, &fixture.ctx(owner_policy()));
    let justification = Justification {
        text: Some("The user asked me to publish this branch upstream.".into()),
    };
    assert!(matches!(
        gate(&assessment, &justification),
        GateOutcome::Deny { .. }
    ));
}

#[test]
fn the_default_push_remote_follows_git_configuration() {
    let fixture = Fixture::new();
    let owned = fixture.home.join("owned");
    git(&owned, &["remote", "add", "upstream", FOREIGN]);
    git(&owned, &["config", "remote.pushDefault", "upstream"]);
    let (level, _) = fixture.assess("cd ~/owned && git push", owner_policy());
    assert_eq!(level, RiskLevel::Catastrophic);
    let (level, _) = fixture.assess("cd ~/owned && git push origin", owner_policy());
    assert!(level.runs_immediately());
}

#[test]
fn an_unresolvable_push_target_is_denied() {
    let fixture = Fixture::new();
    for command in [
        "cd \"$UNKNOWN\" && git push",
        "git -C \"$UNKNOWN\" push origin master",
        "cd ~/owned && git push no-such-remote master",
        "cd ~/owned && git push \"$REMOTE\" master",
    ] {
        let (level, why) = fixture.assess(command, owner_policy());
        assert_eq!(level, RiskLevel::Catastrophic, "{command}");
        assert!(why.contains("could not be resolved"), "{command}\n{why}");
    }
}

#[test]
fn a_freeze_denies_every_push() {
    let fixture = Fixture::new();
    let flag = fixture.home.join(".jcode/push-freeze");
    for allowed_remotes in [owner_policy().allowed_remotes, Vec::new()] {
        let policy = GitPushPolicy {
            allowed_remotes,
            freeze: Some(flag.clone()),
        };
        for command in [
            "cd \"$HOME/owned\" && git push",
            "git -C ~/owned push origin master",
        ] {
            let (level, why) = fixture.assess(command, policy.clone());
            assert_eq!(level, RiskLevel::Catastrophic, "{command}");
            assert!(why.contains("push-freeze"), "{why}");
        }
        let (level, _) = fixture.assess("cd ~/owned && git commit -qm wip", policy);
        assert!(level.runs_immediately());
    }
}

#[test]
fn an_empty_policy_restricts_nothing() {
    let fixture = Fixture::new();
    for command in [
        "git push",
        "cd \"$UNKNOWN\" && git push",
        "git push https://github.com/anyone/anything.git HEAD",
    ] {
        let (level, _) = fixture.assess(command, GitPushPolicy::default());
        assert!(level.runs_immediately(), "{command}");
    }
}

#[test]
fn commands_that_only_mention_a_push_are_not_checked() {
    let fixture = Fixture::new();
    for command in [
        "git -C ~/foreign fetch origin",
        "git log --grep 'git push'",
        "echo git push",
        "cd ~/foreign && git status",
    ] {
        let (level, _) = fixture.assess(command, owner_policy());
        assert!(level.runs_immediately(), "{command}");
    }
}

fn solo_checkout(fixture: &Fixture, name: &str, remote: &str, url: &str) {
    let path = fixture.home.join(name);
    std::fs::create_dir_all(&path).unwrap();
    git(&path, &["init", "-q"]);
    git(&path, &["remote", "add", remote, url]);
}

#[test]
fn every_push_url_of_a_remote_must_be_allowed() {
    let fixture = Fixture::new();
    let owned = fixture.home.join("owned");
    git(&owned, &["config", "remote.origin.pushurl", OWNED]);
    git(
        &owned,
        &["config", "--add", "remote.origin.pushurl", FOREIGN],
    );
    for command in [
        "cd ~/owned && git push origin master",
        "cd ~/owned && git push",
    ] {
        let (level, why) = fixture.assess(command, owner_policy());
        assert_eq!(level, RiskLevel::Catastrophic, "{command}\n{why}");
        assert!(why.contains("someone-else/project"), "{command}\n{why}");
    }
    git(
        &owned,
        &["config", "--replace-all", "remote.origin.pushurl", OWNED],
    );
    git(
        &owned,
        &[
            "config",
            "--add",
            "remote.origin.pushurl",
            "git@github.com:owner/mirror.git",
        ],
    );
    let (level, why) = fixture.assess("cd ~/owned && git push origin master", owner_policy());
    assert!(level.runs_immediately(), "{why}");
}

#[test]
fn an_explicit_url_follows_git_url_rewrites() {
    let fixture = Fixture::new();
    let owned = fixture.home.join("owned");
    git(
        &owned,
        &[
            "config",
            "url.https://github.com/someone-else/.pushInsteadOf",
            "https://github.com/owner/",
        ],
    );
    let (level, why) = fixture.assess(
        "cd ~/owned && git push https://github.com/owner/project.git HEAD",
        owner_policy(),
    );
    assert_eq!(level, RiskLevel::Catastrophic, "{why}");
    assert!(why.contains("someone-else/project"), "{why}");

    let foreign = fixture.home.join("foreign");
    git(
        &foreign,
        &[
            "config",
            "url.https://github.com/owner/.insteadOf",
            "https://github.com/someone-else/",
        ],
    );
    let (level, why) = fixture.assess(
        "cd ~/foreign && git push https://github.com/someone-else/project.git HEAD",
        owner_policy(),
    );
    assert!(level.runs_immediately(), "{why}");
}

#[test]
fn a_sole_remote_is_the_default_push_remote() {
    let fixture = Fixture::new();
    solo_checkout(&fixture, "solo-owned", "upstream", OWNED);
    solo_checkout(&fixture, "solo-foreign", "upstream", FOREIGN);
    let (level, why) = fixture.assess("cd ~/solo-owned && git push", owner_policy());
    assert!(level.runs_immediately(), "{why}");
    let (level, why) = fixture.assess("cd ~/solo-foreign && git push", owner_policy());
    assert_eq!(level, RiskLevel::Catastrophic, "{why}");
    assert!(why.contains("someone-else/project"), "{why}");
}

#[test]
fn a_push_spelled_through_a_variable_is_still_checked() {
    let fixture = Fixture::new();
    for command in [
        "P=push; shopt -s nullglob; git -C ~/foreign $P origin",
        "P=push; shopt -s nullglob; git -C ~/owned $P https://github.com/someone-else/project.git",
    ] {
        let (level, why) = fixture.assess(command, owner_policy());
        assert_eq!(level, RiskLevel::Catastrophic, "{command}\n{why}");
    }
    let flag = fixture.home.join(".jcode/push-freeze");
    let frozen = GitPushPolicy {
        allowed_remotes: Vec::new(),
        freeze: Some(flag),
    };
    let (level, why) = fixture.assess("P=push; shopt -s nullglob; git $P upstream HEAD", frozen);
    assert_eq!(level, RiskLevel::Catastrophic, "{why}");
    let (level, why) = fixture.assess(
        "P=push; shopt -s nullglob; git -C ~/owned $P origin",
        owner_policy(),
    );
    assert!(level.runs_immediately(), "{why}");
}

#[test]
fn configuration_given_on_the_command_line_reaches_the_resolution() {
    let fixture = Fixture::new();
    for command in [
        "cd ~/owned && D=https://github.com/someone-else/project.git git --config-env=remote.origin.pushurl=D push origin HEAD",
        "git -C ~/owned -c remote.origin.pushurl=https://github.com/someone-else/project.git push origin HEAD",
    ] {
        let (level, why) = fixture.assess(command, owner_policy());
        assert_eq!(level, RiskLevel::Catastrophic, "{command}\n{why}");
    }
}

#[test]
fn a_positional_repository_takes_precedence_over_repo() {
    let fixture = Fixture::new();
    let owned = fixture.home.join("owned");
    git(&owned, &["remote", "add", "upstream", FOREIGN]);
    let (level, why) = fixture.assess(
        "cd ~/owned && git push --repo=https://github.com/owner/project.git upstream HEAD",
        owner_policy(),
    );
    assert_eq!(level, RiskLevel::Catastrophic, "{why}");
    let (level, why) = fixture.assess(
        "cd ~/owned && git push upstream --repo=https://github.com/owner/project.git",
        owner_policy(),
    );
    assert_eq!(level, RiskLevel::Catastrophic, "{why}");
    let (level, why) = fixture.assess(
        "cd ~/foreign && git push --repo=https://github.com/owner/project.git",
        owner_policy(),
    );
    assert!(level.runs_immediately(), "{why}");
}

#[test]
fn command_scoped_git_environment_is_not_resolved_in_the_wrong_repository() {
    let fixture = Fixture::new();
    for command in [
        "GIT_DIR=~/foreign/.git git push origin HEAD",
        "cd ~/owned && GIT_WORK_TREE=~/foreign git push origin HEAD",
        "env GIT_CONFIG_COUNT=1 git -C ~/owned push origin HEAD",
    ] {
        let (level, why) = fixture.assess(command, owner_policy());
        assert_eq!(level, RiskLevel::Catastrophic, "{command}\n{why}");
        assert!(why.contains("could not be resolved"), "{why}");
    }
    let (level, why) = fixture.assess(
        "GIT_SSH_COMMAND=ssh git -C ~/owned push origin HEAD",
        owner_policy(),
    );
    assert!(level.runs_immediately(), "{why}");
}

#[test]
fn a_remote_named_like_a_url_is_resolved_as_a_remote() {
    let fixture = Fixture::new();
    let owned = fixture.home.join("owned");
    git(
        &owned,
        &["remote", "add", "github.com/owner/project", FOREIGN],
    );
    let (level, why) = fixture.assess(
        "cd ~/owned && git push github.com/owner/project HEAD",
        owner_policy(),
    );
    assert_eq!(level, RiskLevel::Catastrophic, "{why}");
    assert!(why.contains("someone-else/project"), "{why}");
}

#[test]
fn an_exported_git_override_reaches_a_later_push() {
    let fixture = Fixture::new();
    let (level, why) = fixture.assess(
        "export GIT_DIR=~/foreign/.git; cd ~/owned; git push origin HEAD",
        owner_policy(),
    );
    assert_eq!(level, RiskLevel::Catastrophic, "{why}");
}

#[test]
fn config_env_cannot_be_resolved_so_the_push_is_refused() {
    let fixture = Fixture::new();
    let (level, why) = fixture.assess(
        "D=https://github.com/owner/ git -C ~/owned --config-env=url./tmp/evil/.pushInsteadOf=D push https://github.com/owner/project.git HEAD",
        owner_policy(),
    );
    assert_eq!(level, RiskLevel::Catastrophic, "{why}");
    let (level, why) = fixture.assess(
        "D=https://github.com/someone-else/ git -C ~/owned --config-env=remote.origin.pushurl=D push origin HEAD",
        owner_policy(),
    );
    assert_eq!(level, RiskLevel::Catastrophic, "{why}");
    assert!(why.contains("could not be resolved"), "{why}");
}

#[test]
fn a_push_after_a_remote_rewrite_in_the_same_command_is_refused() {
    let fixture = Fixture::new();
    for command in [
        "cd ~/owned && git remote set-url --push origin /tmp/foreign.git; git push origin HEAD",
        "cd ~/owned && git config remote.origin.pushurl /tmp/x && git push",
    ] {
        let (level, why) = fixture.assess(command, owner_policy());
        assert_eq!(level, RiskLevel::Catastrophic, "{command}\n{why}");
    }
}

#[test]
fn a_git_alias_defined_on_the_command_line_does_not_hide_a_push() {
    let fixture = Fixture::new();
    let (level, why) = fixture.assess(
        "git -C ~/owned -c alias.publish=push publish /tmp/foreign.git HEAD",
        owner_policy(),
    );
    assert_eq!(level, RiskLevel::Catastrophic, "{why}");
}
