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
