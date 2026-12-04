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
    // Each of them is outside the grammar, so the command falls back: the
    // target must be literal for the delete to run without a reflection.
    Fixture::new().check(
        true,
        &[
            "unalias cd; cd /tmp/def-x && rm -rf /tmp/def-x/notes",
            "hash -r; cd /tmp/def-x && rm -rf /tmp/def-x/notes",
            "hash -d date; cd /tmp/def-x && rm -rf /tmp/def-x/notes",
            "enable cd; cd /tmp/def-x && rm -rf /tmp/def-x/notes",
            // `builtin` reaches the real builtin past a function.
            "cd() { :; }; builtin cd /tmp/def-x || exit 1; rm -rf /tmp/def-x/notes",
        ],
    );
    // Each way of overriding a name is treated as a definition.
    Fixture::new().check(
        false,
        &[
            "enable -n cd; cd /tmp && rm -rf .ssh",
            "hash -p /bin/true date; rm -rf \"/tmp/$(date +%s)/.ssh\"",
            "PATH=/tmp/def-x:$PATH; rm -rf \"/tmp/def-x/log-$(date +%s)\"",
            "BASH_ENV=/tmp/def-x/env bash -c true",
            "ENV=/tmp/def-x/env sh -c true",
        ],
    );
}

#[test]
fn a_control_outside_the_grammar_needs_a_literal_target() {
    // These controls do not shadow `cd`, but they are outside the grammar, so
    // the walk may not assume the directory they leave behind. A relative
    // target is refused until it is spelled out.
    Fixture::new().check(
        false,
        &[
            "unalias cd; cd /tmp/def-x && rm -rf notes",
            "hash -r; cd /tmp/def-x && rm -rf notes",
            "hash -d date; cd /tmp/def-x && rm -rf notes",
            "enable cd; cd /tmp/def-x && rm -rf notes",
            "cd() { :; }; builtin cd /tmp/def-x || exit 1; rm -rf notes",
        ],
    );
}

#[test]
fn a_word_no_definition_touches_keeps_its_meaning() {
    Fixture::new().check(
        true,
        &[
            "cd /tmp/def-x && rm -rf .ssh",
            "f() { echo hi; }; f; cd /tmp/def-x && rm -rf /tmp/def-x/notes",
            "readonly V=/tmp/def-x; rm -rf /tmp/def-x/notes",
        ],
    );
    // A function definition is outside the grammar, so the directory it leaves
    // behind is unknown and a relative target is refused.
    Fixture::new().check(
        false,
        &["f() { echo hi; }; f; cd /tmp/def-x && rm -rf notes"],
    );
}

#[test]
fn a_definition_in_later_text_is_still_whole_command() {
    Fixture::new().check(
        false,
        &[
            // Literal eval text and a trap action run in this shell.
            "cd /tmp && rm -rf .ssh; eval 'cd() { :; }'",
            "cd /tmp && rm -rf .ssh; trap 'cd() { :; }' EXIT",
            "rm -rf \"/tmp/$(date +%s)/.ssh\"; eval 'date() { echo ../root; }'",
            // A double-quoted definition has no expansion, so it is readable.
            "eval \"cd() { :; }\"; cd /tmp && rm -rf .ssh",
        ],
    );
}

#[test]
fn path_changes_are_read_in_the_order_they_run() {
    Fixture::new().check(
        false,
        &[
            // A path lookup after PATH changed.
            "PATH=/tmp/def-x:$PATH; rm -rf \"/tmp/def-x/log-$(date +%s)\"",
            // A body is written before the change but may run after it.
            "f() { rm -rf \"/tmp/def-x/log-$(date +%s)\"; }; PATH=/tmp/def-x:$PATH; f",
            "trap 'rm -rf \"/tmp/def-x/log-$(date +%s)\"' EXIT; PATH=/tmp/def-x:$PATH",
        ],
    );
    Fixture::new().check(
        true,
        &[
            // The substitution ran before PATH changed.
            "rm -rf \"/tmp/def-x/log-$(date +%s)\"; PATH=/tmp/def-x:$PATH",
            // A word that merely spells PATH is not an assignment.
            "echo PATH; rm -rf \"/tmp/def-x/log-$(date +%s)\"",
        ],
    );
}

#[test]
fn declaration_and_lookup_forms_are_each_read() {
    Fixture::new().check(
        false,
        &[
            "builtin readonly HOME=<HOME>; export HOME=/tmp/x; rm -rf ~/.ssh",
            "declare -r HOME=<HOME>; declare HOME=/tmp/x; rm -rf ~/.ssh",
            "f() { local -r HOME=<HOME>; }; f; HOME=/tmp/x; rm -rf ~/.ssh",
            "unset PATH; rm -rf \"/tmp/$(date +%s)/.ssh\"",
            "printf -v BASH_ENV /tmp/def-x/env; bash -c true",
            "hash -p /bin/false date; rm -rf \"/tmp/$(date +%s)/.ssh\"",
            "hash -p /bin/false date; command date +%s > /dev/null; rm -rf \"/tmp/$(date +%s)/.ssh\"",
            // A disabled builtin cannot be reached with `builtin` either.
            "enable -n cd; builtin cd /tmp || exit 1; rm -rf .ssh",
            // A DEBUG trap runs before later commands, so its runtime action
            // may define the word they use.
            "X='cd() { :; }'; trap \"$X\" DEBUG; cd /tmp && rm -rf .ssh",
            "trap 'cd() { :; }' DEBUG; cd /tmp && rm -rf .ssh",
            // A trap that runs before later commands may source a file the
            // gate cannot read.
            "trap 'source ./env.sh' DEBUG; cd /tmp && rm -rf .ssh",
            // A sourced file may define the word a later command uses.
            "source ./env.sh; cd /tmp && rm -rf .ssh",
            // Code a function runs later may source one before this use.
            "f() { source ./env.sh; }; cd /tmp && rm -rf .ssh",
            // A wrapper that runs the builtin in this shell moves too.
            "cd /tmp/def-x || exit 1; time cd <HOME>; rm -rf .ssh",
            "cd /tmp/def-x || exit 1; time -p cd <HOME>; rm -rf .ssh",
            "cd /tmp/def-x || exit 1; command -p cd <HOME>; rm -rf .ssh",
        ],
    );
    Fixture::new().check(
        true,
        &[
            // Printing a declaration declares nothing.
            "readonly -p; rm -rf /tmp/def-x/notes",
            "declare -p HOME; rm -rf /tmp/def-x/notes",
            "builtin cd /tmp/def-x || exit 1; rm -rf /tmp/def-x/notes",
            // A trap that only runs at exit cannot change an earlier word. It
            // is outside the grammar either way, so the target is literal.
            "X='cd() { :; }'; trap \"$X\" EXIT; cd /tmp && rm -rf /tmp/def-x/notes",
            // A source after the delete cannot change it.
            "cd /tmp/def-x && rm -rf /tmp/def-x/notes; source ./env.sh",
            // A wrapper that does not move leaves the known directory.
            "cd /tmp/def-x || exit 1; time true; rm -rf .ssh",
            "cd /tmp/def-x || exit 1; command -p cd /tmp/def-y || exit 1; rm -rf /tmp/def-x/notes",
        ],
    );
    // The same commands with a relative target fall back to the conservative
    // mode, where only a literal path can be cleared.
    Fixture::new().check(
        false,
        &[
            "builtin cd /tmp/def-x || exit 1; rm -rf notes",
            "X='cd() { :; }'; trap \"$X\" EXIT; cd /tmp && rm -rf .ssh",
            "cd /tmp/def-x && rm -rf notes; source ./env.sh",
            "cd /tmp/def-x || exit 1; command -p cd /tmp/def-y || exit 1; rm -rf .ssh",
        ],
    );
}

#[test]
fn another_users_home_is_not_a_path_under_the_working_directory() {
    let root = tempfile::tempdir().unwrap();
    let ctx = jcode_command_risk::RiskContext {
        working_dir: Some(root.path().into()),
        home_dir: Some("/home/example".into()),
        ..Default::default()
    };
    // Whatever user `~name` is, the shell expands it to a home directory,
    // never to a path under the working directory.
    for command in [
        "rm -rf ~root/.ssh",
        "D=~root; rm -rf \"$D/.ssh\"",
        "cmd > ~root/out",
        "rm -rf ~+/.ssh",
        "find ~root -delete",
    ] {
        let assessment = jcode_command_risk::assess(command, &ctx);
        assert!(
            !assessment.runs_immediately(),
            "{command}: {}",
            assessment.explanation()
        );
    }
    // The gate's own home forms keep their meaning.
    assert_eq!(
        jcode_command_risk::assess("rm -rf ~", &ctx).level,
        jcode_command_risk::RiskLevel::Catastrophic
    );
    for command in ["rm -rf ./notes", "rm -rf ~/notes", "cmd > ./out"] {
        let assessment = jcode_command_risk::assess(command, &ctx);
        assert!(
            assessment.runs_immediately(),
            "{command}: {}",
            assessment.explanation()
        );
    }
}

#[test]
fn cdable_vars_makes_a_relative_cd_target_unknown() {
    let root = tempfile::tempdir().unwrap();
    let ctx = jcode_command_risk::RiskContext {
        working_dir: Some(root.path().into()),
        home_dir: Some("/home/example".into()),
        ..Default::default()
    };
    // `cd NAME` may enter `$NAME`, not a directory under the working
    // directory, so the later relative delete has no known directory.
    for command in [
        "shopt -s cdable_vars; proj=/home/example/proj; cd proj && rm -rf src",
        "shopt -s cdable_vars; cd proj && rm -rf src",
        "f() { shopt -s cdable_vars; }; f; cd proj && rm -rf src",
    ] {
        let assessment = jcode_command_risk::assess(command, &ctx);
        assert!(
            !assessment.runs_immediately(),
            "{command}: {}",
            assessment.explanation()
        );
    }
    // Without the option, or with an explicit target, the directory is known.
    for command in [
        "proj=/home/example/proj; cd proj && rm -rf src",
        "shopt -s cdable_vars; cd /tmp/def-x || exit 1; rm -rf /tmp/def-x/notes",
    ] {
        let assessment = jcode_command_risk::assess(command, &ctx);
        assert!(
            assessment.runs_immediately(),
            "{command}: {}",
            assessment.explanation()
        );
    }
}
