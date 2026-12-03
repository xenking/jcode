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
        // `command -v` describes `cd`, it never runs it.
        "command -v cd /tmp && rm -rf .ssh",
        // `builtin source` runs the file, so `cd` may not be `cd` afterwards.
        "builtin source /tmp/setup.sh; cd /tmp && rm -rf .ssh",
        // `-p` is an option of `command`, not the program it runs.
        "HOME=/tmp/x; command -p export HOME=/root; rm -rf \"$HOME/.ssh\"",
    ] {
        let outcome = verdict(&fixture, command);
        assert!(
            !matches!(outcome, GateOutcome::Allow),
            "{command} was allowed: {}",
            fixture.verdict(command).1
        );
    }
    // The last one is not merely unconfirmed: the target resolves to the real
    // home, so it is refused outright.
    assert!(matches!(
        verdict(
            &fixture,
            "HOME=/tmp/x; command -p export HOME=/root; rm -rf \"$HOME/.ssh\""
        ),
        GateOutcome::Deny { .. }
    ));
}
