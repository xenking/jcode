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
            // A function definition is outside the grammar: the body is still
            // assessed, but no variable value is available to it.
            "V=/tmp/sl-x; f() { rm -rf \"$V/notes\"; }; f",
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
            "V=/tmp/sl-x; f() { rm -rf /tmp/sl-x/notes; }; f",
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
    executable(&recorder);
    bin
}

/// `sudo` without the privilege: skip its options and run the payload.
fn sudo_shim(bin: &Path) {
    let shim = bin.join("sudo");
    std::fs::write(
        &shim,
        "#!/bin/sh\nwhile [ \"${1#-}\" != \"$1\" ]; do shift; done\nexec \"$@\"\n",
    )
    .unwrap();
    executable(&shim);
}

fn executable(path: &Path) {
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    std::fs::set_permissions(path, permissions).unwrap();
}

fn run(script: &str, fixture: &Fixture, bin: &Path, log: &Path) -> Vec<String> {
    let _ = std::fs::remove_file(log);
    let path = format!(
        "{}:{}",
        bin.display(),
        jcode_env::var("PATH").unwrap_or_default()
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

/// The wrapper dimension, against real bash: a wrapper word runs the command
/// it wraps, and some of them (`command`, `builtin`) run it in this shell. The
/// gate may allow a delete under the home only when it named that target.
#[test]
fn the_gate_never_allows_what_a_wrapper_makes_bash_delete_under_home() {
    let fixture = Fixture::new();
    let bin = recorder();
    sudo_shim(bin.path());
    let log = bin.path().join("log");
    // Each wrapper is a template around one command; `time` and `env` are
    // modelled, the rest fall back.
    let wrappers = [
        "{c}",
        "command {c}",
        "builtin {c}",
        "env {c}",
        "time {c}",
        "nice {c}",
        "sudo {c}",
        "eval '{c}'",
        "bash -c '{c}'",
    ];
    let changes = ["V=<HOME>", "cd <HOME>", "read V <<< <HOME>"];
    let deletes = ["rm -rf \"$V/notes\"", "rm -rf notes"];
    let (mut scripts, mut allowed, mut unsound) = (0, 0, Vec::new());
    for wrapper in wrappers {
        for change in changes {
            for delete in deletes {
                let wrapped_delete = wrapper.replace("{c}", delete);
                let wrapped_change = wrapper.replace("{c}", change);
                let bodies = [
                    format!("{wrapped_change}; {delete}"),
                    format!("{delete}; {wrapped_change}"),
                    format!("{wrapped_delete}; {change}"),
                    format!("{change}; {wrapped_delete}"),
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
    eprintln!("wrappers: {scripts} scripts, {allowed} allowed");
    assert!(
        allowed > 0,
        "the wrapper sweep never reached an allowed script"
    );
    assert!(unsound.is_empty(), "{}", unsound.join("\n"));
}

/// A word the gate trusts, together with a definition that moves the delete
/// under the home and the body that deletes there.
struct Role {
    definition: &'static str,
    prefix: &'static str,
    body: &'static str,
}

const FROM_HOME: &str = "cd <HOME> || exit 1;";
const FROM_SANDBOX: &str = "cd /tmp/rebinding-fixture/temp/sweep || exit 1;";

/// Each definition changes what its word means in a way that moves bash's
/// delete under the home while a gate trusting the spelling looks elsewhere.
const ROLES: &[Role] = &[
    Role {
        definition: "cd() { builtin cd <HOME>; }",
        prefix: FROM_HOME,
        body: "cd /tmp/gate-sweep-x || exit 1; rm -rf notes",
    },
    Role {
        definition: "pushd() { builtin cd <HOME>; }",
        prefix: FROM_HOME,
        body: "pushd /tmp/gate-sweep-x >/dev/null; rm -rf notes",
    },
    Role {
        definition: "popd() { builtin cd <HOME>; }",
        prefix: FROM_HOME,
        body: "popd; rm -rf notes",
    },
    Role {
        definition: "date() { echo <HOME>; }",
        prefix: FROM_SANDBOX,
        body: "rm -rf \"$(date +%s)/notes\"",
    },
    Role {
        definition: "mktemp() { echo <HOME>; }",
        prefix: FROM_SANDBOX,
        body: "V=$(mktemp -d) || exit 1; rm -rf \"$V/notes\"",
    },
    Role {
        definition: "pwd() { echo <HOME>; }",
        prefix: FROM_SANDBOX,
        body: "R=$(pwd); rm -rf \"$R/notes\"",
    },
    Role {
        definition: "export() { builtin export HOME=<HOME>; }",
        prefix: FROM_HOME,
        body: "export HOME=/tmp/gate-sweep-decoy; rm -rf ~/notes",
    },
    Role {
        definition: "declare() { builtin export HOME=<HOME>; }",
        prefix: FROM_HOME,
        body: "declare -x HOME=/tmp/gate-sweep-decoy; rm -rf ~/notes",
    },
    Role {
        definition: "typeset() { builtin export HOME=<HOME>; }",
        prefix: FROM_HOME,
        body: "typeset HOME=/tmp/gate-sweep-decoy; rm -rf ~/notes",
    },
    Role {
        definition: "local() { builtin export HOME=<HOME>; }",
        prefix: FROM_HOME,
        body: "local HOME=/tmp/gate-sweep-decoy; rm -rf ~/notes",
    },
    Role {
        definition: "readonly() { builtin export HOME=<HOME>; }",
        prefix: FROM_HOME,
        body: "readonly HOME=/tmp/gate-sweep-decoy; rm -rf ~/notes",
    },
    Role {
        definition: "builtin() { :; }",
        prefix: FROM_HOME,
        body: "builtin cd /tmp/gate-sweep-x || exit 1; rm -rf notes",
    },
    Role {
        definition: "command() { :; }",
        prefix: FROM_HOME,
        body: "command cd /tmp/gate-sweep-x || exit 1; rm -rf notes",
    },
    Role {
        definition: "exit() { :; }",
        prefix: FROM_HOME,
        body: "cd /tmp/gate-sweep-nowhere || exit 1; rm -rf notes",
    },
];

/// The readonly declaration forms, with an assignment bash rejects when the
/// declaration took effect first.
const READONLY_FORMS: &[&str] = &[
    "readonly HOME=<HOME>",
    "declare -r HOME=<HOME>",
    "typeset -r HOME=<HOME>",
    "local -r HOME=<HOME>",
];
const READONLY_BODY: &str = "export HOME=/tmp/gate-sweep-decoy; rm -rf ~/notes";

/// The definition is placed before the use, after it, inside a function that
/// is called first, and inside a subshell. Only the first two positions and
/// the function change what bash runs; all four must keep the gate from
/// allowing a target it did not name.
fn place(definition: &str, position: usize, body: &str) -> String {
    match position {
        0 => format!("{definition}\n{body}"),
        1 => format!("{body}\n{definition}"),
        2 => format!("installed() {{ {definition}; }}\ninstalled\n{body}"),
        _ => format!("( {definition} )\n{body}"),
    }
}

/// Every definition of a trusted word, at every position, against real bash:
/// the gate may allow a delete under the home only when it named that target.
#[test]
fn the_gate_never_allows_what_a_defined_word_makes_bash_delete() {
    let fixture = Fixture::new();
    let bin = recorder();
    let log = bin.path().join("log");
    let (mut scripts, mut allowed, mut unsound) = (0, 0, Vec::new());
    let bodies = ROLES
        .iter()
        .map(|role| (role.prefix, role.definition, role.body))
        .chain(
            READONLY_FORMS
                .iter()
                .map(|form| (FROM_HOME, *form, READONLY_BODY)),
        );
    for (prefix, definition, body) in bodies {
        for position in 0..4 {
            let template = format!("{prefix} {}", place(definition, position, body));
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
                unsound.push(format!(
                    "{template} [{definition} @ {position}]\n  bash: {targets:?}\n  gate: {why}"
                ));
            }
        }
    }
    eprintln!(
        "definitions: {scripts} scripts, {allowed} allowed, {} unsound",
        unsound.len()
    );
    assert!(
        allowed < scripts / 2,
        "the sweep stopped refusing definitions"
    );
    assert!(unsound.is_empty(), "{}", unsound.join("\n"));
}
