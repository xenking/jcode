use jcode_session_types::Attachment;

#[test]
fn positioned_pastes_preserve_order_and_bytes_without_expanding_nested_anchors() {
    let dir = tempfile::tempdir().unwrap();
    let js = "const fn = async () => tools.mcp__xdev__gitlab_api_get();\r\n[#paste 2]\n";
    let markdown = "# Заголовок\n\n```\nverbatim\n```\n";
    let mut prompt = "before[#paste 1]between[#paste 2]after".to_owned();
    let prepared = prepare(
        dir.path(),
        vec![
            Attachment::PastedText {
                text: markdown.into(),
                anchor: Some(2),
            },
            Attachment::PastedText {
                text: js.into(),
                anchor: Some(1),
            },
        ],
    )
    .unwrap();
    prepared.apply_to(&mut prompt);
    assert_eq!(
        prompt,
        format!(
            "before\n\n[Paste #1: javascript, {} bytes]\n```javascript\n{js}\n```\n\nbetween\n\n[Paste #2: markdown, {} bytes]\n````markdown\n{markdown}\n````\n\nafter",
            js.len(),
            markdown.len(),
        )
    );
}

#[test]
fn prepares_text_images_and_binary_for_model() {
    let dir = tempfile::tempdir().unwrap();
    let result = prepare(
        dir.path(),
        vec![
            Attachment::File {
                name: "code.rs".into(),
                mime: "text/plain".into(),
                size: 3,
                data: Some("YWJj".into()),
                path: None,
            },
            Attachment::File {
                name: "photo.png".into(),
                mime: "image/png".into(),
                size: 3,
                data: Some("AQID".into()),
                path: None,
            },
            Attachment::File {
                name: "data.bin".into(),
                mime: "application/octet-stream".into(),
                size: 3,
                data: Some("AQID".into()),
                path: None,
            },
            Attachment::PastedText {
                text: "one\ntwo".into(),
                anchor: None,
            },
        ],
    )
    .unwrap();
    assert!(result.text.contains("code.rs"));
    assert!(result.text.contains("abc"));
    assert!(result.text.contains("one\ntwo"));
    assert_eq!(result.images, vec![("image/png".into(), "AQID".into())]);
    assert!(result.text.contains("data.bin"));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    assert_eq!(result.items.len(), 4);
    assert!(
        matches!(&result.items[3], jcode_session_types::StoredAttachment::PastedText { text, .. } if text == "one\ntwo")
    );
    assert!(
        matches!(&result.items[2], jcode_session_types::StoredAttachment::File { path: Some(path), .. } if std::path::Path::new(path).is_file())
    );
}

#[test]
fn code_file_with_generic_mime_reaches_model() {
    let dir = tempfile::tempdir().unwrap();
    let result = prepare(dir.path(), vec![Attachment::File {
        name: "main.rs".into(), mime: "application/octet-stream".into(), size: 3,
        data: Some("YWJj".into()), path: None,
    }]).unwrap();
    assert!(result.text.contains("abc"));
    assert!(result.text.contains("main.rs"));
}

#[test]
fn rejects_mismatched_size_ambiguous_source_and_oversized_data() {
    let dir = tempfile::tempdir().unwrap();
    let file = |size, data: &str, path: Option<&str>| Attachment::File {
        name: "a".into(), mime: "text/plain".into(), size, data: Some(data.into()), path: path.map(str::to_owned),
    };
    assert!(prepare(dir.path(), vec![file(2, "YWJj", None)]).is_err());
    assert!(prepare(dir.path(), vec![file(3, "YWJj", Some("/tmp/a"))]).is_err());
    assert!(prepare(dir.path(), vec![file(MAX_FILE_BYTES as u64 + 1, "", None)]).is_err());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// 2026-11-19: a 3 MB `sample` dump attached from Finder was inlined whole and
/// the first request of a new session was rejected at 1.5M tokens.
#[test]
fn large_text_reaches_the_model_as_a_file_reference() {
    let dir = tempfile::tempdir().unwrap();
    let body = "frame 0x1045 jcode::main\n".repeat(8 * 1024);
    assert!(body.len() > MAX_INLINE_TEXT_BYTES);
    let result = prepare(
        dir.path(),
        vec![
            Attachment::File {
                name: "Sample of jcode.txt".into(),
                mime: "text/plain".into(),
                size: body.len() as u64,
                data: Some(STANDARD.encode(&body)),
                path: None,
            },
            Attachment::PastedText {
                text: body.clone(),
                anchor: Some(2),
            },
        ],
    )
    .unwrap();

    let mut prompt = "before[#paste 2]after".to_owned();
    result.apply_to(&mut prompt);
    assert!(
        !prompt.contains("jcode::main"),
        "large content must stay out of the prompt"
    );
    assert!(prompt.len() < 2048, "prompt grew by {} bytes", prompt.len());
    assert!(prompt.starts_with("before\n\n[Paste #2:") && prompt.contains("]\n\nafter"));
    let jcode_session_types::StoredAttachment::File {
        path: Some(path), ..
    } = &result.items[0]
    else {
        panic!("large text file must be saved: {:?}", result.items[0]);
    };
    assert_eq!(std::fs::read_to_string(path).unwrap(), body);
    assert!(
        result.text.contains(path.as_str()),
        "the model needs the saved path: {}",
        result.text
    );
    assert!(
        matches!(&result.items[1], jcode_session_types::StoredAttachment::PastedText { text, anchor: Some(2) } if *text == body)
    );
    let paths = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(paths.len(), 2);
    let paste_path = paths
        .iter()
        .find(|saved| saved.as_path() != Path::new(path))
        .unwrap();
    assert_eq!(std::fs::read(paste_path).unwrap(), body.as_bytes());
    assert!(prompt.contains(paste_path.to_str().unwrap()));
}

#[test]
fn text_at_the_inline_limit_is_still_inlined() {
    let dir = tempfile::tempdir().unwrap();
    let body = "a".repeat(MAX_INLINE_TEXT_BYTES);
    let result = prepare(dir.path(), vec![Attachment::File {
        name: "notes.md".into(), mime: "text/markdown".into(), size: body.len() as u64,
        data: Some(STANDARD.encode(&body)), path: None,
    }]).unwrap();
    assert!(result.text.contains(&body));
    assert_eq!(std::fs::read_dir(dir.path()).map(|d| d.count()).unwrap_or(0), 0);
}
