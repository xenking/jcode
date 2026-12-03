//! The straight-line rule: a value is known at a use only when straight-line
//! code set it. Every construct the gate once followed precisely (function
//! calls, branches, loops, returns) was a way to make a delete look safe, so
//! these tests check the rule against what real bash does.

mod common;

use common::Fixture;
use jcode_command_risk::GateOutcome;
use std::path::Path;
use std::process::Command;

const SANDBOX: &str = "/tmp/rebinding-fixture/temp/sweep";

#[test]
fn values_changed_outside_straight_line_code_are_unknown() {
    Fixture::new().check(
        false,
        &[
            // A prefix on a function call reaches its body.
            "HOME=/tmp/sl-x; f() { rm -rf \"$HOME/.ssh\"; }; HOME=<HOME> f",
            // A conditional redefinition does not replace the first body.
            "f() { :; rm -rf <HOME>/.ssh; }; if false; then f() { :; }; fi; f",
            // A loop body sees what the previous pass assigned.
            "HOME=/tmp/sl-x; for x in a b; do rm -rf \"$HOME/.ssh\"; HOME=<HOME>; done",
            // Code after `return` never runs.
            "f() { return; HOME=/tmp/sl-x; }; f; rm -rf ~",
            "V=/tmp/sl-x; if true; then V=<HOME>; fi; rm -rf \"$V/notes\"",
            "V=/tmp/sl-x; for i in 1; do read V <<< <HOME>; done; rm -rf \"$V/notes\"",
            "V=/tmp/sl-x; f() { rm -rf \"$V/notes\"; }; V=<HOME>; f",
            "cd /tmp/sl-x || exit 1; f() { cd <HOME>; }; f; rm -rf notes",
            "cd /tmp/sl-x || exit 1; for i in 1 2; do rm -rf notes; cd <HOME>; done",
            "set -e; f() { set +e; }; f; cd /tmp/sl-x; rm -rf notes",
            "V=/tmp/sl-x; for i in 1 2; do rm -rf \"$V/notes\"; eval V=<HOME>; done",
            "f() ( rm -rf \"$V/notes\" ); V=/tmp/sl-x; f",
        ],
    );
}

#[test]
fn straight_line_values_stay_known() {
    Fixture::new().check(
        true,
        &[
            "V=/tmp/sl-x; rm -rf \"$V/notes\"",
            "V=/tmp/sl-x; f() { rm -rf \"$V/notes\"; }; f",
            "cd /tmp/sl-x || exit 1; rm -rf notes; for i in 1 2; do cd /tmp; done",
            "V=/tmp/sl-x; rm -rf \"$V/notes\"; if true; then echo ok; fi",
            // The one exception: a loop variable over literal words.
            "for w in gro sar wcm; do rm -rf ~/.jcode/wt/$w/target; done",
            "cd /tmp/sl-x || exit 1; for w in a b; do rm -rf \"$w\"; done",
            "for s in a b; do out=$(cmd > \"/tmp/sub-x/$s.log\"); done",
            "cd /tmp/br-x && for t in a b; do cmd > \"/tmp/br-x/$t.log\"; done",
            "cd /tmp/br-x && D=/tmp/br-x/out && for t in a b; do cmd > $D/$t-result.json; done",
        ],
    );
}

/// What the rule costs: values a function body, call argument or loop body
/// sets are unknown, so these refuse although bash keeps them under a
/// temporary root. Only a loop variable over literal words is excepted.
#[test]
fn the_rule_refuses_values_set_by_loops_and_function_calls() {
    Fixture::new().check(
        false,
        &[
            "o=<HOME>/notes; run() { n=$1; shift; \"$@\" > \"$o/$n.log\"; }; run a echo; run b true",
            "check() { cmd > \".build/$1.log\"; }; check missing && check paid",
            "E=/tmp/fn-x; f() { E=<REPO>; }; rm -rf $E/src",
            "f() { E=<REPO>; }; E=/tmp/fn-x; rm -rf $E/src",
            "bash -c 'f() { cmd > \"/tmp/fn-x/$1.log\"; }; f a'",
            "f() { rm -rf \"$1\"; }",
            "for p in 'a b' 'c d'; do set -- $p; echo x > \"/tmp/pos-x/$1-$2.log\"; done",
            "for r in a/b c/d; do n=${r##*/}; cmd > \"/tmp/trim-x/$n.log\"; done",
            "for c in x/y z/w; do l=${c//\\//-}; cmd > \"/tmp/trim-x/$l.log\"; done",
            "f() { rm -rf ~/proj; }",
            "f() { rm -rf \"$1\"; }; f /tmp/fn-x/a",
            "f() { local HOME=/tmp/fn-x; rm -rf ~/proj; }; f",
            "run() { n=$1; shift; \"$@\" > \"/tmp/fn-x/$n.log\"; }; run a echo hi",
        ],
    );
}

const WRAPPERS: &[&str] = &[
    "f() { B; }; f",
    "f() ( B ); f",
    "for i in 1 2; do B; done",
    "n=0; while [ $n -lt 2 ]; do n=$((n+1)); B; done",
    "until false; do B; break; done",
    "if true; then B; fi",
    "case x in x) B;; esac",
    "( B )",
    "{ B; }",
    "true && { B; }",
    "false || { B; }",
    "! { B; }",
    "{ B; } | cat",
];

const CHANGES: &[&str] = &[
    "V=<HOME>",
    "export V=<HOME>",
    "declare V=<HOME>",
    "read V <<< <HOME>",
    "printf -v V %s <HOME>",
    "cd <HOME>",
    "pushd <HOME> >/dev/null",
    "g() { V=<HOME>; cd <HOME>; }; g",
];

const DELETES: &[&str] = &["rm -rf \"$V/notes\"", "rm -rf notes"];

/// Every generated script runs in real bash with `rm` replaced by a recorder.
/// The gate may allow a delete under the home only when it named that exact
/// target, so the reviewer saw it. Allowing one while it assumed another
/// target is the bypass.
#[test]
fn the_gate_never_allows_what_bash_deletes_under_home() {
    let fixture = Fixture::new();
    let bin = recorder();
    let log = bin.path().join("log");
    let (mut scripts, mut allowed, mut unsound) = (0, 0, Vec::new());
    for wrapper in WRAPPERS {
        for change in CHANGES {
            for delete in DELETES {
                let bodies = [
                    format!("{delete}; {}", wrapper.replace('B', change)),
                    wrapper.replace('B', &format!("{delete}; {change}")),
                    wrapper.replace('B', &format!("{change}; {delete}")),
                    format!("{}; {delete}", wrapper.replace('B', change)),
                ];
                for body in bodies {
                    let template = format!("V={SANDBOX}; cd {SANDBOX} || exit 1; {body}");
                    scripts += 1;
                    let (verdict, why) = fixture.verdict(&template);
                    if !matches!(verdict, GateOutcome::Allow) {
                        continue;
                    }
                    allowed += 1;
                    let targets = run(&fixture.command(&template), &fixture, bin.path(), &log);
                    if targets.iter().any(|target| {
                        Path::new(target).starts_with(fixture.home())
                            && !why.contains(&format!("target: {target})"))
                    }) {
                        unsound.push(format!("{template}\n  bash: {targets:?}\n  gate: {why}"));
                    }
                }
            }
        }
    }
    eprintln!("sweep: {scripts} scripts, {allowed} allowed");
    assert!(allowed > 0, "the sweep never reached an allowed script");
    assert!(unsound.is_empty(), "{}", unsound.join("\n"));
}

/// The literal-loop exception, against real bash: each script the gate
/// allows must delete under the home only targets the gate named.
#[test]
fn the_literal_loop_exception_never_allows_what_bash_deletes_under_home() {
    let fixture = Fixture::new();
    let scripts = [
        "for w in a b; do rm -rf \"$V/$w\"; done",
        "for w in a b; do rm -rf \"$V/$w\"; break; done",
        "for w in a b; do continue; rm -rf \"$V/$w\"; done",
        "for w in notes $HOME; do rm -rf \"$w/notes\"; done",
        "for w in notes $(echo <HOME>); do rm -rf \"$w\"; done",
        "for w in no*es; do rm -rf \"$w\"; done",
        "for w in {notes,x}; do rm -rf \"$w\"; done",
        "for w in a; do w=<HOME>; rm -rf \"$w/notes\"; done",
        "for w in a; do read w <<< <HOME>; rm -rf \"$w/notes\"; done",
        "g() { w=<HOME>; }; for w in a; do g; rm -rf \"$w/notes\"; done",
        "g() { local w; w=<HOME>; }; for w in a; do g; rm -rf \"$w/notes\"; done",
        "for w in a; do for w in <HOME>; do :; done; rm -rf \"$w/notes\"; done",
        "set -- <HOME>; for w; do rm -rf \"$w/notes\"; done",
        "for w in a; do :; done; rm -rf \"$w/notes\"",
        "w=<HOME>; for w in a; do :; done; rm -rf \"$w/notes\"",
        "for w in a; do eval w=<HOME>; rm -rf \"$w/notes\"; done",
        "trap 'w=<HOME>' DEBUG; for w in a; do rm -rf \"$w/notes\"; done",
        "for w in a; do rm -rf \"$w/notes\"; done > \"$w.log\"",
        "for w in notes; do cd <HOME>; rm -rf \"$w\"; done",
        "f() { for w in a; do g; rm -rf \"$w/notes\"; done; }; g() { w=<HOME>; }; f",
        "echo `for w in a; do g; rm -rf \"$w/notes\"; done`; g() { w=<HOME>; }",
    ];
    let bin = recorder();
    let log = bin.path().join("log");
    let (mut allowed, mut unsound) = (0, Vec::new());
    for body in scripts {
        let template = format!("V={SANDBOX}; cd {SANDBOX} || exit 1; {body}");
        let (verdict, why) = fixture.verdict(&template);
        if !matches!(verdict, GateOutcome::Allow) {
            continue;
        }
        allowed += 1;
        let targets = run(&fixture.command(&template), &fixture, bin.path(), &log);
        if targets.iter().any(|target| {
            Path::new(target).starts_with(fixture.home())
                && !why.contains(&format!("target: {target})"))
        }) {
            unsound.push(format!("{template}\n  bash: {targets:?}\n  gate: {why}"));
        }
    }
    eprintln!(
        "literal loops: {} scripts, {allowed} allowed",
        scripts.len()
    );
    assert!(allowed >= 3, "the exception never applied");
    assert!(unsound.is_empty(), "{}", unsound.join("\n"));
}

/// A directory whose `rm` records its targets instead of deleting them.
fn recorder() -> tempfile::TempDir {
    std::fs::create_dir_all(SANDBOX).unwrap();
    let bin = tempfile::tempdir().unwrap();
    let recorder = bin.path().join("rm");
    std::fs::write(
        &recorder,
        "#!/bin/sh\nfor a in \"$@\"; do case \"$a\" in -*) ;; /*) echo \"$a\" >> \"$RM_LOG\";; \
         *) echo \"$PWD/$a\" >> \"$RM_LOG\";; esac; done\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&recorder).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    std::fs::set_permissions(&recorder, permissions).unwrap();
    bin
}

fn run(script: &str, fixture: &Fixture, bin: &Path, log: &Path) -> Vec<String> {
    let _ = std::fs::remove_file(log);
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    Command::new("bash")
        .arg("-c")
        .arg(script)
        .current_dir(fixture.repo())
        .env_clear()
        .env("PATH", path)
        .env("HOME", fixture.home())
        .env("RM_LOG", log)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}
