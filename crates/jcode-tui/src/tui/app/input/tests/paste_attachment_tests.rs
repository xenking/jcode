#[test]
fn wire_preserves_same_sized_pastes_and_ignores_deleted_placeholders() {
    use jcode_session_types::Attachment;
    let pastes = vec![
        "one\ntwo".into(),
        "three\nfour".into(),
        "stale\ntext\nignored".into(),
    ];
    let (content, attachments) = super::paste_attachment_payload(
        "A [pasted 2 lines] B [pasted 2 lines]",
        "expanded",
        &pastes,
        true,
    );
    assert_eq!(content, "A [Pasted text] B [Pasted text]");
    assert_eq!(
        attachments,
        vec![
            Attachment::PastedText {
                text: "one\ntwo".into(),
                anchor: None,
            },
            Attachment::PastedText {
                text: "three\nfour".into(),
                anchor: None,
            }
        ]
    );
}

#[test]
fn older_daemon_receives_expanded_text() {
    let (content, attachments) = super::paste_attachment_payload(
        "[pasted 2 lines]",
        "one\ntwo",
        &["one\ntwo".into()],
        false,
    );
    assert_eq!(content, "one\ntwo");
    assert!(attachments.is_empty());
}
