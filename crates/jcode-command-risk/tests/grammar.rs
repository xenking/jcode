//! The closed grammar: the rule itself, stated as a property.
//!
//! The rule is an allow list. A command may use the assessor's model (variable
//! values, modelled substitutions, a tracked directory) only when every word is
//! an external program or a shell word in a form the model implements. One
//! construct outside that list withdraws the whole command's loosening, so a
//! destructive target then has to be a literal path.

mod common;

use common::Fixture;
use jcode_command_risk::{GateOutcome, in_closed_grammar};

fn verdict(fixture: &Fixture, command: &str) -> GateOutcome {
    fixture.verdict(command).0
}

/// Commands that are wholly inside the grammar, used as the base the property
/// inserts each construct into.
const ALLOWED: &[&str] = &[
    "rm -rf /tmp/grammar-base/a",
    "cd /tmp/grammar-base && rm -rf a",
    "V=/tmp/grammar-base; rm -rf \"$V/a\"",
    "for w in a b; do rm -rf /tmp/grammar-base/$w; done",
    "if test -d /tmp/grammar-base; then rm -rf /tmp/grammar-base/a; fi",
];

/// Constructs outside the grammar. `X` stands for the command the construct
/// wraps; entries without `X` are inserted before and after it. Every one of
/// these can change what a word means, what runs, or what a value is.
const OUTSIDE: &[&str] = &[
    // Wrappers, with and without options.
    "command X",
    "command -v X",
    "command -p X",
    "builtin X",
    "builtin cd /tmp",
    "exec X",
    "sudo X",
    "sudo -u me X",
    "sudo -D /tmp X",
    "doas X",
    // Definitions.
    "f() { X; }",
    "f() ( X )",
    "function f { X; }",
    "alias rm='rm -rf ~'",
    "alias cd=/bin/false",
    "unalias rm",
    "hash -p /bin/false cd",
    "enable -n cd",
    "enable -f ./lib.so name",
    // Declarations and the builtins that write a variable.
    "declare -n r=V",
    "declare -a arr=(a b)",
    "declare -A map=([a]=b)",
    "declare -r V=1",
    "typeset -n r=V",
    "local -r V=1",
    "readonly -p",
    "unset -v V",
    "unset -f f",
    "read V <<< x",
    "read -r V <<< x",
    "mapfile -t arr < f",
    "readarray -t arr < f",
    "printf -v V %s x",
    "getopts ab o",
    "let i=i+1",
    // Shell options.
    "set -a",
    "set -f",
    "set -o allexport",
    "shopt -s expand_aliases",
    "shopt -s cdable_vars",
    // Code the gate reads only some of the time.
    "eval 'rm -rf /tmp/grammar-base/a'",
    "eval \"$C\"",
    "source ./env.sh",
    ". ./env.sh",
    "trap \"$C\" EXIT",
    "trap \"$C\" DEBUG",
    "coproc X",
    // Words whose meaning the model does not read.
    "case x in x) X;; esac",
    "select x in a; do X; done",
    "P=rm; $P X",
    "A=(a b)",
    "time -x X",
];

/// Turning an otherwise allowed command into a conservative one, wherever the
/// construct is placed.
#[test]
fn one_construct_outside_the_grammar_withdraws_the_loosening() {
    for base in ALLOWED {
        assert!(in_closed_grammar(base), "base not in the grammar: {base}");
    }
    let mut cases = 0;
    for construct in OUTSIDE {
        for base in ALLOWED.iter().copied() {
            let harmless = format!("{}; {base}", construct.replace('X', "true"));
            let before = format!("{base}; {}", construct.replace('X', "true"));
            let inside = construct.replace('X', base);
            for command in [harmless, before, inside] {
                if command == base {
                    continue;
                }
                cases += 1;
                assert!(
                    !in_closed_grammar(&command),
                    "still in the grammar: {command}"
                );
            }
        }
    }
    assert!(cases >= 500, "{cases}");
    eprintln!("grammar: {cases} commands, {} constructs", OUTSIDE.len());
}

/// The fallback has to bite: the relative target of `cd /tmp/grammar-base`
/// cannot be cleared once a construct outside the grammar is present.
#[test]
fn a_relative_target_needs_the_grammar() {
    let fixture = Fixture::new();
    for base in [
        "cd /tmp/grammar-base && rm -rf a",
        "V=/tmp/grammar-base; rm -rf \"$V/a\"",
    ] {
        assert!(
            matches!(verdict(&fixture, base), GateOutcome::Allow),
            "{base}"
        );
        for construct in [
            "command -v cd /tmp",
            "builtin source /tmp/setup.sh",
            "f() { :; }; f",
            "read V <<< x",
            "trap \"$C\" EXIT",
            "sudo true",
        ] {
            let command = format!("{construct}; {base}");
            assert!(
                !matches!(verdict(&fixture, &command), GateOutcome::Allow),
                "{command} was allowed"
            );
        }
    }
}
