//! The push policy has two halves. Git decides where a push goes and asks
//! `GitPushPolicy::refusal` through the injected pre-push hook, so the policy
//! is tested here against the URLs git would hand over. The command check is
//! only an early refusal for spellings that need no git.

use jcode_command_risk::{GitPushPolicy, RiskContext, RiskLevel, assess};
use std::path::PathBuf;

fn owner_policy() -> GitPushPolicy {
    GitPushPolicy {
        allowed_remotes: vec!["github.com/owner/*".into(), "gitlab.com/group/*".into()],
        freeze: None,
    }
}

fn level(command: &str, policy: GitPushPolicy) -> (RiskLevel, String) {
    let ctx = RiskContext {
        working_dir: Some(PathBuf::from("/fixture/project")),
        home_dir: Some(PathBuf::from("/fixture/home")),
        git_push: policy,
        ..Default::default()
    };
    let assessment = assess(command, &ctx);
    (assessment.level, assessment.explanation())
}

#[test]
fn the_hook_refuses_a_foreign_url_and_names_remote_and_rule() {
    let policy = owner_policy();
    assert_eq!(
        policy.refusal(Some("origin"), Some("https://github.com/owner/p.git")),
        None
    );
    let why = policy
        .refusal(Some("upstream"), Some("https://github.com/someone/p.git"))
        .expect("refused");
    assert!(
        why.contains("upstream") && why.contains("someone/p"),
        "{why}"
    );
    assert!(why.contains("git_push_allowed_remotes"), "{why}");
}

#[test]
fn an_empty_policy_restricts_nothing() {
    let policy = GitPushPolicy::default();
    assert_eq!(
        policy.refusal(Some("o"), Some("https://x.com/any/thing")),
        None
    );
    let (level, _) = level("git push https://x.com/any/thing HEAD", policy);
    assert!(level.runs_immediately());
}

#[test]
fn a_freeze_refuses_while_the_flag_exists() {
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join("push-freeze");
    let policy = GitPushPolicy {
        allowed_remotes: Vec::new(),
        freeze: Some(flag.clone()),
    };
    assert_eq!(
        policy.refusal(None, Some("https://github.com/owner/p")),
        None
    );
    std::fs::write(&flag, "").unwrap();
    let why = policy.refusal(None, None).expect("frozen");
    assert!(why.contains("push-freeze"), "{why}");
}

#[test]
fn a_literal_foreign_url_is_refused_before_git_runs() {
    for command in [
        "git push https://github.com/someone/p.git HEAD",
        "cd /tmp && git -C /x push --repo=git@github.com:someone/p.git",
    ] {
        let (level, why) = level(command, owner_policy());
        assert_eq!(level, RiskLevel::Catastrophic, "{command}\n{why}");
    }
    for command in [
        "git push https://github.com/owner/p.git HEAD",
        "git push origin master",
        "git push",
        "git log --grep 'git push'",
        "echo git push",
    ] {
        let (level, why) = level(command, owner_policy());
        assert!(level.runs_immediately(), "{command}\n{why}");
    }
}

#[test]
fn switching_the_hook_off_is_refused_under_a_policy() {
    for command in [
        "git push --no-verify origin master",
        "git push origin master --no-verify",
        "git -c core.hooksPath=/dev/null push origin master",
        "git --config-env=core.hooksPath=X push origin master",
    ] {
        let (level, why) = level(command, owner_policy());
        assert_eq!(level, RiskLevel::Catastrophic, "{command}\n{why}");
    }
    let (level, _) = level("git push --no-verify origin", GitPushPolicy::default());
    assert!(level.runs_immediately());
}

#[test]
fn a_guarded_file_cannot_be_removed_or_truncated() {
    let ctx = RiskContext {
        working_dir: Some(PathBuf::from("/fixture/project")),
        home_dir: Some(PathBuf::from("/fixture/home")),
        protected_files: vec![PathBuf::from("/fixture/home/.jcode/push-freeze")],
        ..Default::default()
    };
    for command in [
        "rm /fixture/home/.jcode/push-freeze",
        "rm -f ~/.jcode/push-freeze",
        "cd ~/.jcode && rm push-freeze",
        "echo > \"$HOME/.jcode/push-freeze\"",
    ] {
        let assessment = assess(command, &ctx);
        assert_eq!(assessment.level, RiskLevel::Catastrophic, "{command}");
    }
    assert!(
        assess("cat ~/.jcode/push-freeze", &ctx)
            .level
            .runs_immediately()
    );
    assert!(assess("rm ~/.jcode/other", &ctx).level != RiskLevel::Catastrophic);
}
