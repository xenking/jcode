use super::*;

fn picture(data: &str) -> ContentBlock {
    ContentBlock::attachment("image/png".into(), data.into())
}

fn prompt(text: impl Into<String>) -> ContentBlock {
    ContentBlock::Text {
        text: text.into(),
        cache_control: None,
    }
}

#[test]
fn provider_places_images_at_their_markers_without_renumbering_history() {
    let mut session = Session::create(None, None);
    session.add_message(
        Role::User,
        vec![
            picture("YQ=="),
            picture("Yg=="),
            prompt("Before [#image 2] → [#image 1] after"),
        ],
    );
    let ids = session.session_images();
    let first = format!("Before [#{}]", ids[1].image_id);
    let second = format!(" → [#{}]", ids[0].image_id);
    let expected = [
        prompt(&first),
        picture("Yg=="),
        prompt(&second),
        picture("YQ=="),
        prompt(" after"),
    ];
    let original = serde_json::to_vec(&session.messages).unwrap();
    let request = session.messages_for_provider();
    assert_eq!(request[0].content[..], expected);
    assert_eq!(
        session.messages_for_provider_uncached()[0].content[..],
        expected
    );
    assert!(
        request[0]
            .content
            .shares_storage_with(&session.provider_messages()[0].content)
    );
    assert_eq!(serde_json::to_vec(&session.messages).unwrap(), original);
    let mut restored: Session =
        serde_json::from_slice(&serde_json::to_vec(&session).unwrap()).unwrap();
    assert_eq!(restored.session_images(), ids);
    assert_eq!(restored.session_image("1").unwrap().data, "YQ==");
    assert_eq!(restored.session_image("2").unwrap().data, "Yg==");
    assert_eq!(restored.provider_messages()[0].content[..], expected);
    let input = jcode_provider_openai::request::build_responses_input(&request);
    assert_eq!(
        input[0]["content"],
        serde_json::json!([
            {"type":"input_text","text":first},
            {"type":"input_image","image_url":"data:image/png;base64,Yg=="},
            {"type":"input_text","text":second},
            {"type":"input_image","image_url":"data:image/png;base64,YQ=="},
            {"type":"input_text","text":" after"}
        ])
    );
}

#[test]
fn provider_places_mixed_media_once_per_attachment_even_with_repeated_and_foreign_ids() {
    let mut session = Session::create(None, None);
    session.add_message(Role::User, vec![picture("old")]);
    let other = session.session_images()[0].image_id.clone();
    let clip = ContentBlock::attachment("video/webm".into(), "clip".into());
    session.add_message(
        Role::User,
        vec![
            clip.clone(),
            picture("new"),
            prompt(format!(
                "Prior [#{other}] [image 1] then [video 1], again [#image 1]"
            )),
        ],
    );
    let current = session.session_images()[1].image_id.clone();
    let request = session.messages_for_provider();
    assert_eq!(
        request[1].content[..],
        [
            prompt(format!("Prior [#{other}] [#{current}]")),
            picture("new"),
            prompt(" then [video 1]"),
            clip,
            prompt(format!(", again [#{current}]")),
        ]
    );
    let wire =
        jcode_provider_openrouter::request::build_chat_messages(&request, "", false, false, true);
    assert_eq!(
        wire[1]["content"][1]["image_url"]["url"],
        "data:image/png;base64,new"
    );
    assert_eq!(
        wire[1]["content"][3]["video_url"]["url"],
        "data:video/webm;base64,clip"
    );
    let gemini = jcode_provider_gemini::build_contents(&request);
    let parts = &gemini[1].parts;
    assert_eq!(parts[1].inline_data.as_ref().unwrap().data, "new");
    assert_eq!(parts[2].text.as_deref(), Some(" then [video 1]"));
    assert_eq!(
        parts[3].inline_data.as_ref().unwrap().mime_type,
        "video/webm"
    );
}

#[test]
fn provider_replays_unmigrated_markers_and_skips_inline_code_when_placing_images() {
    let mut session = Session::create(None, None);
    session.add_message(Role::User, vec![picture("a")]);
    let legacy = vec![picture("a"), prompt("Example `[image 1]`, here [image 1]")];
    session.messages[0].content = legacy.clone().into();
    let id = session.session_images()[0].image_id.clone();
    assert_eq!(
        session.messages_for_provider_uncached()[0].content[..],
        [
            prompt(format!("Example `[#{id}]`, here [#{id}]")),
            picture("a"),
        ]
    );
    assert_eq!(session.messages[0].content[..], legacy);
}

#[test]
fn provider_keeps_unmarked_partial_ambiguous_and_already_inline_media_intact() {
    let mut session = Session::create(None, None);
    for blocks in [
        vec![picture("a"), prompt("No markers")],
        vec![picture("a"), picture("b"), prompt("[#image 2] only")],
        vec![picture("a"), prompt("`[#image 1]`")],
        vec![picture("a"), prompt("Missing [#image 7]")],
        vec![
            picture("a"),
            ContentBlock::attachment("video/mp4".into(), "v".into()),
            prompt("[#image 1] [video 2]"),
        ],
        vec![prompt("[#image 1]"), picture("a"), prompt(" after")],
        vec![
            picture("a"),
            ContentBlock::Text {
                text: "[#image 1]".into(),
                cache_control: Some(jcode_message_types::CacheControl::ephemeral(None)),
            },
        ],
    ] {
        session.add_message(Role::User, blocks);
    }
    session.add_message(Role::Assistant, vec![picture("a"), prompt("[#image 1]")]);
    session.add_message_with_display_role(
        Role::User,
        vec![picture("a"), prompt("[#image 1]")],
        Some(StoredDisplayRole::System),
    );
    let request = session.messages_for_provider();
    for (message, stored) in request.iter().zip(&session.messages) {
        assert!(message.content.shares_storage_with(&stored.content));
    }
    session.add_message(Role::User, vec![picture("a"), prompt("[#image 1]")]);
    session.set_last_message_author(Some(jcode_session_types::MessageAuthor::Agent {
        session: "sender".into(),
    }));
    assert!(matches!(
        &session.provider_messages().last().unwrap().content[..],
        [ContentBlock::Image { .. }, ContentBlock::Text { text, .. }]
            if text.starts_with("[Agent sender, not human input]")
    ));
}

#[test]
fn provider_never_moves_attachments_across_parallel_tool_results() {
    let mut session = Session::create(None, None);
    let mut blocks = Vec::new();
    for call in ["first", "second"] {
        blocks.extend([
            ContentBlock::ToolResult {
                tool_use_id: call.into(),
                content: call.into(),
                is_error: None,
            },
            picture(call),
            prompt(format!(
                "[Attached image associated with the preceding tool result: {call}]"
            )),
        ]);
    }
    session.add_message(Role::User, blocks);
    let request = session.messages_for_provider();
    assert!(
        request[0]
            .content
            .shares_storage_with(&session.messages[0].content)
    );
}

#[test]
fn image_identity_survives_shake_and_snapcompact_persistence() -> anyhow::Result<()> {
    let _env_lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir()?;
    struct RestoreHome(Option<std::ffi::OsString>);
    impl Drop for RestoreHome {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => crate::env::set_var("JCODE_HOME", value),
                None => crate::env::remove_var("JCODE_HOME"),
            }
        }
    }
    let _home = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    let mut session = Session::create_with_id("image_snapcompact_test".into(), None, None);
    session.add_message(
        Role::User,
        vec![ContentBlock::Image {
            media_type: "image/png".into(),
            data: "cGljdHVyZQ==".into(),
        }],
    );
    let expected = session.session_images();
    session.shake_stored_messages(0, &jcode_compaction_core::shake::ShakeConfig::aggressive());
    session.compaction = Some(
        StoredCompactionState {
            summary_text: "summary".into(),
            plan_context: None,
            openai_encrypted_content: None,
            snapcompact: Some(jcode_message_types::SnapcompactArchive {
                source: "archive".into(),
                pages: vec!["cG5n".into()],
                index: String::new(),
                decisions: String::new(),
                deferred_decisions: String::new(),
                page_ranges: Vec::new(),
                render_key: String::new(),
            }),
            covers_up_to_turn: 1,
            original_turn_count: 1,
            compacted_count: 1,
        }
        .into(),
    );
    session.save()?;
    let restored = Session::load(&session.id)?;
    assert!(restored.compaction.as_ref().unwrap().snapcompact.is_some());
    assert_eq!(restored.session_images(), expected);
    assert_eq!(expected[0].ordinal, 1);
    assert_eq!(
        restored.session_image("1").unwrap().info.image_id,
        expected[0].image_id
    );
    assert_eq!(
        restored.session_image(&expected[0].image_id).unwrap().data,
        "cGljdHVyZQ=="
    );
    Ok(())
}

#[test]
fn replacing_a_recovered_ask_assigns_its_image_id_immediately() {
    let mut session = Session::create(None, None);
    session.add_message(
        Role::User,
        vec![ContentBlock::ToolResult {
            tool_use_id: "ask".into(),
            content: "interrupted".into(),
            is_error: Some(true),
        }],
    );
    let mut messages = session.messages.clone();
    messages[0].content = vec![
        ContentBlock::ToolResult { tool_use_id: "ask".into(), content: "User answers:\n1. Which? -> Other: picture [#image 1]\n".into(), is_error: None },
        ContentBlock::Image { media_type: "image/png".into(), data: "payload".into() },
        ContentBlock::Text { text: "[Attached image associated with the preceding tool result: Question 1 free answer, image 1]".into(), cache_control: None },
    ].into();
    session.replace_messages(messages);
    let id = &session.session_images()[0].image_id;
    let ContentBlock::ToolResult { content, .. } = &session.messages[0].content[0] else {
        panic!("missing result")
    };
    assert!(content.contains(&format!("picture [#{id}]")), "{content}");
}

#[test]
fn screenshot_lookup_survives_reload_decay() -> anyhow::Result<()> {
    let _env_lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir()?;
    struct RestoreHome(Option<std::ffi::OsString>);
    impl Drop for RestoreHome {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => crate::env::set_var("JCODE_HOME", value),
                None => crate::env::remove_var("JCODE_HOME"),
            }
        }
    }
    let _home = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    let mut session = Session::create_with_id("image_decay_test".into(), None, None);
    for i in 0..20 {
        session.add_message(
            Role::User,
            vec![
                ContentBlock::ToolResult {
                    tool_use_id: format!("call-{i}"),
                    content: "screenshot".into(),
                    is_error: None,
                },
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: format!("payload-{i}"),
                },
            ],
        );
    }
    let ids = session.session_images();
    session.save()?;
    let mut restored = Session::load(&session.id)?;
    assert_eq!(restored.session_images(), ids);
    assert_eq!(
        restored.session_image(&ids[0].image_id).unwrap().data,
        "payload-0"
    );
    restored.save()?;
    let restored_again = Session::load(&session.id)?;
    assert_eq!(restored_again.session_images(), ids);
    assert_eq!(
        restored_again.session_image(&ids[0].image_id).unwrap().data,
        "payload-0"
    );
    Ok(())
}

#[test]
fn image_lookup_survives_request_size_recovery() -> anyhow::Result<()> {
    let _env_lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir()?;
    struct RestoreHome(Option<std::ffi::OsString>);
    impl Drop for RestoreHome {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => crate::env::set_var("JCODE_HOME", value),
                None => crate::env::remove_var("JCODE_HOME"),
            }
        }
    }
    let _home = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    let mut session = Session::create_with_id("image_strip_test".into(), None, None);
    session.add_message(
        Role::User,
        vec![ContentBlock::Image {
            media_type: "image/png".into(),
            data: "image-data".into(),
        }],
    );
    let image = session.session_images()[0].clone();
    assert_eq!(session.strip_oversized_images(0), 1);
    assert_eq!(session.session_images(), vec![image.clone()]);
    session.save()?;
    let restored = Session::load(&session.id)?;
    assert_eq!(
        restored.session_image(&image.image_id).unwrap().data,
        "image-data"
    );
    Ok(())
}

#[test]
fn provider_context_names_image_by_its_session_id() {
    let mut session = Session::create(None, None);
    session.add_message(
        Role::User,
        vec![
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: "abc".into(),
            },
            ContentBlock::Text {
                text: "Inspect [#image 1]".into(),
                cache_control: None,
            },
        ],
    );
    let id = session.session_images()[0].image_id.clone();
    let content = session.messages_for_provider();
    let text = content[0]
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ");
    assert!(text.contains(&id), "provider text lacks stable id: {text}");
    assert!(!text.contains("[#image 1]"));
}

#[test]
fn ask_answer_markers_identify_their_own_images() {
    let mut session = Session::create(None, None);
    session.add_message(Role::User, vec![
        ContentBlock::ToolResult { tool_use_id: "ask".into(), content: "User answers:\n1. Which? -> B (comment: reason [#image 1]); Other: custom [#image 1]\n".into(), is_error: None },
        ContentBlock::Image { media_type: "image/png".into(), data: "other".into() },
        ContentBlock::Text { text: "[Attached image associated with the preceding tool result: Question 1 free answer, image 1]".into(), cache_control: None },
        ContentBlock::Image { media_type: "image/png".into(), data: "comment".into() },
        ContentBlock::Text { text: "[Attached image associated with the preceding tool result: Question 1 option \"B\" comment, image 1]".into(), cache_control: None },
    ]);
    let ids = session.session_images();
    let ContentBlock::ToolResult { content, .. } = &session.messages[0].content[0] else {
        panic!("missing tool result")
    };
    assert!(
        content.contains(&format!("reason [#{}]", ids[1].image_id)),
        "{content}"
    );
    assert!(
        content.contains(&format!("custom [#{}]", ids[0].image_id)),
        "{content}"
    );
    assert!(!content.contains("[#image 1]"));
}

#[test]
fn ask_comment_with_semicolon_keeps_its_image_reference() {
    let mut session = Session::create(None, None);
    session.add_message(Role::User, vec![
        ContentBlock::ToolResult { tool_use_id: "ask".into(), content: "User answers:\n1. Which? -> B (comment: first; second [#image 1]); Other: plain\n".into(), is_error: None },
        ContentBlock::Image { media_type: "image/png".into(), data: "comment".into() },
        ContentBlock::Text { text: "[Attached image associated with the preceding tool result: Question 1 option \"B\" comment, image 1]".into(), cache_control: None },
    ]);
    let id = &session.session_images()[0].image_id;
    let ContentBlock::ToolResult { content, .. } = &session.messages[0].content[0] else {
        panic!("missing result")
    };
    assert!(
        content.contains(&format!("first; second [#{id}]")),
        "{content}"
    );
}

#[test]
fn ask_migration_remaps_old_markers_even_when_ids_were_already_appended() {
    let mut session = Session::create(None, None);
    session.add_message(
        Role::User,
        vec![
            ContentBlock::ToolResult {
                tool_use_id: "ask".into(),
                content: "User answers:\n1. Which? -> Other: custom [#image 1]\n".into(),
                is_error: None,
            },
            ContentBlock::Image { media_type: "image/png".into(), data: "other".into() },
            ContentBlock::Text { text: "[Attached image associated with the preceding tool result: Question 1 free answer, image 1]".into(), cache_control: None },
        ],
    );
    let id = session.session_images()[0].image_id.clone();
    let ContentBlock::ToolResult { content, .. } = &mut session.messages[0].content[0] else {
        panic!("missing result")
    };
    *content = format!(
        "User answers:\n1. Which? -> Other: custom [#image 1]\n\nAttached session images: [#{id}]"
    );
    assert!(super::images::annotate_message(
        &session.id,
        &mut session.messages[0]
    ));
    let ContentBlock::ToolResult { content, .. } = &session.messages[0].content[0] else {
        panic!("missing result")
    };
    assert!(content.contains(&format!("custom [#{id}]")), "{content}");
    assert!(!content.contains("[#image 1]"));
    assert!(!super::images::annotate_message(
        &session.id,
        &mut session.messages[0]
    ));
}

#[test]
fn paged_render_retains_archived_tool_image_identity() {
    let mut session = Session::create(None, None);
    session.add_message(
        Role::User,
        vec![
            ContentBlock::ToolResult {
                tool_use_id: "screenshot".into(),
                content: "screenshot captured".into(),
                is_error: None,
            },
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: "payload".into(),
            },
        ],
    );
    let id = session.session_images()[0].image_id.clone();
    session.messages[0].content[1] = ContentBlock::Text {
        text: super::images::archive_marker(&id, "image/png"),
        cache_control: None,
    };
    let (_, images, _, ids) =
        super::render::render_messages_and_images_with_ids(&session, usize::MAX);
    assert_eq!(ids, vec![id.clone()]);
    assert_eq!(images[0].media_type, "image/png");
    assert_eq!(images[0].data, format!("jcode-lazy:{id}"));
}

#[test]
fn archived_tool_image_marker_does_not_shift_row_ids() {
    let session_id = "session_archive_row_ids";
    let mut session = Session::create_with_id(session_id.into(), None, None);
    let message_id = session.add_message(
        Role::User,
        vec![
            ContentBlock::ToolResult {
                tool_use_id: "call_a".into(),
                content: "A".into(),
                is_error: None,
            },
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: "payload".into(),
            },
            ContentBlock::ToolResult {
                tool_use_id: "call_b".into(),
                content: "B".into(),
                is_error: None,
            },
        ],
    );
    let image_id = session.session_images()[0].image_id.clone();
    let timestamp_key = session.messages[0]
        .timestamp
        .map(|at| at.timestamp_millis().to_string())
        .unwrap_or_else(|| "none".into());
    let tool_ids = |rows: &[RenderedMessage]| -> Vec<Option<String>> {
        rows.iter()
            .filter(|row| row.role == "tool")
            .map(|row| row.id.clone())
            .collect()
    };
    let expected = vec![
        Some(format!("{session_id}:{message_id}:{timestamp_key}:0:0")),
        Some(format!("{session_id}:{message_id}:{timestamp_key}:0:1")),
    ];
    let rows_before = render_messages(&session);
    assert_eq!(tool_ids(&rows_before), expected);
    assert_eq!(
        rows_before
            .iter()
            .filter(|row| row.role == "tool")
            .map(|row| row.content.lines().next().unwrap_or_default().to_owned())
            .collect::<Vec<_>>(),
        ["A", "B"]
    );

    session.messages[0].content[1] = ContentBlock::Text {
        text: super::images::archive_marker(&image_id, "image/png"),
        cache_control: None,
    };
    let rows_after = render_messages(&session);
    assert_eq!(tool_ids(&rows_after), expected);
    let marker_row = rows_after
        .iter()
        .find(|row| row.role == "user")
        .expect("ordinary history shows the marker placeholder");
    assert!(super::images::is_archive_marker_only(&marker_row.content));
    assert_eq!(
        marker_row.id, None,
        "display-only image marker must not consume or take a row id"
    );

    let (paged_rows, images, _, image_ids) =
        render_messages_and_images_with_ids(&session, usize::MAX);
    assert_eq!(tool_ids(&paged_rows), expected);
    assert_eq!(image_ids, vec![image_id]);
    assert_eq!(images.len(), 1);
    assert!(!paged_rows.iter().any(|row| row.role == "user"));
}

#[test]
fn attaching_an_image_reuses_the_original_payload_allocation() {
    let mut session = Session::create(None, None);
    let data = "a".repeat(1024 * 1024);
    let original = data.as_ptr();
    session.add_message(
        Role::User,
        vec![ContentBlock::Image {
            media_type: "image/png".into(),
            data,
        }],
    );
    let ContentBlock::Image { data, .. } = &session.messages[0].content[0] else {
        panic!("image missing")
    };
    assert_eq!(
        data.as_ptr(),
        original,
        "attaching an image must not duplicate its payload"
    );
}

#[test]
fn queued_message_rename_updates_its_persisted_marker() {
    let mut session = Session::create(None, None);
    session.add_message(
        Role::User,
        vec![ContentBlock::Image {
            media_type: "image/png".into(),
            data: "abc".into(),
        }],
    );
    let old = session.session_images()[0].image_id.clone();
    session.rename_last_message("queued:test".into());
    let new = session.session_images()[0].image_id.clone();
    assert_ne!(old, new);
    let text = serde_json::to_string(&session.messages[0]).unwrap();
    assert!(text.contains(&new));
    assert!(!text.contains(&old));
    let provider = session.messages_for_provider();
    assert!(
        provider[0]
            .content
            .shares_storage_with(&session.messages[0].content)
    );
}

#[test]
fn explicit_reread_keeps_the_original_number_without_creating_an_attachment() {
    let mut session = Session::create(None, None);
    let pixels = || ContentBlock::Image {
        media_type: "image/png".into(),
        data: "same-payload".into(),
    };
    session.add_message(Role::User, vec![pixels()]);
    let original = session.session_images().remove(0);
    session.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "read-1".into(),
            name: "read".into(),
            input: serde_json::json!({"file_path": "session-image://1"}),
            thought_signature: None,
        }],
    );
    let reread_message = session.add_message(
        Role::User,
        vec![
            ContentBlock::ToolResult {
                tool_use_id: "read-1".into(),
                content: format!("Session image [#{}]\n\nImage #1", original.image_id),
                is_error: None,
            },
            pixels(),
        ],
    );
    session.add_message(Role::User, vec![pixels()]);
    let metadata = session.session_images();
    assert_eq!(
        metadata.len(),
        2,
        "only the two deliberate user uploads are listed"
    );
    assert_eq!(metadata[0], original);
    assert_eq!(metadata[1].ordinal, 2);
    assert_ne!(
        metadata[0].image_id, metadata[1].image_id,
        "identical uploads are still distinct"
    );
    let legacy_id = image_id(&session.id, &reread_message, 0);
    assert_eq!(session.session_image(&legacy_id).unwrap().info, original);
    let (_, images, _, ids) =
        super::render::render_messages_and_images_with_ids(&session, usize::MAX);
    assert_eq!(
        ids,
        vec![metadata[0].image_id.clone(), metadata[1].image_id.clone()]
    );
    assert_eq!(
        images.len(),
        2,
        "re-read must not add a duplicate rendered attachment"
    );
    assert_eq!(images[0].session_image.as_ref().unwrap().ordinal, 1);
    assert_eq!(images[1].session_image.as_ref().unwrap().ordinal, 2);
    let provider = session.messages_for_provider();
    assert!(
        provider[2]
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. })),
        "the explicit read still returns image bytes to the model"
    );
}

#[test]
fn image_ids_are_unique_and_stable_for_legacy_sessions() {
    let mut session = Session::create(None, None);
    for _ in 0..2 {
        session.add_message(
            Role::User,
            vec![ContentBlock::Image {
                media_type: "image/png".into(),
                data: "same-payload".into(),
            }],
        );
    }
    let images = session.session_images();
    assert_eq!(images.len(), 2);
    assert_ne!(images[0].image_id, images[1].image_id);
    assert_eq!(
        images.iter().map(|image| image.ordinal).collect::<Vec<_>>(),
        [1, 2]
    );
    for message in &mut session.messages {
        let images: Vec<_> = message
            .content
            .iter()
            .filter(|block| matches!(block, ContentBlock::Image { .. }))
            .cloned()
            .collect();
        message.content = images.into();
    }
    let encoded = serde_json::to_string(&session).unwrap();
    let restored: Session = serde_json::from_str(&encoded).unwrap();
    let restored_images = restored.session_images();
    assert_eq!(images, restored_images);
    assert_eq!(
        restored.session_image(&images[0].image_id).unwrap().data,
        "same-payload"
    );
}
