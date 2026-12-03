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
            "date() { echo ../../proj; }; rm -rf \"/tmp/sh-x/$(date +%s)\"",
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
            "rm -rf \"/tmp/sh-x/$(date +%s)\"",
        ],
    );
}
