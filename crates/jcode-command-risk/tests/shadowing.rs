//! Whole-command facts: a definition anywhere removes the meaning the gate
//! gives a word, and a readonly declaration anywhere removes a variable's
//! value. Each case was a way to make a delete look safe while bash deleted
//! something else.

mod common;

use common::Fixture;

#[test]
fn a_definition_anywhere_removes_a_trusted_words_meaning() {
    Fixture::new().check(
        false,
        &[
            // A function named `cd` makes the gate's directory wrong.
            "cd() { :; }; cd /tmp && rm -rf .ssh",
            "function cd { :; }; cd /tmp && rm -rf .ssh",
            // A definition after the body was assessed still changes what the
            // body's `$(date +%s)` prints.
            "f() { rm -rf \"/tmp/$(date +%s)/.ssh\"; }; date() { echo ../root; }; f",
        ],
    );
}

#[test]
fn a_readonly_declaration_anywhere_removes_the_later_value() {
    Fixture::new().check(
        false,
        &[
            // Bash rejects the second assignment and continues with the first.
            "readonly HOME=<HOME>; export HOME=/tmp/x; rm -rf ~/.ssh",
            "readonly HOME=<HOME>; HOME=/tmp/x; rm -rf ~/.ssh",
            "declare -r HOME=<HOME>; export HOME=/tmp/x; rm -rf ~/.ssh",
            "typeset -r HOME=<HOME>; export HOME=/tmp/x; rm -rf ~/.ssh",
            "HOME=<HOME>; readonly HOME; export HOME=/tmp/x; rm -rf ~/.ssh",
            "f() { readonly HOME=<HOME>; }; f; export HOME=/tmp/x; rm -rf ~/.ssh",
        ],
    );
}

#[test]
fn word_lookup_controls_are_each_decided() {
    // `unalias`, `hash -d` and re-enabling a builtin only remove something.
    Fixture::new().check(
        true,
        &[
            "unalias cd; cd /tmp/def-x && rm -rf notes",
            "hash -r; cd /tmp/def-x && rm -rf notes",
            "hash -d date; cd /tmp/def-x && rm -rf notes",
            "enable cd; cd /tmp/def-x && rm -rf notes",
            // `builtin` reaches the real builtin past a function.
            "cd() { :; }; builtin cd /tmp/def-x || exit 1; rm -rf notes",
        ],
    );
    // Each way of overriding a name is treated as a definition.
    Fixture::new().check(
        false,
        &[
            "enable -n cd; cd /tmp && rm -rf .ssh",
            "hash -p /bin/true date; rm -rf \"/tmp/$(date +%s)/.ssh\"",
            "PATH=/tmp/def-x:$PATH; rm -rf \"/tmp/$(date +%s)/.ssh\"",
            "BASH_ENV=/tmp/def-x/env bash -c true",
            "ENV=/tmp/def-x/env sh -c true",
        ],
    );
}

#[test]
fn a_word_no_definition_touches_keeps_its_meaning() {
    Fixture::new().check(
        true,
        &[
            "cd /tmp/def-x && rm -rf .ssh",
            "f() { echo hi; }; f; cd /tmp/def-x && rm -rf notes",
            "readonly V=/tmp/def-x; rm -rf /tmp/def-x/notes",
        ],
    );
}
