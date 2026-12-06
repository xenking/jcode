use super::{App, RemoteEventState};
use crate::session::image_catalog;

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
        let forwarded = image_catalog::reanchor_markers(&original_content, image_ids).as_deref()
            == Some(content.as_str());
        app.replace_display_message_content(index, content);
        if forwarded {
            remote.request_forwarded_image_history(false);
        }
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
    } else if image_catalog::contains_markers(&original_content) {
        // Peer-forwarded images have no local composer slot or echoed prompt.
        // History owns the receiving prompt and its user-image anchors.
        remote.request_forwarded_image_history(true);
    }
}

#[cfg(test)]
mod tests {
    use crate::protocol::{Request, ServerEvent};
    use crate::tui::app::remote::server_events::{DisplayMessage, handle_server_event};
    use crate::tui::app::tests::create_test_app;
    use crate::tui::backend::{RemoteConnection, RemoteEventState as _};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[test]
    fn matching_user_echo_requests_forwarded_preview() {
        let mut app = create_test_app();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut remote = RemoteConnection::dummy();
            let mut peer = BufReader::new(remote.take_dummy_peer().unwrap()).lines();
            let source = "img_0123456789abcdef0123456789abcdef";
            let received = "img_fedcba9876543210fedcba9876543210";
            let original_content = format!("Look at [#{source}]");
            let content = format!("Look at [#{received}]");
            app.push_display_message(DisplayMessage::user(original_content.clone()));
            assert!(handle_server_event(
                &mut app,
                ServerEvent::UserImageIds {
                    original_content,
                    content: content.clone(),
                    image_ids: vec![received.into()],
                    image_ordinals: vec![1],
                },
                &mut remote,
            ));
            assert_eq!(app.display_messages[0].content, content);
            let line = tokio::time::timeout(Duration::from_secs(2), peer.next_line())
                .await
                .expect("a forwarded image preview needs a live history request")
                .unwrap()
                .unwrap();
            let Request::GetHistory { id } = serde_json::from_str::<Request>(&line).unwrap() else {
                panic!("expected a history request for the image preview: {line}");
            };
            assert!(!remote.finish_forwarded_image_history(id));

            let original_content = format!("Compare [#{source}] to [#image 1]");
            let content = format!("Compare [#{source}] to [#{received}]");
            app.push_display_message(DisplayMessage::user(original_content.clone()));
            let next_request = remote.next_request_id_for_test();
            assert!(handle_server_event(
                &mut app,
                ServerEvent::UserImageIds {
                    original_content,
                    content: content.clone(),
                    image_ids: vec![received.into()],
                    image_ordinals: vec![2],
                },
                &mut remote,
            ));
            assert_eq!(app.display_messages[1].content, content);
            assert_eq!(remote.next_request_id_for_test(), next_request);
        });
    }
}
