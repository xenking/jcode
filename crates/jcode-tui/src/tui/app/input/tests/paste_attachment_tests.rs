#[test]
fn wire_preserves_same_sized_pastes_and_ignores_deleted_placeholders() {
    use jcode_session_types::Attachment;
    let pastes = vec![
        "one\ntwo".into(),
        "three\nfour".into(),
        "stale\ntext\nignored".into(),
    ];
    let (content, attachments) = super::paste_attachment_payload(
        "A [pasted 2 lines] B [pasted 2 lines #2]",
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
fn deleting_or_moving_equal_size_pastes_never_rebinds_their_content() {
    use jcode_session_types::Attachment;
    let pastes = vec![String::from("one\ntwo"), String::from("three\nfour")];
    let first = "[pasted 2 lines]";
    let second = "[pasted 2 lines #2]";
    for (raw, kept) in [(first, 0), (second, 1)] {
        let expanded = super::expand_paste_placeholders_with(&pastes, raw);
        assert_eq!(expanded, pastes[kept]);
        let (content, files) = super::paste_attachment_payload(raw, &expanded, &pastes, true);
        assert_eq!(content, "[Pasted text]");
        assert_eq!(
            files,
            vec![Attachment::PastedText {
                text: pastes[kept].clone(),
                anchor: None
            }]
        );
    }
    let raw = format!("{second} {first}");
    let (_, files) = super::paste_attachment_payload(&raw, "", &pastes, true);
    assert!(matches!(&files[0], Attachment::PastedText {text, ..} if text == &pastes[1]));
    assert_eq!(
        super::expand_paste_placeholders_with(
            &[pastes[0].clone(), format!("note\n{first}")],
            second
        ),
        format!("note\n{first}")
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

#[test]
fn reloading_an_unnumbered_stash_keeps_each_paste_and_undo_cursor() {
    let old = "ñ [pasted 2 lines] [pasted 2 lines] [pasted 1 line]";
    let mut stash: super::ComposerDraft = serde_json::from_value(serde_json::json!({
        "text": old, "cursor": old.len(), "pastes": ["a\nb", "c\nd", "z"],
        "undo": [["[pasted 2 lines]",0],[old, old.rfind(' ').unwrap()]]
    }))
    .unwrap();
    stash.number_pastes();
    assert_eq!(stash.cursor_pos, stash.input.len());
    assert_eq!(
        super::expand_paste_placeholders_with(&stash.pasted_contents, &stash.input),
        "ñ a\nb c\nd z"
    );
    assert_eq!(stash.undo[0].0, "[pasted 2 lines]");
    assert_eq!(stash.undo[1].0, stash.input);
    assert_eq!(stash.undo[1].1, old.rfind(' ').unwrap() + 3);
}

#[test]
fn legacy_stash_keeps_the_last_surviving_equal_length_pastes() {
    let old = "sent [pasted 2 lines] + [pasted 2 lines]";
    let mut stash: super::ComposerDraft = serde_json::from_value(serde_json::json!({
        "text": old, "cursor": old.len(), "pastes": ["deleted\none", "stay\ntwo", "stay\nthree"]
    }))
    .unwrap();
    stash.number_pastes();
    assert_eq!(stash.cursor_pos, stash.input.len());
    assert_eq!(
        super::expand_paste_placeholders_with(&stash.pasted_contents, &stash.input),
        "sent stay\ntwo + stay\nthree"
    );
}
