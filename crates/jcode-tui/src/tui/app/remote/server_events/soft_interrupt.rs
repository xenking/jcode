pub(super) fn display_role(role: Option<String>, content: &str, client_ids: &[String]) -> String {
    // Older relays sometimes sent the provider's user role for worker reports.
    // A client can also paste a full report as genuine input.
    if matches!(role.as_deref(), None | Some("user"))
        && jcode_session_types::transcript::completion(content).is_some()
    {
        return if client_ids.is_empty() {
            "system"
        } else {
            "user"
        }
        .to_owned();
    }
    role.unwrap_or_else(|| {
        crate::message::legacy_display_role(content)
            .map_or("user", |role| role.as_str())
            .to_owned()
    })
}
