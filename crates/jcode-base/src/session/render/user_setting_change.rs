/// Causes older daemons wrote for settings the user changed himself, also the
/// deferred forms ("you chose it while the agent was busy; …"). The writer now
/// drops such changes by their typed cause; sessions saved before still hold them.
const LEGACY_USER_SETTING_CAUSES: [&str; 3] = [
    "you chose it",
    "you changed the mode",
    "chosen during the previous turn, applied at the next request",
];

/// A `Name: old → new (cause)` row the user caused himself.
pub(super) fn is_user_setting_change(content: &str) -> bool {
    content
        .strip_suffix(')')
        .and_then(|row| row.rsplit_once(" ("))
        .is_some_and(|(_, cause)| {
            LEGACY_USER_SETTING_CAUSES
                .iter()
                .any(|user| cause.starts_with(user))
        })
}
