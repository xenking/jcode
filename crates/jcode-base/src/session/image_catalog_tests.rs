use super::*;

#[test]
fn repeated_references_count_toward_the_forwarding_limit() {
    let marker = "[#img_0123456789abcdef0123456789abcdef] ";
    let text = marker.repeat(MAX_FORWARDED_IMAGES + 1);
    let message = compose("unused", &text).unwrap_err().to_string();
    assert!(message.contains("At most 7 images"), "{message}");
    assert!(message.contains("Found 8 image markers"), "{message}");
}

#[tokio::test]
async fn rejects_broken_image_markers_but_preserves_literal_markdown() {
    for text in [
        "use [#img_12345]",
        "use [#img_zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz]",
        "use [#image 1]",
        "use [#img_abcdef\nthen [#42]",
    ] {
        let error = validate_forwarding("unused", text).await.unwrap_err();
        assert!(error.to_string().contains("Invalid session image marker"));
    }
    for text in [
        "issues [#42] and [#image-processing]",
        "inline `[#img_12345]` and `[#image 1]`",
        "```rust\nlet x = \"[#img_12345]\";\n```",
        "~~~\n[#image 1]\n~~~",
        "    [#img_12345]\n",
    ] {
        validate_forwarding("unused", text).await.unwrap();
        assert!(compose("unused", text).unwrap().is_none());
    }
}

#[test]
fn owner_catalog_reads_legacy_images_but_never_crosses_tenant_boundaries() -> Result<()> {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir()?;
    struct RestoreHome(Option<std::ffi::OsString>);
    impl Drop for RestoreHome {
        fn drop(&mut self) {
            if let Some(home) = &self.0 {
                crate::env::set_var("JCODE_HOME", home);
            } else {
                crate::env::remove_var("JCODE_HOME");
            }
        }
    }
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());

    let mut png = Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 3).write_to(&mut png, image::ImageFormat::Png)?;
    let png = STANDARD.encode(png.into_inner());
    let legacy = |id: &str, text: &str, archive: bool| -> Result<String> {
        let mut session = Session::create_with_id(id.into(), None, None);
        session.add_message(
            Role::User,
            vec![
                ContentBlock::Text {
                    text: text.into(),
                    cache_control: None,
                },
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: png.clone(),
                },
            ],
        );
        let id = session.session_images().remove(0).image_id;
        if archive {
            storage::write_text_secret(&home.path().join("session-image-blobs").join(&id), &png)?;
            session.messages[0].content[1] = ContentBlock::Text {
                text: super::super::images::archive_marker(&id, "image/png"),
                cache_control: None,
            };
        }
        storage::write_json_fast(&session_path(session.id())?, &session)?;
        Ok(id)
    };
    let inline = legacy("local-session", "inline sidebar", false)?;
    let archived = legacy("local-archive", "archived sidebar", true)?;
    let tenant = legacy("tenant-a::images", "tenant sidebar", false)?;

    let mut session = Session::load_for_image_catalog("tenant-a::images")?;
    session.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "read-1".into(),
            name: "read".into(),
            input: serde_json::json!({"file_path": "session-image://1"}),
            thought_signature: None,
        }],
    );
    let reread = session.add_message(
        Role::User,
        vec![
            ContentBlock::ToolResult {
                tool_use_id: "read-1".into(),
                content: format!("Session image [#{tenant}]\n\nImage #1"),
                is_error: None,
            },
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: png.clone(),
            },
        ],
    );
    let alias = super::super::images::image_id(session.id(), &reread, 0);
    assert_eq!(session.session_image(&alias).unwrap().info.image_id, tenant);
    storage::write_json_fast(&session_path(session.id())?, &session)?;

    assert_eq!(read("local-reader", &inline)?.data, png);
    assert_eq!(read("local-reader", &archived)?.data, png);
    assert_eq!(read("tenant-a::reader", &tenant)?.data, png);
    assert_eq!(read("tenant-a::reader", &alias)?.data, png);
    assert!(read("tenant-b::reader", &alias).is_err());
    let text = format!("See [#{alias}]");
    assert!(compose("tenant-b::reader", &text).is_err());
    assert!(matches!(
        compose("tenant-a::reader", &text)?.as_deref(),
        Some([ContentBlock::Text { text: marker, .. }, ContentBlock::Image { data, .. }])
            if marker == &text && data == &png
    ));
    assert!(read("tenant-b::reader", &tenant).is_err());
    assert!(read("local-reader", &tenant).is_err());
    assert!(compose("tenant-a::reader", &format!("See [#{inline}]")).is_err());

    let local = search("local-reader", None, Some("sidebar"), None, None, 10)?;
    assert_eq!(local.len(), 2);
    assert!(
        local
            .iter()
            .all(|row| row.width == Some(2) && row.height == Some(3))
    );
    let rows = search(
        "tenant-a::reader",
        Some("tenant-a::images"),
        None,
        None,
        None,
        10,
    )?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].info.image_id, tenant);
    assert!(
        search(
            "tenant-b::reader",
            Some("tenant-a::images"),
            None,
            None,
            None,
            10
        )?
        .is_empty()
    );
    Ok(())
}
