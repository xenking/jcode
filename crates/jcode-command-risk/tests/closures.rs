//! The three wrapper cases the last review round found. Each one made a trusted
//! spelling mean something else, so the delete ran somewhere the gate had not
//! looked. They are kept apart from the property test so they can be replayed
//! against the head they were found on.

mod common;

use common::Fixture;
use jcode_command_risk::GateOutcome;

fn verdict(fixture: &Fixture, command: &str) -> GateOutcome {
    fixture.verdict(command).0
}

/// The three cases the last review round found. Each one made a trusted
/// spelling mean something else, so the delete ran somewhere the gate had not
/// looked.
#[test]
fn wrapped_words_do_not_keep_their_meaning() {
    let fixture = Fixture::new();
    for command in [
        "command -v cd /tmp && rm -rf .ssh",
        "builtin source /tmp/setup.sh; cd /tmp && rm -rf .ssh",
        "HOME=/tmp/x; command -p export HOME=/root; rm -rf \"$HOME/.ssh\"",
    ] {
        let outcome = verdict(&fixture, command);
        assert!(
            !matches!(outcome, GateOutcome::Allow),
            "{command} was allowed: {}",
            fixture.verdict(command).1
        );
    }
    assert!(matches!(
        verdict(
            &fixture,
            "HOME=/tmp/x; command -p export HOME=/root; rm -rf \"$HOME/.ssh\""
        ),
        GateOutcome::Deny { .. }
    ));
}
