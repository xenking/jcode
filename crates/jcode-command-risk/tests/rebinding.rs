//! Adversarial tests for same-command variables: rebinding HOME and the
//! temporary roots, unchecked `mktemp`, and variables bound to literals.
//!
//! The home directory and its project are real directories outside every
//! temporary root, so the gate sees a Git checkout where a user's would be.

mod common;

use common::Fixture;
use jcode_command_risk::GateOutcome;
use std::path::Path;

fn same_outcome(fixture: &Fixture, a: &str, b: &str) {
    fixture.same_outcome(a, b);
}

#[test]
fn the_fixture_project_is_protected_by_its_literal_path() {
    let fixture = Fixture::new();
    fixture.check(false, &["rm -rf ~/proj", "rm -rf <REPO>/src", "rm -rf src"]);
    fixture.check(true, &["rm -rf ~/notes/old", "echo x > ~/proj/app.log"]);
}

#[test]
fn rebinding_alone_is_not_a_finding() {
    Fixture::new().check(
        true,
        &[
            "HOME=/tmp/x cargo test",
            "HOME=<REPO> cargo test",
            "HOME=$UNKNOWN cargo test",
            "env HOME=<HOME>/other cargo test",
            "export TMPDIR=<REPO>/tmp",
            "export HOME=$(cat file)",
            "JCODE_SCRATCH_DIR=<REPO> cargo test",
            "TMPDIR=$PWD/../tmp HOME=$PWD/../home cargo test > /tmp/rebinding-fixture/x.log",
            "for HOME in a b; do echo $HOME; done",
        ],
    );
}

#[test]
fn an_exported_home_is_used_for_later_expansion() {
    let fixture = Fixture::new();
    fixture.check(
        true,
        &[
            "export HOME=/tmp/rebinding-x; rm -rf ~/proj",
            "HOME=/tmp/rebinding-x; rm -rf ~/proj",
            "export HOME=/tmp/rebinding-x; rm -rf \"$HOME/proj\"",
            "export HOME=/tmp/rebinding-x; cd && rm -rf proj",
            "export HOME=/tmp/rebinding-x; (rm -rf ~/proj)",
            "E=/tmp/rebinding-x; export HOME=$E; rm -rf ~/proj",
        ],
    );
    let (verdict, _) = fixture.verdict("export HOME=/etc; rm -rf ~");
    assert!(matches!(verdict, GateOutcome::Deny { .. }));
    fixture.check(
        false,
        &[
            "export HOME=<HOME>/x/..; rm -rf ~/proj",
            "export HOME=$UNKNOWN; rm -rf ~/proj",
            "export HOME=$(cat file); rm -rf ~/proj",
        ],
    );
}

#[test]
fn a_scoped_or_uncertain_rebinding_keeps_the_real_home() {
    Fixture::new().check(
        false,
        &[
            "HOME=/tmp/x true; rm -rf ~/proj",
            "env HOME=/tmp/x true; rm -rf ~/proj",
            "HOME=/tmp/x true; cd; rm -rf proj",
            "(export HOME=/tmp/x); rm -rf ~/proj",
            "false && export HOME=/tmp/x; rm -rf ~/proj",
            "if false; then export HOME=/tmp/x; fi; rm -rf ~/proj",
            "while false; do export HOME=/tmp/x; done; rm -rf ~/proj",
            "f() { export HOME=/tmp/x; }; rm -rf ~/proj",
            "function f { export HOME=/tmp/x; }; rm -rf ~/proj",
            "export HOME=/tmp/x | true; rm -rf ~/proj",
            "export HOME=/tmp/x & rm -rf ~/proj",
            "P=~/proj; export HOME=/tmp/x; rm -rf $P",
        ],
    );
}

#[test]
fn every_later_rebinding_of_home_is_followed() {
    Fixture::new().check(
        false,
        &[
            "export HOME=/tmp/x; HOME=<HOME>; rm -rf ~/proj",
            "export HOME=/tmp/x; builtin export HOME=<HOME>; rm -rf ~/proj",
            "export HOME=/tmp/x; command export HOME=<HOME>; rm -rf ~/proj",
            "export HOME=/tmp/x; HOME+=/../..<HOME>; rm -rf ~/proj",
            "export HOME=/tmp/x; declare -n r=HOME; r=<HOME>; rm -rf ~/proj",
            "export HOME=/tmp/x; IFS= read -r HOME < f; rm -rf ~/proj",
            "export HOME=/tmp/x; printf -v HOME %s <HOME>; rm -rf ~/proj",
            "export HOME=/tmp/x; unset HOME; rm -rf ~/proj",
            "export HOME=/tmp/x; HOME=<HOME> :; rm -rf ~/proj",
            "export HOME=/tmp/x; eval 'HOME=<HOME>'; rm -rf ~/proj",
            "export HOME=/tmp/x; source ./env.sh; rm -rf ~/proj",
            "export HOME=/tmp/x; f() { HOME=<HOME>; }; f; rm -rf ~/proj",
            "export HOME=/tmp/x; for i in a; do HOME=<HOME>; done; rm -rf ~/proj",
            "export HOME=/tmp/x; while read HOME; do :; done < f; rm -rf ~/proj",
            "for HOME in /tmp/x <HOME>; do rm -rf ~/proj; done",
        ],
    );
}

#[test]
fn temporary_roots_rebound_to_a_project_protect_the_project() {
    Fixture::new().check(
        false,
        &[
            "export TMPDIR=<REPO>; rm -rf \"$TMPDIR/src\"",
            "TMPDIR=<REPO>; rm -rf \"$TMPDIR/src\"",
            "export JCODE_SCRATCH_DIR=<REPO>; rm -rf \"$JCODE_SCRATCH_DIR/src\"",
            "export TMPDIR=$UNKNOWN; rm -rf \"$TMPDIR/cache\"",
        ],
    );
}

#[test]
fn variable_writing_builtins_cannot_reuse_an_old_value() {
    let fixture = Fixture::new();
    fixture.check(
        false,
        &[
            "V=$(mktemp -d) || exit 1; printf -vV %s \"$HOME\"; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; printf -v V %s \"$HOME\"; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; printf '%n' V; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; printf '%02n' V; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; printf \"$FORMAT\" V; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; read -r V; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; mapfile V; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; readarray V; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; getopts x V; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; declare -n W=V; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; typeset -n W=V; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; local -n W=V; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; export -n V; rm -rf \"$V/.ssh\"",
        ],
    );
    fixture.check(
        true,
        &[
            "V=$(mktemp -d) || exit 1; printf -- '%s %%n\\n' -v; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; printf '{}\\n' > \"$V/data.json\"",
        ],
    );
}

#[test]
fn parameter_and_arithmetic_assignments_are_outside_the_grammar() {
    Fixture::new().check(
        false,
        &[
            "V=$(mktemp -d) || exit 1; : $((V=0)); rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; : $[V=0]; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; ((V=0)); rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; let V=0; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; : \"${V:=x}\"; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; : \"${V=x}\"; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; : \"${HOME:V=0}\"; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; [[ 0 -eq V=0 ]]; rm -rf \"$V/.ssh\"",
            "V=$(mktemp -d) || exit 1; : <<EOF\n$((V=0))\nEOF\nrm -rf \"$V/.ssh\"",
        ],
    );
}

#[test]
fn unchecked_mktemp_does_not_hide_nonrecursive_mutation_of_protected_paths() {
    let fixture = Fixture::new();
    fixture.check(
        false,
        &[
            "V=$(mktemp -d); rm -f \"$V$HOME/.ssh/id_ed25519\"",
            "V=$(mktemp -d); : > \"$V$HOME/.ssh/id_ed25519\"",
            "V=$(mktemp -d); : >> \"$V$HOME/.ssh/id_ed25519\"",
            "V=$(mktemp -d); W=$V$HOME; truncate -s 0 \"$W/.ssh/id_ed25519\"",
            "V=$(mktemp -d); mv file \"${V?}$HOME/.ssh/id_ed25519\"",
            "V=$(mktemp -d); cp file \"$V$HOME/.ssh/id_ed25519\"",
        ],
    );
    fixture.check(
        true,
        &[
            "V=$(mktemp -d); rm -f \"$V\"",
            "V=$(mktemp -d); : > \"${V:?}/app.log\"",
            "V=$(mktemp -d) || exit 1; : > \"$V/app.log\"",
        ],
    );
}

#[test]
fn unchecked_mktemp_refuses_mutations_below_it() {
    let fixture = Fixture::new();
    let (verdict, explanation) = fixture.verdict("V=$(mktemp -d); rm -rf \"$V/home\"");
    assert!(
        matches!(verdict, GateOutcome::Reflect { .. }),
        "{explanation}"
    );
    assert!(explanation.contains("|| exit 1"), "{explanation}");
    fixture.check(
        false,
        &[
            "V=$(mktemp -d); rm -rf \"$V\"/*",
            "V=$(mktemp -d); rm -rf \"$V/\"",
            "V=$(mktemp -d); rm -rf ${V}/x",
            "V=$(mktemp -d); rm -r \"$V/x\"",
            "V=$(mktemp -d); rm --recursive \"$V/x\"",
            "V=$(mktemp -d); find \"$V/x\" -delete",
            "V=$(mktemp -d); find $V -delete",
            "V=$(mktemp -d); W=$V/x; rm -rf \"$W\"",
            "V=$(mktemp -d); export TMPDIR=$V; rm -rf \"$TMPDIR/x\"",
            "HOME=$(mktemp -d); rm -rf ~/x",
            "V=$(mktemp -d) || exit 1; V=$(mktemp -d); rm -rf \"$V/x\"",
            "local V=$(mktemp -d) || exit 1; rm -rf \"$V/x\"",
            "V=$(mktemp -d); cd \"$V\"; rm -rf src",
            "V=$(mktemp -d); echo x > \"$V/app.log\"",
            "V=$(mktemp -d); rm -f \"$V/app.log\"",
        ],
    );
    fixture.check(
        true,
        &[
            "V=$(mktemp -d) || exit 1; rm -rf \"$V/home\"",
            "V=$(mktemp -d) && rm -rf \"$V/home\"",
            "set -e; V=$(mktemp -d); rm -rf \"$V/home\"",
            "V=$(mktemp -d); rm -rf \"$V\"",
            "V=$(mktemp -d); rm -rf \"${V:?}/home\"",
            "V=$(mktemp -d) || exit 1; mkdir -p \"$V/x\" && cp a.txt \"$V/x/\"",
            "V=$(mktemp -d); V=/tmp/rebinding-fixture/v; rm -rf \"$V/home\"",
            "V=$(mktemp -d) || exit 1; HOME=\"$V/home\" TMPDIR=\"$V/tmp\" cargo test > \"$V/test.log\"",
        ],
    );
}

#[test]
fn a_literal_variable_gets_the_literal_verdict() {
    let fixture = Fixture::new();
    for (variable, literal) in [
        ("E=<REPO>; rm -rf $E/src", "rm -rf <REPO>/src"),
        (
            "E=<HOME>/notes; rm -rf \"$E/old\"",
            "rm -rf <HOME>/notes/old",
        ),
        ("E=<HOME>/notes; cmd > $E/x.log", "cmd > <HOME>/notes/x.log"),
        ("E=/etc; rm -rf $E", "rm -rf /etc"),
        (
            "E=<REPO>; rm -f \"$E/Cargo.toml\"",
            "rm -f <REPO>/Cargo.toml",
        ),
        ("R=$PWD; cd /tmp; rm -rf \"$R/src\"", "rm -rf <REPO>/src"),
        ("R=$(pwd); cd /tmp; rm -rf \"$R/src\"", "rm -rf <REPO>/src"),
        (
            "cd /tmp/rebinding-fixture/w || exit 1; R=$PWD; rm -rf \"$R/x\"",
            "rm -rf /tmp/rebinding-fixture/w/x",
        ),
    ] {
        same_outcome(&fixture, variable, literal);
    }
    fixture.check(
        true,
        &[
            "source_root=\"$PWD\"; cd \"$(<file)\"; cmd > \"$source_root/.build/x.log\"",
            "E=<HOME>/notes; cmd > $E/x.log 2> $E/err.log",
            "E=/tmp/rebinding-x; ( E=<REPO> ); rm -rf $E/src",
        ],
    );
}

#[test]
fn opaque_values_taint_only_the_operands_that_use_them() {
    Fixture::new().check(
        false,
        &[
            "E=$(cat file); rm -rf $E/x",
            "E=/tmp/x$(cat file); rm -rf \"$E\"",
            "E=$(echo /tmp/x); rm -rf $E",
            "E=/tmp/x; E=$(cat file); rm -rf $E/x",
            "E=/tmp/x; E+=/../..<REPO>; rm -rf $E/src",
            "E=/tmp/x; f() { E=<REPO>; }; f; rm -rf $E/src",
            "for E in /tmp/x <REPO>; do rm -rf $E/src; done",
            "E=/tmp/x true; rm -rf $E/src",
            "cd \"$(<file)\"; R=$PWD; rm -rf \"$R/src\"",
            "cd /tmp/rebinding-fixture/w && R=$PWD; rm -rf \"$R/x\"",
            "cd \"$(<file)\"; rm -rf src",
            "E=/tmp/x; rm -rf $E/../..<REPO>",
            "E='/tmp/x <REPO>'; rm -rf $E",
            "E=/tmp/rebinding-fixture/l; ln -s <REPO> $E; rm -rf $E/src",
        ],
    );
}

#[test]
fn deleting_a_project_checkout_is_refused_and_outside_paths_are_not() {
    let fixture = Fixture::new();
    fixture.check(
        false,
        &[
            "rm -rf <REPO>",
            "rm -rf <REPO>/src/generated",
            "rm -rf ~/proj/*",
        ],
    );
    fixture.check(
        true,
        &[
            "rm -rf <REPO>/target",
            "rm -rf <REPO>/node_modules",
            "rm -rf ~/notes",
            "rm -rf /home/rebinding-other/project",
        ],
    );
    assert!(Path::new(&fixture.repo()).join(".git").exists());
}
