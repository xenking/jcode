//! Soft interrupts and steering messages injected into a running turn.

use super::*;

#[tokio::test]
async fn queued_soft_interrupt_images_are_injected_as_image_blocks() {
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let _guard = crate::storage::lock_test_env();
    let mut agent = Agent::new(provider, registry);

    agent.queue_soft_interrupt(
        "look at this".to_string(),
        vec![("image/png".to_string(), "ZmFrZQ==".to_string())],
        false,
        SoftInterruptSource::User,
    );
    let injected = agent.inject_soft_interrupts();

    assert_eq!(injected.len(), 1);
    let message = agent
        .session
        .last_message()
        .expect("soft interrupt should append a user message");
    assert!(matches!(
        &message.content[0],
        ContentBlock::Image { media_type, data }
            if media_type == "image/png" && data == "ZmFrZQ=="
    ));
    assert!(matches!(
        &message.content[1],
        ContentBlock::Text { text, .. } if text == "look at this"
    ));
}

#[tokio::test]
async fn steering_recovery_filters_committed_ids_after_crash_window() {
    use jcode_agent_runtime::{QueuedMessageMode, SoftInterruptMessage};
    struct RestoreHome(Option<std::ffi::OsString>);
    impl Drop for RestoreHome {
        fn drop(&mut self) {
            match &self.0 {
                Some(home) => crate::env::set_var("JCODE_HOME", home),
                None => crate::env::remove_var("JCODE_HOME"),
            }
        }
    }
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider, registry);
    let queue = agent.soft_interrupt_queue();
    let initial: Vec<_> = [
        ("steer-a", QueuedMessageMode::Steer),
        ("steer-b", QueuedMessageMode::Steer),
        ("later", QueuedMessageMode::AfterYield),
    ]
    .into_iter()
    .map(|(id, mode)| SoftInterruptMessage {
        author: None,
        attachments: Vec::new(),
        active_skill: None,
        system_reminder: None,
        content: id.into(),
        images: vec![],
        urgent: false,
        source: SoftInterruptSource::User,
        mode,
        client_id: Some(id.into()),
        editing_by: None,
    })
    .collect();
    *queue.lock().unwrap() = initial.clone();
    crate::soft_interrupt_store::overwrite(agent.session_id(), &initial).unwrap();
    assert_eq!(agent.inject_soft_interrupts().len(), 1);
    // Crash immediately after the session commit, before the queue rename.
    crate::soft_interrupt_store::overwrite(agent.session_id(), &initial).unwrap();
    queue.lock().unwrap().clear();
    assert_eq!(agent.restore_persisted_soft_interrupts(), 1);
    let pending = crate::soft_interrupt_store::load(agent.session_id()).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].client_id.as_deref(), Some("later"));
    assert!(agent.inject_soft_interrupts().is_empty());
    let saved = crate::session::Session::load(agent.session_id()).unwrap();
    assert_eq!(
        saved
            .iter_messages()
            .filter(|message| message.id.starts_with("queued:"))
            .count(),
        1
    );
}

#[tokio::test]
async fn steering_injection_preserves_after_yield_messages_in_order() {
    use jcode_agent_runtime::{QueuedMessageMode, SoftInterruptMessage};
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let _guard = crate::storage::lock_test_env();
    let mut agent = Agent::new(provider, registry);
    let queue = agent.soft_interrupt_queue();
    for (content, mode) in [
        ("later one", QueuedMessageMode::AfterYield),
        ("steer", QueuedMessageMode::Steer),
        ("later two", QueuedMessageMode::AfterYield),
    ] {
        queue.lock().unwrap().push(SoftInterruptMessage {
            author: None,
            attachments: Vec::new(),
            active_skill: None,
            system_reminder: None,
            content: content.into(),
            images: vec![],
            urgent: false,
            source: SoftInterruptSource::User,
            mode,
            client_id: None,
            editing_by: None,
        });
    }
    let injected = agent.inject_soft_interrupts();
    assert_eq!(injected.len(), 1);
    assert_eq!(injected[0].content, "steer");
    assert!(!agent.has_soft_interrupts());
    let queue = queue.lock().unwrap();
    assert_eq!(
        queue
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>(),
        vec!["later one", "later two"]
    );
}

#[tokio::test]
async fn queued_image_prompts_keep_independent_session_markers() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider, registry);
    for (text, image, id) in [
        ("first [#image 1]", "first-image", "one"),
        ("second [#image 1]", "second-image", "two"),
    ] {
        agent.queue_soft_interrupt_with_id(
            text.into(),
            vec![("image/png".into(), image.into())],
            false,
            SoftInterruptSource::User,
            Some(id.into()),
        );
    }
    let injected = agent.inject_soft_interrupts();
    let images = agent.session.session_images();
    assert_eq!(images.len(), 2);
    assert_eq!(injected.len(), 2);
    let events = Agent::build_soft_interrupt_events(injected, "D", None);
    let mapped: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::UserImageIds {
                content, image_ids, ..
            } => Some((content, image_ids)),
            _ => None,
        })
        .collect();
    assert_eq!(mapped.len(), 2);
    for ((content, ids), image) in mapped.iter().zip(&images) {
        assert_eq!(ids.as_slice(), std::slice::from_ref(&image.image_id));
        assert!(
            content.contains(&format!("[#{}]", image.image_id)),
            "{content}"
        );
        assert!(!content.contains("[#image 1]"));
    }
}

#[tokio::test]
async fn injected_soft_interrupts_report_client_ids_per_group_in_queue_order() {
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let _guard = crate::storage::lock_test_env();
    let mut agent = Agent::new(provider, registry);

    let user = SoftInterruptSource::User;
    agent.queue_soft_interrupt_with_id("one".into(), vec![], false, user, Some("f1".into()));
    agent.queue_soft_interrupt_with_id("anon".into(), vec![], false, user, None);
    agent.queue_soft_interrupt_with_id("two".into(), vec![], false, user, Some("f2".into()));
    agent.queue_soft_interrupt(
        "[Background Task Completed]".into(),
        vec![],
        false,
        SoftInterruptSource::BackgroundTask,
    );
    agent.queue_soft_interrupt_with_id("three".into(), vec![], false, user, Some("f3".into()));

    let injected = agent.inject_soft_interrupts();
    let events = Agent::build_soft_interrupt_events(injected, "D", None);
    let summary: Vec<(String, Vec<String>)> = events
        .into_iter()
        .map(|event| match event {
            ServerEvent::SoftInterruptInjected {
                content,
                client_ids,
                ..
            } => (content, client_ids),
            other => panic!("unexpected event {other:?}"),
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "one\n\nanon\n\ntwo".to_string(),
                vec!["f1".into(), "f2".into()]
            ),
            ("[Background Task Completed]".to_string(), vec![]),
            ("three".to_string(), vec!["f3".into()]),
        ]
    );
}

#[tokio::test]
async fn automation_steering_stays_separate_from_human_input() {
    struct RestoreHome(Option<std::ffi::OsString>);
    impl Drop for RestoreHome {
        fn drop(&mut self) {
            match &self.0 {
                Some(home) => crate::env::set_var("JCODE_HOME", home),
                None => crate::env::remove_var("JCODE_HOME"),
            }
        }
    }
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider, registry);
    agent.queue_soft_interrupt("human".into(), vec![], false, SoftInterruptSource::User);
    agent.queue_soft_interrupt(
        "automation".into(),
        vec![],
        false,
        SoftInterruptSource::User,
    );
    agent
        .soft_interrupt_queue
        .lock()
        .unwrap()
        .last_mut()
        .unwrap()
        .author = Some(jcode_session_types::MessageAuthor::Automation {
        source: "review-hub".into(),
    });
    agent.queue_soft_interrupt("peer".into(), vec![], false, SoftInterruptSource::User);
    agent
        .soft_interrupt_queue
        .lock()
        .unwrap()
        .last_mut()
        .unwrap()
        .author = Some(jcode_session_types::MessageAuthor::Agent {
        session: "peer-session".into(),
    });
    let events = Agent::build_soft_interrupt_events(agent.inject_soft_interrupts(), "D", None);
    assert_eq!(events.len(), 3);
    let stored: Vec<_> = agent
        .session
        .iter_messages_from(agent.session.message_count() - 3)
        .collect();
    for (event, message) in events.iter().zip(&stored) {
        assert!(
            matches!(event, ServerEvent::SoftInterruptInjected { author, .. } if author == &message.author)
        );
    }
    assert!(
        matches!(&events[1], ServerEvent::SoftInterruptInjected { author: Some(jcode_session_types::MessageAuthor::Automation { source }), content, .. } if source == "review-hub" && content == "automation")
    );
    assert!(
        matches!(&events[2], ServerEvent::SoftInterruptInjected { author: Some(jcode_session_types::MessageAuthor::Agent { session }), content, .. } if session == "peer-session" && content == "peer")
    );
    assert!(
        matches!(&stored[1].to_provider_message().content[0], ContentBlock::Text { text, .. } if text.contains("not human input"))
    );
}

#[tokio::test]
async fn file_activity_interrupt_keeps_typed_identity_without_model_prefix() {
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let _guard = crate::storage::lock_test_env();
    let mut agent = Agent::new(provider, registry);
    let content = "moss edited src/parser.rs +3-1: fix parser";
    agent.queue_soft_interrupt(
        content.into(),
        vec![],
        false,
        SoftInterruptSource::FileActivity,
    );
    let injected = agent.inject_soft_interrupts();
    let stored = agent.session.last_message().unwrap();
    assert_eq!(
        stored.display_role,
        Some(crate::session::StoredDisplayRole::FileActivity)
    );
    assert!(matches!(&stored.content[0], ContentBlock::Text { text, .. } if text == content));
    let events = Agent::build_soft_interrupt_events(injected, "D", None);
    assert!(
        matches!(&events[0], ServerEvent::SoftInterruptInjected { content: text, display_role: Some(role), .. }
        if text == content && role == "file_activity")
    );
}

#[tokio::test]
async fn jarvis_voice_provenance_survives_history_without_marking_typed_lookalikes() {
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let _guard = crate::storage::lock_test_env();
    let mut agent = Agent::new(provider, registry);
    let content = r#"{"trigger":"hello","background_transcript":[]}"#;
    for source in [SoftInterruptSource::JarvisUser, SoftInterruptSource::User] {
        agent.queue_soft_interrupt(content.into(), vec![], false, source);
    }
    let events = Agent::build_soft_interrupt_events(agent.inject_soft_interrupts(), "D", None);
    assert_eq!(events.len(), 2);
    for (event, expected) in events.iter().zip([Some("jarvis_user"), None]) {
        assert!(
            matches!(event, ServerEvent::SoftInterruptInjected { content: text, display_role, .. }
            if text == content && display_role.as_deref() == expected)
        );
    }
    let stored: Vec<_> = agent
        .session
        .iter_messages_from(agent.session.message_count() - 2)
        .collect();
    for msg in stored {
        assert!(matches!(msg.role, Role::User));
        assert!(matches!(&msg.content[0], ContentBlock::Text { text, .. } if text == content));
    }
    let restored = serde_json::from_slice(&serde_json::to_vec(&agent.session).unwrap()).unwrap();
    let history = crate::session::render_messages(&restored);
    let rows: Vec<_> = history
        .iter()
        .filter(|row| row.content == content)
        .map(|row| row.role.as_str())
        .collect();
    assert_eq!(rows, ["jarvis_user", "user"]);
}

#[tokio::test]
async fn adjacent_notifications_each_emit_a_delivery_event() {
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let _guard = crate::storage::lock_test_env();
    let mut agent = Agent::new(provider, registry);
    for source in [
        SoftInterruptSource::System,
        SoftInterruptSource::BackgroundTask,
    ] {
        for content in ["first notice", "second notice"] {
            agent.queue_soft_interrupt(content.into(), vec![], false, source);
        }
    }
    let injected = agent.inject_soft_interrupts();
    let events = Agent::build_soft_interrupt_events(injected, "D", None);
    assert_eq!(events.len(), 4);
    for (event, expected) in events.iter().zip([
        "first notice",
        "second notice",
        "first notice",
        "second notice",
    ]) {
        assert!(
            matches!(event, ServerEvent::SoftInterruptInjected { content, .. } if content == expected)
        );
    }
}

/// A temporary `JCODE_HOME` holding one saved session with one PNG.
struct SharedImageHome {
    _dir: tempfile::TempDir,
    previous: Option<std::ffi::OsString>,
    image_id: String,
}

impl SharedImageHome {
    fn new() -> Self {
        use base64::Engine as _;
        let dir = tempfile::tempdir().expect("temp home");
        let previous = jcode_env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", dir.path());
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 3)
            .write_to(&mut png, image::ImageFormat::Png)
            .expect("encode png");
        let mut source = crate::session::Session::create_with_id("image-source".into(), None, None);
        source.add_message(
            Role::User,
            vec![
                ContentBlock::Text {
                    text: "screenshot".into(),
                    cache_control: None,
                },
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: base64::engine::general_purpose::STANDARD.encode(png.into_inner()),
                },
            ],
        );
        source.save().expect("save source session");
        let image_id = source.session_images().remove(0).image_id;
        Self {
            _dir: dir,
            previous,
            image_id,
        }
    }
}

impl Drop for SharedImageHome {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(home) => crate::env::set_var("JCODE_HOME", home),
            None => crate::env::remove_var("JCODE_HOME"),
        }
    }
}

fn has_image(message: &crate::session::StoredMessage) -> bool {
    message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Image { .. }))
}

#[tokio::test]
async fn pasted_steering_image_preserves_existing_stable_reference() {
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let _guard = crate::storage::lock_test_env();
    let home = SharedImageHome::new();
    let mut agent = Agent::new(provider, registry);
    let existing = home.image_id.as_str();
    let original = format!("Compare [#image 1] with [#{existing}]");

    agent.queue_soft_interrupt(
        original.clone(),
        vec![("image/png".into(), "bmV3LWltYWdl".into())],
        false,
        SoftInterruptSource::User,
    );
    let injected = agent.inject_soft_interrupts();
    let events = Agent::build_soft_interrupt_events(injected, "D", None);
    let ServerEvent::UserImageIds {
        original_content,
        content,
        image_ids,
        ..
    } = &events[1]
    else {
        panic!("expected pasted image IDs");
    };
    assert_eq!(original_content, &original);
    let [pasted] = image_ids.as_slice() else {
        panic!("expected exactly one attached image");
    };
    assert_ne!(pasted, existing);
    assert_eq!(content, &format!("Compare [#{pasted}] with [#{existing}]"));
}

#[tokio::test]
async fn user_steering_with_an_image_reference_stays_a_user_prompt() {
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let _guard = crate::storage::lock_test_env();
    let home = SharedImageHome::new();
    let mut agent = Agent::new(provider, registry);
    let content = format!("compare with [#{}]", home.image_id);

    agent.queue_soft_interrupt(content.clone(), vec![], false, SoftInterruptSource::User);
    let injected = agent.inject_soft_interrupts();

    let stored = agent.session.last_message().expect("injected steering");
    assert_eq!(
        stored.display_role, None,
        "the user's prompt became {stored:?}"
    );
    assert!(has_image(stored), "the referenced image reaches the model");
    let events = Agent::build_soft_interrupt_events(injected, "B", None);
    assert!(
        matches!(&events[0], ServerEvent::SoftInterruptInjected { content: text, display_role: None, .. } if *text == content),
        "{events:?}"
    );
    let ServerEvent::UserImageIds {
        content, image_ids, ..
    } = &events[1]
    else {
        panic!("expected forwarded image IDs");
    };
    let [forwarded] = image_ids.as_slice() else {
        panic!("expected exactly one forwarded image");
    };
    assert_ne!(forwarded, &home.image_id);
    assert_eq!(content, &format!("compare with [#{forwarded}]"));
}

#[tokio::test]
async fn file_attachment_preserves_forwarded_steering_image_origin() {
    use jcode_agent_runtime::{QueuedMessageMode, SoftInterruptMessage};
    use jcode_session_types::{Attachment, StoredAttachment};

    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let _guard = crate::storage::lock_test_env();
    let home = SharedImageHome::new();
    let mut agent = Agent::new(provider, registry);
    let original = format!("Compare this file to [#{}]", home.image_id);
    agent
        .soft_interrupt_queue()
        .lock()
        .unwrap()
        .push(SoftInterruptMessage {
            author: None,
            attachments: vec![Attachment::File {
                name: "notes.txt".into(),
                mime: "text/plain".into(),
                size: 4,
                data: Some("bm90ZQ==".into()),
                path: None,
            }],
            content: original.clone(),
            images: Vec::new(),
            urgent: false,
            source: SoftInterruptSource::User,
            mode: QueuedMessageMode::Steer,
            client_id: None,
            system_reminder: None,
            active_skill: None,
            editing_by: None,
        });

    let injected = agent.inject_soft_interrupts();
    let stored = agent.session.last_message().unwrap();
    assert!(has_image(stored));
    assert!(matches!(
        stored.attachment_data.as_ref().unwrap().items.as_slice(),
        [StoredAttachment::File { name, .. }] if name == "notes.txt"
    ));
    let events = Agent::build_soft_interrupt_events(injected, "D", None);
    let [
        ServerEvent::SoftInterruptInjected { content: echo, .. },
        ServerEvent::UserImageIds {
            original_content,
            content,
            image_ids,
            ..
        },
    ] = events.as_slice()
    else {
        panic!("expected one steering echo and its image IDs: {events:?}");
    };
    assert_eq!(echo, &original);
    assert_eq!(original_content, echo);
    let [forwarded] = image_ids.as_slice() else {
        panic!("expected exactly one forwarded image");
    };
    assert_ne!(forwarded, &home.image_id);
    assert_eq!(content, &format!("Compare this file to [#{forwarded}]"));
}

#[tokio::test]
async fn peer_image_message_is_a_swarm_delivery_with_its_image() {
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let _guard = crate::storage::lock_test_env();
    let home = SharedImageHome::new();
    let mut agent = Agent::new(provider, registry);
    let content = format!("DM from moss: see [#{}]", home.image_id);

    agent.queue_soft_interrupt(
        content.clone(),
        vec![],
        false,
        SoftInterruptSource::SwarmImages,
    );
    let injected = agent.inject_soft_interrupts();

    let stored = agent.session.last_message().expect("injected DM");
    assert_eq!(
        stored.display_role,
        Some(crate::session::StoredDisplayRole::Swarm)
    );
    assert!(has_image(stored), "the referenced image reaches the model");
    let events = Agent::build_soft_interrupt_events(injected, "B", None);
    assert!(
        matches!(&events[0], ServerEvent::SoftInterruptInjected { content: text, display_role: Some(role), .. } if *text == content && role == "system"),
        "{events:?}"
    );
}
