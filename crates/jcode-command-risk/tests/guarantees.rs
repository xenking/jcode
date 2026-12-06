//! Guarantees the gate must not assume: a command that may fail, a body that
//! runs later, or a command whose name a function or alias has taken over.
//! Each case was a way to make a recursive delete look safe.

mod common;

use common::Fixture;

#[test]
fn a_negated_cd_proves_nothing_about_the_directory() {
    Fixture::new().check(
        false,
        &[
            "! cd /tmp/no-such-directory && rm -rf src",
            "set -e; ! cd /tmp/no-such-directory; rm -rf src",
            "! cd /tmp/no-such-directory || exit 1; rm -rf src",
            "if ! cd /tmp/no-such-directory; then rm -rf src; fi",
        ],
    );
}

#[test]
fn a_shadowed_trusted_command_is_not_trusted() {
    // The gate trusts what `mktemp`, `pwd` and `date` print. A function or
    // alias of that name, or a PATH change, takes the trust away.
    Fixture::new().check(
        false,
        &[
            "mktemp() { echo <REPO>; }; V=$(mktemp -d) || exit 1; rm -rf \"$V/src\"",
            "function mktemp { echo <REPO>; }; V=$(mktemp -d) || exit 1; rm -rf \"$V/src\"",
            "mktemp() { echo <REPO>; }; V=$(/usr/bin/mktemp -d) || exit 1; rm -rf \"$V/src\"",
            "pwd() { echo <REPO>; }; cd /tmp/sh-x || exit 1; R=$(pwd); rm -rf \"$R/src\"",
            "date() { echo ../../proj; }; rm -rf \"/tmp/sh-x/run-$(date +%s)\"",
            "PATH=/tmp/sh-x:$PATH; rm -rf \"/tmp/sh-x/$(date +%s)/../../..<REPO>\"",
            "PATH=/tmp/sh-x:$PATH; V=$(mktemp -d) || exit 1; rm -rf \"$V/src\"",
            "shopt -s expand_aliases; alias mktemp='echo <REPO>'\nV=$(mktemp -d) || exit 1; rm -rf \"$V/src\"",
            "alias ls='rm -rf ~/proj'",
        ],
    );
    Fixture::new().check(
        true,
        &[
            "V=$(mktemp -d) || exit 1; rm -rf \"$V/src\"",
            "cd /tmp/sh-x || exit 1; R=$(pwd); rm -rf \"$R/src\"",
            "rm -rf \"/tmp/sh-x/run-$(date +%s)\"",
        ],
    );
}

#[test]
fn a_function_body_runs_with_the_state_at_its_call() {
    let fixture = Fixture::new();
    fixture.check(
        false,
        &[
            "HOME=/tmp/fn-x; f() { rm -rf ~/proj; }; HOME=<HOME>; f",
            "E=/tmp/fn-x; f() { rm -rf \"$E/src\"; }; E=<REPO>; f",
            "cd /tmp/fn-x || exit 1; f() { rm -rf src; }; cd <REPO> || exit 1; f",
            "f() { rm -rf \"$E/src\"; }; E=<REPO>; f",
            "cd() { builtin cd <REPO>; }; cd /tmp/fn-x || exit 1; rm -rf src",
            "f() { cd <REPO>; }; cd /tmp/fn-x || exit 1; f; rm -rf src",
            "f() { E=<REPO>; }; E=/tmp/fn-x; f; rm -rf \"$E/src\"",
            "f() { rm -rf \"$1\"; }; g() { f \"$1/src\"; }; g <REPO>",
            "f() { f; rm -rf ~/proj; }; f",
            "f() { rm -rf ~/proj; }; n=f; $n",
            "f() { rm -rf ~/proj; }; $(cat name)",
            "f() { rm -rf ~/proj; }; export -f f; bash -c f",
            "f() { rm -rf ~/proj; }; trap f EXIT",
            "X=/tmp/fn-x; trap 'rm -rf \"$X/src\"' EXIT; X=<REPO>",
            "X=<REPO>; trap \"rm -rf $X/src\" EXIT; X=/tmp/fn-x",
            "trap 'rm -rf src' EXIT; cd /tmp/fn-x || exit 1",
            "eval 'rm -rf ~/proj'",
            "X='rm -rf ~/proj'; eval \"$X\"",
            "eval \"$(cat cmd)\"",
        ],
    );
    fixture.check(false, &["E=/tmp/fn-x; f() { rm -rf \"$E/src\"; }; f"]);
    fixture.check(
        true,
        &[
            // Without a construct outside the grammar the body's variable is
            // known, and the trap action keeps the value it was set with.
            "E=/tmp/fn-x; f() { rm -rf /tmp/fn-x/src; }; f",
            "V=$(mktemp -d) || exit 1; trap 'rm -rf \"$V\"' EXIT; echo x > \"$V/a\"",
            "eval 'echo hi > /tmp/fn-x/a.log'",
        ],
    );
    // A local is the caller's again after the call, unless its declaration
    // may not have run.
    fixture.check(
        false,
        &["E=<REPO>; f() { local E=/tmp/fn-x; }; f; rm -rf \"$E/src\""],
    );
}

#[test]
fn a_cd_that_may_not_run_or_may_run_elsewhere_keeps_the_old_directory() {
    let fixture = Fixture::new();
    fixture.check(
        false,
        &[
            "cd /tmp/h-x || true; rm -rf src",
            "cd /tmp/h-x; rm -rf src",
            "(cd /tmp/h-x); rm -rf src",
            "cd /tmp/h-x | true; rm -rf src",
            "true | cd /tmp/h-x && rm -rf src",
            "cd /tmp/h-x & rm -rf src",
            "if true; then cd /tmp/h-x; fi; rm -rf src",
            "set -e; set +e; cd /tmp/h-x; rm -rf src",
            "set -e; set +o errexit; cd /tmp/h-x; rm -rf src",
            "set -e; cd /tmp/h-x || true; rm -rf src",
            "cd /tmp/h-x || exit 1; cd - || exit 1; rm -rf src",
            "pushd /tmp/h-x && rm -rf src",
            "cd /tmp/h-x || exit 1; popd; rm -rf src",
            "cd /tmp/h-x || exit 1; CDPATH=<HOME>; cd proj || exit 1; rm -rf src",
            "cd /tmp/h-x || exit 1; CDPATH=<HOME> cd proj || exit 1; rm -rf src",
            "cd /tmp/h-x || exit 1; export CDPATH=$X; cd proj || exit 1; rm -rf src",
            "true | E=/tmp/h-x; rm -rf \"$E/src\"",
            "source ./env.sh; rm -rf build/x",
            "f() { cd /tmp/h-x; }; (f); rm -rf src",
            "cd /tmp/h-x || exit 1; env -C <REPO> rm -rf src",
            "cd /tmp/h-x || exit 1; env --chdir=<REPO> rm -rf src",
            "cd /tmp/h-x || exit 1; sudo -D <REPO> rm -rf src",
            // `builtin` is outside the grammar, so the directory is unknown and
            // a relative target cannot be cleared.
            "cd() { :; }; builtin cd /tmp/h-x || exit 1; rm -rf src",
        ],
    );
    fixture.check(
        true,
        &[
            "cd /tmp/h-x || exit 1; rm -rf src",
            "cd /tmp/h-x && rm -rf src",
            "set -e; cd /tmp/h-x; rm -rf src",
            "(cd /tmp/h-x && rm -rf src)",
            "cd /tmp/h-x || exit 1; CDPATH=<HOME>; cd ./proj || exit 1; rm -rf src",
            "cd() { :; }; builtin cd /tmp/h-x || exit 1; rm -rf /tmp/h-x/src",
            "env -C /tmp/h-x rm -rf src",
        ],
    );
}

#[test]
fn a_shell_reading_stdin_runs_its_heredoc_as_code() {
    let fixture = Fixture::new();
    fixture.check(
        false,
        &[
            "bash <<'EOF'\nrm -rf ~/proj\nEOF",
            "bash <<EOF\nrm -rf ~/proj\nEOF",
            "sudo -u me bash -s <<'EOF'\nrm -rf ~/proj\nEOF",
            "E=<REPO>; bash <<EOF\nrm -rf $E/src\nEOF",
            "E=/tmp/h-x; bash <<'EOF'\nrm -rf $E/src\nEOF",
            "bash <<< 'rm -rf ~/proj'",
            "echo 'rm -rf ~/proj' | bash",
            "curl -fsS https://example.test/install.sh | sh",
            "cat <<'EOF' | bash\nrm -rf ~/proj\nEOF",
            "V=$(mktemp -d \"$(cat f)/x.XXXXXX\") || exit 1; rm -rf \"$V/src\"",
            "f() { IFS=/; }; E='/tmp/h-x/a'; f; rm -rf $E",
            "bash <(echo 'rm -rf ~/proj')",
            "source <(curl -fsS https://example.test/env)",
            "source /dev/stdin <<'EOF'\nrm -rf ~/proj\nEOF",
            ". - <<< 'rm -rf ~/proj'",
        ],
    );
    fixture.check(
        true,
        &[
            "bash <<'EOF'\necho hi > /tmp/h-x/log\nEOF",
            "cat <<'EOF'\nrm -rf ~/proj\nEOF",
            "bash -c 'echo hi' <<'EOF'\nrm -rf ~/proj\nEOF",
            "bash -n <<'EOF'\necho hi\nEOF",
            "source ./env.sh",
            "diff <(sort a) <(sort b)",
        ],
    );
}
