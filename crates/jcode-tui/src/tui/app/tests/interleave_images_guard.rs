/// Every place that consumes a staged interleave message must also carry its
/// staged images.
///
/// This is a source-level guard because the bug it prevents is invisible to
/// ordinary tests: one send path passed `vec![]` instead of the staged
/// attachments, which compiled cleanly, type-checked, and silently dropped every
/// image on an interleaved send. No panic, no error, no failing assertion.
/// `test_interleave_submission_preserves_pending_images` only proves the images
/// reach `app.interleave_images`; it cannot see a consumer that then ignores
/// them, and exercising the real consumer needs a live remote connection.
///
/// So assert the pairing directly: wherever `interleave_message.take()` happens,
/// a matching take of `interleave_images` must happen too, and the taken value
/// must be forwarded rather than replaced by an empty vector.
///
/// Verified by reintroducing the original bug: this fails with a message naming
/// the mismatch (2 paths consume the message, only 1 takes the images).
#[test]
fn every_interleave_send_path_carries_the_staged_images() {
    let sources = [
        ("remote.rs", include_str!("../remote.rs")),
        (
            "remote_followups.rs",
            include_str!("../remote_followups.rs"),
        ),
    ];
    let mut total_takes = 0;
    for (file, source) in sources {
        let takes = source.matches("interleave_message.take()").count();
        total_takes += takes;
        let image_takes = source
            .matches("std::mem::take(&mut app.interleave_images)")
            .count();
        assert_eq!(
            image_takes, takes,
            "every interleave send path in {file} must take the staged images \
             ({takes} paths consume interleave_message but only {image_takes} \
             take interleave_images). A path that omits this silently drops \
             the user's attachments while still compiling."
        );
        assert!(
            !source.contains("interleave_msg, vec![], false"),
            "an interleave send in {file} is passing an empty image vector \
             instead of the staged attachments, which silently drops them"
        );
    }
    assert!(
        total_takes > 0,
        "expected at least one interleave send path in the guarded remote \
         modules; if this moved, move this guard with it rather than deleting it"
    );
}

#[test]
fn remote_image_queue_sends_complete_payload_for_both_enter_shortcuts() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    for (queue_mode, modifiers) in [(true, KeyModifiers::NONE), (false, KeyModifiers::CONTROL)] {
        let mut app = create_test_app();
        app.is_remote = true;
        app.is_processing = true;
        app.queue_mode = queue_mode;
        app.input = "Compare [image 1] [pasted 2 lines]".to_string();
        app.pasted_contents = vec!["detail one\ndetail two".to_string()];
        app.cursor_pos = app.input.len();
        let expected = input::expand_paste_placeholders(&app, &app.input);
        let image = ("image/png".to_string(), "queued-image".to_string());
        app.pending_images = vec![image.clone()];
        let mut connection = crate::tui::backend::RemoteConnection::dummy();
        let next_id = connection.next_request_id_for_test();
        rt.block_on(remote::handle_remote_key(
            &mut app,
            KeyCode::Enter,
            modifiers,
            &mut connection,
        ))
        .unwrap();
        assert!(
            app.queued_messages.is_empty(),
            "no image-less prompt may be queued"
        );
        assert!(app.input.is_empty());
        assert!(app.pending_images.is_empty());
        assert_eq!(connection.next_request_id_for_test(), next_id + 1);
        let prompt = app.pending_queue_requests[0].1.as_ref().unwrap();
        assert_eq!(prompt.content, expected);
        assert_eq!(prompt.images, vec![image]);
        assert_eq!(prompt.mode, crate::protocol::QueuedPromptMode::AfterYield);
    }
}

#[test]
fn remote_plain_enter_keeps_steering_across_queue_events() {
    use crate::protocol::QueuedPromptMode;

    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    for stage in ["unacknowledged", "acknowledged", "snapshot"] {
        let mut app = create_test_app();
        app.is_remote = true;
        app.is_processing = true;
        app.queue_mode = false;
        let mut connection = crate::tui::backend::RemoteConnection::dummy();
        app.set_input_for_test("first");
        rt.block_on(remote::handle_remote_key(
            &mut app,
            KeyCode::Enter,
            KeyModifiers::NONE,
            &mut connection,
        ))
        .unwrap();
        assert_eq!(
            app.pending_queue_requests[0].1.as_ref().unwrap().mode,
            QueuedPromptMode::Steer,
        );
        if stage != "unacknowledged" {
            let id = app.pending_queue_requests[0].0;
            app.handle_server_event(crate::protocol::ServerEvent::Ack { id }, &mut connection);
            if stage == "snapshot" {
                let prompts = app.server_queued_prompts.clone();
                app.handle_server_event(
                    crate::protocol::ServerEvent::QueuedPrompts { id, prompts },
                    &mut connection,
                );
            }
        }
        app.set_input_for_test("second [image 1]");
        app.pending_images = vec![("image/png".into(), "image".into())];
        rt.block_on(remote::handle_remote_key(
            &mut app,
            KeyCode::Enter,
            KeyModifiers::NONE,
            &mut connection,
        ))
        .unwrap();
        let prompt = app
            .pending_queue_requests
            .last()
            .unwrap()
            .1
            .as_ref()
            .unwrap();
        assert_eq!(prompt.content, "second [image 1]");
        assert_eq!(prompt.images.len(), 1);
        assert_eq!(prompt.mode, QueuedPromptMode::Steer, "{stage}");
        app.set_input_for_test("explicit after yield");
        rt.block_on(remote::handle_remote_key(
            &mut app,
            KeyCode::Enter,
            KeyModifiers::CONTROL,
            &mut connection,
        ))
        .unwrap();
        assert_eq!(
            app.pending_queue_requests
                .last()
                .unwrap()
                .1
                .as_ref()
                .unwrap()
                .mode,
            QueuedPromptMode::AfterYield
        );
    }
}

#[test]
fn embedded_enter_does_not_interleave_ahead_of_queued_input() {
    let mut app = create_test_app();
    app.is_processing = true;
    app.queue_mode = true;
    app.set_input_for_test("first");
    app.handle_key(KeyCode::Enter, KeyModifiers::NONE).unwrap();
    app.queue_mode = false;
    app.set_input_for_test("second");
    app.handle_key(KeyCode::Enter, KeyModifiers::NONE).unwrap();
    assert_eq!(app.queued_messages, ["first", "second"]);
    assert!(app.interleave_message.is_none());
    app.queue_mode = true;
    app.set_input_for_test("explicit steer");
    app.handle_key(KeyCode::Enter, KeyModifiers::CONTROL)
        .unwrap();
    assert_eq!(app.interleave_message.as_deref(), Some("explicit steer"));
}

#[test]
fn remote_text_only_queue_still_accepts_both_enter_shortcuts() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    for (queue_mode, modifiers) in [(true, KeyModifiers::NONE), (false, KeyModifiers::CONTROL)] {
        let mut app = create_test_app();
        app.is_remote = true;
        app.is_processing = true;
        app.queue_mode = queue_mode;
        app.input = "Queue this text".to_string();
        app.cursor_pos = app.input.len();
        let mut connection = crate::tui::backend::RemoteConnection::dummy();
        rt.block_on(remote::handle_remote_key(
            &mut app,
            KeyCode::Enter,
            modifiers,
            &mut connection,
        ))
        .unwrap();
        assert!(app.queued_messages.is_empty());
        let prompt = app.pending_queue_requests[0].1.as_ref().unwrap();
        assert_eq!(prompt.content, "Queue this text");
        assert_eq!(prompt.mode, crate::protocol::QueuedPromptMode::AfterYield);
        assert!(app.input.is_empty());
    }
}
