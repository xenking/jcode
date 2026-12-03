use jcode_command_risk::{GateOutcome, Justification, RiskContext, assess, gate};
use std::sync::OnceLock;

/// A real home with a real Git checkout, outside every temporary root, so the
/// gate sees on disk what a user's machine has. Commands spell it as
/// `/home/risk-fixture`. One fixed directory is reused so runs do not leave
/// copies behind in the build directory.
fn fixture_home() -> &'static str {
    static HOME: OnceLock<String> = OnceLock::new();
    HOME.get_or_init(|| {
        let root = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("risk-fixture-home");
        std::fs::create_dir_all(root.join("repo/.git")).unwrap();
        std::fs::create_dir_all(root.join("repo/src")).unwrap();
        root.display().to_string()
    })
}

fn real(text: &str) -> String {
    text.replace("/home/risk-fixture", fixture_home())
}

fn context() -> RiskContext {
    RiskContext {
        working_dir: Some(real("/home/risk-fixture/repo").into()),
        home_dir: Some(real("/home/risk-fixture").into()),
        scratch_dir: Some("/tmp/risk-fixture/scratch".into()),
        temp_dir: Some("/tmp/risk-fixture/temp".into()),
    }
}

fn check(ctx: &RiskContext, allow: bool, commands: &[&str]) {
    for command in commands {
        let assessment = assess(&real(command), ctx);
        let verdict = gate(&assessment, &Justification::default());
        assert_eq!(
            matches!(verdict, GateOutcome::Allow),
            allow,
            "{command}: {}",
            assessment.explanation(),
        );
    }
}

#[test]
fn disposable_targets_run_without_justification() {
    check(
        &context(),
        true,
        &[
            "rm -rf \"$TMPDIR/cache\"",
            "rm -rf \"$JCODE_SCRATCH_DIR/cache\"",
            "rm -rf /tmp/risk-fixture-cache",
            "W=$(mktemp -d) || exit; rm -rf \"$W/x\"",
            "W=$(mktemp -d \"$JCODE_SCRATCH_DIR/run.XXXXXX\") || exit; echo x > \"$W/app.log\"",
            "W=$JCODE_SCRATCH_DIR/run; echo x > \"$W/app.log\"",
            "T=$(mktemp \"${TMPDIR:-/tmp}/merge.XXXXXX\") || exit; git show HEAD:file > \"$T.base\"; rm -f \"$T.base\"",
            "W=$(mktemp -d) && HOME=\"$W/home\" cargo test",
            "HOME=/tmp/risk-fixture-isolated cargo test",
            "set -e; W=$(mktemp -d); export HOME=\"$W/home\" TMPDIR=\"$W/tmp\"; rm -rf \"$TMPDIR/cache\"",
            "cd \"$JCODE_SCRATCH_DIR/x\" && echo x > app.log",
            "cd \"$JCODE_SCRATCH_DIR/x\" || exit; echo x > app.log",
            // Rebinding a variable destroys nothing by itself.
            "HOME=/home/risk-fixture/repo cargo test",
            "HOME=/tmp/risk-fixture/../../home/risk-fixture/repo cargo test",
            // An unchecked mktemp only matters for a recursive delete below it.
            "W=$(mktemp -d); echo x > \"$W/app.log\"",
            // A literal variable gets the literal's verdict.
            "W=/home/risk-fixture/repo; rm -f \"$W/Cargo.toml\"",
            "cd \"$JCODE_SCRATCH_DIR/x\"; echo x > app.log",
        ],
    );
}

#[test]
fn unproven_targets_still_require_justification() {
    check(
        &context(),
        false,
        &[
            "rm -rf /home/risk-fixture",
            "rm -rf /home/risk-fixture/repo",
            "rm -rf src",
            "git reset --hard",
            "git clean -fdx",
            "git push --force origin main",
            "git push -uf origin main",
            "git -C /home/risk-fixture/repo reset --hard",
            "git -C /home/risk-fixture/repo clean -fdx",
            "git -c clean.requireForce=false clean -dx",
            "git clean --force",
            "git clean -f -- -n",
            "rm -rf \"$UNKNOWN/x\"",
            "rm -rf \"$TMPDIR/../..\"",
            "rm -rf \"$JCODE_SCRATCH_DIR/../../..\"",
            "TMPDIR=/home/risk-fixture/repo; rm -rf \"$TMPDIR/src\"",
            "JCODE_SCRATCH_DIR=/home/risk-fixture/repo; rm -rf \"$JCODE_SCRATCH_DIR/src\"",
            "for TMPDIR in /home/risk-fixture/repo; do rm -rf \"$TMPDIR/src\"; done",
            "W=$(mktemp -d); rm -rf \"$W/x\"",
            "W=$(mktemp -d) || (exit); rm -rf \"$W/x\"",
            "W=$(mktemp -d) V=$(true) || exit; rm -rf \"$W/x\"",
            "set -- -e; W=$(mktemp -d); rm -rf \"$W/x\"",
            "set -e; (W=$(mktemp -d); rm -rf \"$W/x\") || true",
            "set -e; if true; then set +e; fi; W=$(mktemp -d); rm -rf \"$W/x\"",
            "set -e; set +o errexit; W=$(mktemp -d); rm -rf \"$W/x\"",
            "W=$(mktemp -d /home/risk-fixture/repo/example.XXXXXX); rm -rf \"$W/x\"",
            "W=$(mktemp -d -u); rm -rf \"$W/x\"",
            "W=$(mktemp -d; echo /home/risk-fixture/repo); rm -rf \"$W/x\"",
            "W=$(mktemp -d); W=$UNKNOWN; rm -rf \"$W/x\"",
            "false && W=$(mktemp -d); rm -rf \"$W/x\"",
            "(W=$(mktemp -d)); rm -rf \"$W/x\"",
            "W=/tmp/risk-fixture/run true; rm -rf \"$W/x\"",
            "W=$(mktemp -d) || exit; unset W; rm -rf \"$W/x\"",
            "W=$(mktemp -d) || exit; read W; rm -rf \"$W/x\"",
            "W='/tmp/run /home/risk-fixture/repo'; rm -rf $W",
            "W='/tmp/run'; IFS=/; rm -rf $W/x",
            "rm -rf '$TMPDIR/x'",
            "cd \"$JCODE_SCRATCH_DIR/x\"; rm -rf src",
            "cd \"$JCODE_SCRATCH_DIR/x\" || rm -rf src",
            "ln -s /home/risk-fixture/repo \"$TMPDIR/link\"; rm -rf \"$TMPDIR/link/src\"",
            "ln -s /home/risk-fixture/repo \"$TMPDIR/link\"; cd \"$TMPDIR/link\" && rm -rf src",
        ],
    );
}

#[cfg(unix)]
#[test]
fn a_repository_under_system_temp_is_not_disposable() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir(repo.join("src")).unwrap();
    let ctx = RiskContext {
        working_dir: Some(repo.clone()),
        ..context()
    };
    check(&ctx, false, &["rm -rf src"]);
    check(&ctx, false, &[&format!("rm -rf '{}'", repo.display())]);
}

#[cfg(unix)]
#[test]
fn existing_symlink_ancestors_do_not_confer_disposable_status() {
    let root = tempfile::tempdir().unwrap();
    let scratch = root.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    std::os::unix::fs::symlink("/home/risk-fixture/repo", scratch.join("link")).unwrap();
    let ctx = RiskContext {
        scratch_dir: Some(scratch),
        ..context()
    };
    check(
        &ctx,
        false,
        &[
            "rm -rf \"$JCODE_SCRATCH_DIR/link/src\"",
            "rm -rf \"$JCODE_SCRATCH_DIR/link/../src\"",
            "echo x > \"$JCODE_SCRATCH_DIR/link/Cargo.toml\"",
            "cd \"$JCODE_SCRATCH_DIR/link\" && rm -rf src",
            "find -L \"$JCODE_SCRATCH_DIR\" -delete",
        ],
    );
}
