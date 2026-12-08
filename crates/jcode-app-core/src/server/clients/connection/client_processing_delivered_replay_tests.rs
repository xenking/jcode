use super::delivered_replay_is_reminder_only;

#[test]
fn reminder_only_replay_is_suppressed() {
    assert!(delivered_replay_is_reminder_only("", 0));
    assert!(delivered_replay_is_reminder_only("  \n", 0));
}

#[test]
fn queued_followup_with_delivered_reminder_is_not_suppressed() {
    assert!(!delivered_replay_is_reminder_only(
        "please also fix the tests",
        0
    ));
    assert!(!delivered_replay_is_reminder_only("", 1));
}
