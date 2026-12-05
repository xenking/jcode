use super::{App, RemoteEventState};

pub(super) fn handle_user_image_ids(
    app: &mut App,
    original_content: String,
    content: String,
    image_ids: &[String],
    remote: &mut impl RemoteEventState,
) {
    if let Some(index) = app
        .display_messages
        .iter()
        .position(|message| message.role == "user" && message.content == original_content)
    {
        app.replace_display_message_content(index, content);
    } else if let Some(index) = app.display_messages.iter().position(|message| {
        message.role == "user"
            && message.content.contains("[pasted ")
            && image_ids.iter().enumerate().all(|(index, _)| {
                message.content.contains(&format!("[image {}]", index + 1))
                    || message.content.contains(&format!("[#image {}]", index + 1))
            })
            && !image_ids.is_empty()
    }) {
        // The sent content may expand a large paste while the echo
        // retains its compact [pasted N lines] placeholder.
        let mut display = app.display_messages[index].content.clone();
        for (index, id) in image_ids.iter().enumerate() {
            let marker = format!("[#{id}]");
            display = display
                .replace(&format!("[image {}]", index + 1), &marker)
                .replace(&format!("[#image {}]", index + 1), &marker);
        }
        app.replace_display_message_content(index, display);
    } else if crate::session::image_catalog::contains_markers(&original_content) {
        // Peer-forwarded images have no local composer slot or echoed prompt.
        // History owns the receiving prompt and its user-image anchors.
        remote.request_forwarded_image_history();
    }
}
