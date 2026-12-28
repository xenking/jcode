use super::{HistoryPresentation, bounded::page_records};

#[test]
fn settled_open_wait_has_one_paged_ordinal() {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    use crate::message::{ContentBlock, Role};
    let mut session =
        crate::session::Session::create_with_id("paged-ask-receipt-test".into(), None, None);
    let call = |id: &str, input| ContentBlock::ToolUse {
        id: id.into(),
        name: "ask".into(),
        input,
        thought_signature: None,
    };
    let result = |id: &str, content: &str| ContentBlock::ToolResult {
        tool_use_id: id.into(),
        content: content.into(),
        is_error: None,
    };
    let answer = "User answers:\n1. Which? -> yes\n";
    let mut record = jcode_session_types::AskRecord::from_legacy(answer).unwrap();
    let choice = &mut record.response.answers.as_mut().unwrap()[0];
    choice
        .comments
        .insert("yes".into(), "first line\nsecond line".into());
    choice
        .other_images
        .push(("image/png".into(), "SECRET_IMAGE_DATA".into()));
    session.add_message(
        Role::Assistant,
        vec![call("open", serde_json::json!({"action":"open"}))],
    );
    session.add_message(
        Role::User,
        vec![result("open", r#"{"request_id":"one","revision":0}"#)],
    );
    crate::session::store_open_ask(session.id(), "open", &record).unwrap();
    session.add_message(
        Role::Assistant,
        vec![call(
            "wait",
            serde_json::json!({"action":"wait","request_id":"one"}),
        )],
    );
    session.add_tool_result(
        vec![result("wait", answer)],
        0,
        None,
        Some(Box::new(record)),
        None,
    );
    session.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "next".into(),
            cache_control: None,
        }],
    );
    let rows: Vec<serde_json::Value> = super::bounded::records(&session, HistoryPresentation::Raw)
        .unwrap()
        .iter()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let wait = rows
        .iter()
        .find(|row| row["message"]["tool"]["id"] == "wait")
        .unwrap();
    assert_eq!(wait["message"]["tool"]["ask_receipt"], true);
    assert!(wait["message"]["tool"]["ask"].is_object());
    let next = rows
        .iter()
        .find(|row| row["message"]["content"] == "next")
        .unwrap();
    assert_eq!(next["prompt_offset"], 1);
    let (total, previews) = super::bounded::prompt_previews(&session, 0, 10);
    let clean = super::bounded::records(&session, HistoryPresentation::Clean).unwrap();
    assert_eq!(clean.len(), 2);
    assert!(clean[0].contains("Which?"));
    assert!(clean[1].contains("next"));
    assert_eq!(total, 2);
    assert_eq!(previews.len(), 2);
    assert!(previews[0].text.contains("Which?"), "{}", previews[0].text);
    assert!(previews[0].text.contains("yes"), "{}", previews[0].text);
    assert!(
        previews[0].text.contains("first line\nsecond line"),
        "{}",
        previews[0].text
    );
    assert_eq!(
        previews[0].text,
        "Which?\nyes\nNote: first line\nsecond line\nImage attached"
    );
    assert!(!previews[0].text.contains("SECRET_IMAGE_DATA"));
    assert_eq!(previews[1].ordinal, 1);
    assert_eq!(previews[1].text, "next");
}

#[test]
fn form_only_ask_preview_is_readable_and_excludes_structured_payloads() {
    let record = jcode_session_types::AskRecord::from_legacy(
        "User answers:\n{\"project\":\"first\\nsecond\",\"approved\":true,\"image\":{\"data\":\"secret\"}}",
    ).unwrap();
    let text = record.preview_text();
    assert!(text.contains("project: first\nsecond"));
    assert!(text.contains("approved: true"));
    assert!(!text.contains("secret"));
    assert!(!text.contains("User answers:"));
}

#[test]
fn prompt_preview_keeps_lines_and_removes_encoded_payloads() {
    let encoded = "A".repeat(160);
    let raw = format!(
        "first line\nsecond line <system-reminder>hidden</system-reminder>\n![image]({encoded})"
    );
    let (preview, truncated) = super::bounded::preview_text(&raw);
    assert_eq!(preview, "first line\nsecond line \n[attachment]");
    assert!(!truncated);
    let (preview, truncated) = super::bounded::preview_text(&format!(
        "first\n{}",
        "é".repeat(crate::protocol::PROMPT_PREVIEW_CHARS)
    ));
    assert!(truncated);
    assert!(preview.starts_with("first\n"));
    assert_eq!(
        preview.chars().count(),
        crate::protocol::PROMPT_PREVIEW_CHARS + 1
    );
}

#[test]
fn legacy_ask_result_produces_a_readable_preview() {
    use crate::message::{ContentBlock, Role};
    let mut session =
        crate::session::Session::create_with_id("legacy-paged-ask-preview-test".into(), None, None);
    session.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "legacy".into(),
            name: "ask".into(),
            input: serde_json::json!({}),
            thought_signature: None,
        }],
    );
    let raw = "User answers:\n1. Choose? -> Yes (comment: important)\n";
    session.add_message(
        Role::User,
        vec![ContentBlock::ToolResult {
            tool_use_id: "legacy".into(),
            content: raw.into(),
            is_error: None,
        }],
    );
    let (total, previews) = super::bounded::prompt_previews(&session, 0, 10);
    assert_eq!(total, 1);
    assert!(previews[0].ask);
    assert!(previews[0].text.contains("Choose?"));
    assert!(previews[0].text.contains("Yes"));
    assert!(previews[0].text.contains("important"));
    let rows = super::bounded::records(&session, HistoryPresentation::Raw).unwrap();
    assert!(rows.iter().any(|row| row.contains("User answers:")));
}

#[test]
fn compact_error_runs_keep_raw_history_and_separate_cursors() {
    let row = |role: &str, content: &str| {
        serde_json::json!({"message": {"role": role, "content": content}, "images": [], "prompt_offset": 0}).to_string()
    };
    let raw = vec![
        row("user", "hello"),
        row("error", "paused"),
        row("error", "paused"),
        row("error", "other"),
        row("assistant", "done"),
    ];
    let compact = super::bounded::compact_error_runs(&raw);
    assert_eq!(raw.len(), 5);
    assert_eq!(compact.len(), 4);
    let grouped: serde_json::Value = serde_json::from_str(&compact[1]).unwrap();
    assert!(
        grouped["message"]["content"]
            .as_str()
            .unwrap()
            .contains('2')
    );
    assert_eq!(grouped["message"]["role"], "error");
    assert_eq!(compact[2], raw[3]);
    assert_eq!(compact[3], raw[4]);
    let raw_page = super::bounded::projected_page(&raw, None, 1, HistoryPresentation::Raw).unwrap();
    assert!(
        super::bounded::projected_page(
            &compact,
            raw_page.before.as_deref(),
            1,
            HistoryPresentation::Compact
        )
        .is_err()
    );
    let page =
        super::bounded::projected_page(&compact, None, 1, HistoryPresentation::Compact).unwrap();
    let cursor = page.before.unwrap();
    assert!(
        super::bounded::projected_page(&raw, Some(&cursor), 1, HistoryPresentation::Raw).is_err()
    );
    assert!(
        super::bounded::projected_page(&compact, Some(&cursor), 1, HistoryPresentation::Compact)
            .is_ok()
    );
}

#[test]
fn compact_projection_preserves_distinct_and_non_error_rows() {
    let row = |role: &str, content: &str| {
        serde_json::json!({"message": {"role": role, "content": content}, "images": [], "prompt_offset": 0}).to_string()
    };
    let raw = vec![
        row("system", "same"),
        row("system", "same"),
        row("error", "a"),
        row("error", "b"),
        row("error", "a"),
    ];
    assert_eq!(super::bounded::compact_error_runs(&raw), raw);
}

#[tokio::test]
#[expect(
    clippy::await_holding_lock,
    reason = "exercise the busy-agent history path"
)]
async fn journal_tail_pages_from_live_to_busy_with_snapshot_replay_events() {
    use super::*;
    use crate::message::{ContentBlock, Role};
    use crate::provider::Provider;
    use crate::tool::Registry;
    let _env = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let old_home = jcode_env::var_os("JCODE_HOME");
    struct Restore(Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(value) = self.0.take() {
                crate::env::set_var("JCODE_HOME", value);
            } else {
                crate::env::remove_var("JCODE_HOME");
            }
        }
    }
    let _restore = Restore(old_home);
    crate::env::set_var("JCODE_HOME", home.path());
    let id = "session_paging_busy_journal";
    let mut session = crate::session::Session::create_with_id(id.into(), None, None);
    let add = |s: &mut crate::session::Session, text: &str| {
        s.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: text.into(),
                cache_control: None,
            }],
        )
    };
    add(&mut session, "old");
    session.record_replay_display_message("error", None, "historical failure");
    session.replay_events_mut_for_tests()[0].timestamp =
        chrono::Utc::now() - chrono::Duration::seconds(1);
    add(&mut session, "middle");
    session.save().unwrap();
    add(&mut session, "journal tail");
    session.save().unwrap();
    assert!(
        home.path()
            .join("sessions")
            .join(format!("{id}.journal.jsonl"))
            .exists()
    );
    struct TestProvider;
    #[async_trait::async_trait]
    impl Provider for TestProvider {
        async fn complete(
            &self,
            _: &[crate::message::Message],
            _: &[crate::message::ToolDefinition],
            _: &str,
            _: Option<&str>,
        ) -> anyhow::Result<crate::provider::EventStream> {
            anyhow::bail!("unexpected provider call")
        }
        fn name(&self) -> &str {
            "test"
        }
        fn fork(&self) -> Arc<dyn Provider> {
            Arc::new(Self)
        }
    }
    let provider: Arc<dyn Provider> = Arc::new(TestProvider);
    let agent = Arc::new(Mutex::new(Agent::new_with_session(
        provider,
        Registry::empty(),
        session,
        None,
    )));
    async fn request(
        agent: &Arc<Mutex<Agent>>,
        id: &str,
        before: Option<String>,
    ) -> crate::protocol::ServerEvent {
        let (stream, peer) = crate::transport::stream_pair().unwrap();
        let (_, write) = stream.into_split();
        let writer = Arc::new(Mutex::new(write));
        handle_history_page(1, id, agent, &writer, before, 1, HistoryPresentation::Raw)
            .await
            .unwrap();
        let mut reader = tokio::io::BufReader::new(peer);
        let mut line = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line)
            .await
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }
    let crate::protocol::ServerEvent::HistoryPage {
        before: Some(cursor),
        ..
    } = request(&agent, id, None).await
    else {
        panic!("missing first page")
    };
    let guard = agent.lock().await;
    let event = request(&agent, id, Some(cursor)).await;
    drop(guard);
    let crate::protocol::ServerEvent::HistoryPage { fragments, .. } = event else {
        panic!("expected older page, got {event:?}")
    };
    assert!(fragments[0]["text"].as_str().unwrap().contains("middle"));
}

#[tokio::test]
#[expect(
    clippy::await_holding_lock,
    reason = "This test must keep its process-global home isolated across async operations"
)]
async fn initial_history_page_replays_context_occupancy_but_scrollback_does_not() {
    use super::*;
    use crate::message::{ContentBlock, Role};
    use crate::provider::Provider;
    use crate::tool::Registry;
    let _env = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let old_home = jcode_env::var_os("JCODE_HOME");
    struct Restore(Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(value) = self.0.take() {
                crate::env::set_var("JCODE_HOME", value);
            } else {
                crate::env::remove_var("JCODE_HOME");
            }
        }
    }
    let _restore = Restore(old_home);
    crate::env::set_var("JCODE_HOME", home.path());
    let id = "session_paging_context_occupancy";
    let mut session = crate::session::Session::create_with_id(id.into(), None, None);
    session.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "how full is the context window?".into(),
            cache_control: None,
        }],
    );
    session.add_message_ext(
        Role::Assistant,
        vec![ContentBlock::Text {
            text: "the provider reported the prompt size".into(),
            cache_control: None,
        }],
        None,
        Some(crate::session::StoredTokenUsage {
            prompt_tokens: Some(91_000),
            input_tokens: 1_000,
            output_tokens: 20,
            cache_read_input_tokens: Some(90_000),
            cache_creation_input_tokens: None,
            request_elapsed_ms: None,
            attempt_timings: Vec::new(),
            partial: false,
            response_only: false,
            unpriced: false,
            metered_cost_nanos: None,
        }),
    );
    session.save().unwrap();
    struct TestProvider;
    #[async_trait::async_trait]
    impl Provider for TestProvider {
        async fn complete(
            &self,
            _: &[crate::message::Message],
            _: &[crate::message::ToolDefinition],
            _: &str,
            _: Option<&str>,
        ) -> anyhow::Result<crate::provider::EventStream> {
            anyhow::bail!("unexpected provider call")
        }
        fn name(&self) -> &str {
            "test"
        }
        fn fork(&self) -> Arc<dyn Provider> {
            Arc::new(Self)
        }
    }
    let agent = Arc::new(Mutex::new(Agent::new_with_session(
        Arc::new(TestProvider) as Arc<dyn Provider>,
        Registry::empty(),
        session,
        None,
    )));
    async fn request(
        agent: &Arc<Mutex<Agent>>,
        id: &str,
        before: Option<String>,
    ) -> Vec<crate::protocol::ServerEvent> {
        let (stream, peer) = crate::transport::stream_pair().unwrap();
        let (_, write) = stream.into_split();
        let writer = Arc::new(Mutex::new(write));
        handle_history_page(1, id, agent, &writer, before, 1, HistoryPresentation::Raw)
            .await
            .unwrap();
        drop(writer);
        let mut reader = tokio::io::BufReader::new(peer);
        let mut events = Vec::new();
        loop {
            let mut line = String::new();
            if tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line)
                .await
                .unwrap()
                == 0
            {
                break;
            }
            events.push(serde_json::from_str(&line).unwrap());
        }
        events
    }
    let initial = request(&agent, id, None).await;
    assert!(
        matches!(
            initial.first(),
            Some(crate::protocol::ServerEvent::HistoryPage { .. })
        ),
        "the page leads the attach payload: {initial:?}"
    );
    assert!(
        matches!(
            initial.get(1),
            Some(crate::protocol::ServerEvent::ContextOccupancy {
                prompt_tokens: 91_000,
                ..
            })
        ),
        "the initial page must replay the persisted prompt occupancy: {initial:?}"
    );
    let Some(crate::protocol::ServerEvent::HistoryPage {
        before: Some(cursor),
        ..
    }) = initial.first()
    else {
        panic!("missing first page cursor: {initial:?}")
    };
    let scrollback = request(&agent, id, Some(cursor.clone())).await;
    assert!(
        matches!(
            scrollback.as_slice(),
            [crate::protocol::ServerEvent::HistoryPage { .. }]
        ),
        "scrollback pages carry no attach state: {scrollback:?}"
    );
}

#[test]
fn generated_seventy_megabyte_history_is_bounded_and_lossless() {
    let entries: Vec<String> = (0..70).map(|i| serde_json::json!({"role":"user", "content":format!("{i}:{}", "\"\\\nλ".repeat(170_000))}).to_string()).collect();
    assert!(entries.iter().map(String::len).sum::<usize>() > 64 * 1024 * 1024);
    let mut cursor = None;
    let mut assembled: Vec<String> = vec![String::new(); entries.len()];
    let mut calls = 0;
    loop {
        let page = page_records(&entries, cursor.as_deref(), 128).unwrap();
        let wire = serde_json::to_vec(&page).unwrap();
        assert!(
            wire.len() < 4 * 1024 * 1024,
            "frame is {} bytes",
            wire.len()
        );
        for part in page.fragments {
            assembled[part.index].insert_str(0, &part.text);
        }
        calls += 1;
        cursor = page.before;
        if cursor.is_none() {
            break;
        }
        assert!(calls < 1000);
    }
    assert_eq!(assembled, entries);
}

#[test]
fn cursor_survives_append_but_rejects_changed_boundary() {
    let mut rows = vec!["first".to_owned(), "second".to_owned()];
    let page = page_records(&rows, None, 1).unwrap();
    let cursor = page.before.unwrap();
    rows.push("new".into());
    assert_eq!(
        page_records(&rows, Some(&cursor), 1).unwrap().fragments[0].text,
        "first"
    );
    rows[0] = "rewritten".into();
    assert!(page_records(&rows, Some(&cursor), 1).is_err());
}

#[test]
fn cursor_survives_rows_inserted_before_boundary() {
    let live = vec!["old".to_owned(), "boundary".to_owned(), "new".to_owned()];
    let cursor = page_records(&live, None, 1).unwrap().before.unwrap();
    let persisted = vec![
        "inserted".to_owned(),
        "old".to_owned(),
        "boundary".to_owned(),
        "new".to_owned(),
    ];
    let page = page_records(&persisted, Some(&cursor), 1).unwrap();
    assert_eq!(page.fragments[0].text, "boundary");
}

#[test]
fn shifted_partial_row_keeps_fragment_identity() {
    let row = "x".repeat(1_200_000);
    let first = page_records(std::slice::from_ref(&row), None, 1).unwrap();
    let shifted = vec!["inserted".to_owned(), row];
    let second = page_records(&shifted, first.before.as_deref(), 1).unwrap();
    let third = page_records(&shifted, second.before.as_deref(), 1).unwrap();
    assert_eq!(first.fragments[0].index, second.fragments[0].index);
    assert_eq!(first.fragments[0].index, third.fragments[0].index);
    assert_eq!(third.fragments[0].start, 0);
}

#[test]
fn shifted_ambiguous_boundary_is_not_guessed() {
    let first = vec!["boundary".to_owned(), "tail".to_owned()];
    let cursor = page_records(&first, None, 1).unwrap().before.unwrap();
    let changed = vec![
        "other".to_owned(),
        "boundary".to_owned(),
        "boundary".to_owned(),
    ];
    assert_eq!(
        page_records(&changed, Some(&cursor), 1).unwrap_err(),
        "stale cursor"
    );
}

#[test]
fn bounded_history_images_use_stable_session_ids_even_for_duplicate_payloads() {
    use crate::message::{ContentBlock, Role};
    let mut session = crate::session::Session::create_with_id("image-page-test".into(), None, None);
    for _ in 0..2 {
        session.add_message(
            Role::User,
            vec![ContentBlock::Image {
                media_type: "image/png".into(),
                data: "same".into(),
            }],
        );
    }
    let ids = session.session_images();
    let records = super::bounded::records(&session, HistoryPresentation::Raw).unwrap();
    let image_keys: Vec<String> = records
        .iter()
        .flat_map(|record| {
            let value: serde_json::Value = serde_json::from_str(record).unwrap();
            value["images"]
                .as_array()
                .unwrap()
                .iter()
                .map(|image| image["data"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(
        image_keys,
        ids.iter()
            .map(|image| format!("jcode-lazy:{}", image.image_id))
            .collect::<Vec<_>>()
    );
    assert_ne!(image_keys[0], image_keys[1]);
    let tail = page_records(&records, None, 1).unwrap();
    let first = page_records(&records, tail.before.as_deref(), 1).unwrap();
    for (page, expected) in [(first, &ids[0]), (tail, &ids[1])] {
        let record: serde_json::Value = serde_json::from_str(&page.fragments[0].text).unwrap();
        assert_eq!(
            record["images"][0]["session_image"],
            serde_json::json!({
                "image_id": expected.image_id, "ordinal": expected.ordinal,
            })
        );
    }
    assert_eq!(
        super::image_chunk(&session, &ids[0].image_id, 0).unwrap(),
        (4, "same".into())
    );
    assert_eq!(
        super::image_chunk(&session, &ids[1].image_id, 0).unwrap(),
        (4, "same".into())
    );
}

#[test]
fn paging_restores_the_original_paste_for_each_message_not_the_model_excerpt() {
    use crate::message::{ContentBlock, Role};
    use jcode_session_types::{MessageAttachments, StoredAttachment};
    let mut session = crate::session::Session::create_with_id("paged-paste".into(), None, None);
    let bodies = ["first\n\nsauté\r\n", "second\n\n最後\n"];
    for body in bodies {
        session.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: "a shortened model excerpt".into(),
                cache_control: None,
            }],
        );
        session.set_last_message_attachments(MessageAttachments {
            display_content: "inspect [#paste 1]".into(),
            items: vec![StoredAttachment::PastedText {
                text: body.into(),
                anchor: Some(1),
            }],
        });
    }
    let records = super::bounded::records(&session, HistoryPresentation::Raw).unwrap();
    let mut cursor = None;
    for expected in bodies.iter().rev() {
        let page = page_records(&records, cursor.as_deref(), 1).unwrap();
        let row: serde_json::Value = serde_json::from_str(&page.fragments[0].text).unwrap();
        assert_eq!(row["message"]["content"], "inspect [#paste 1]");
        assert_eq!(
            row["message"]["attachments"][0]["text"].as_str(),
            Some(*expected)
        );
        assert_eq!(row["message"]["attachments"][0]["anchor"], 1);
        cursor = page.before;
    }
    assert!(cursor.is_none());
}

#[test]
fn paged_rows_keep_their_author_and_automation_is_not_an_owner_prompt() {
    use crate::message::{ContentBlock, Role};
    let author = jcode_session_types::MessageAuthor::Automation {
        source: "review-hub".into(),
    };
    let mut session = crate::session::Session::create_with_id("author-test".into(), None, None);
    for (content, author) in [("round", Some(author.clone())), ("typed", None)] {
        session.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: content.into(),
                cache_control: None,
            }],
        );
        session.set_last_message_author(author);
    }
    for view in [HistoryPresentation::Raw, HistoryPresentation::Clean] {
        let rows: Vec<serde_json::Value> = super::bounded::records(&session, view)
            .unwrap()
            .iter()
            .map(|row| serde_json::from_str(row).unwrap())
            .collect();
        assert_eq!(rows[0]["message"]["content"], "round");
        assert_eq!(rows[0]["message"]["author"], serde_json::json!(author));
        assert!(rows[1]["message"].get("author").is_none());
        assert_eq!(rows[1]["prompt_offset"], 0);
    }
    let (total, previews) = super::bounded::prompt_previews(&session, 0, 8);
    assert_eq!(total, 1);
    assert_eq!(previews[0].text, "typed");
}

#[test]
fn prompt_offsets_count_answered_ask_results() {
    use crate::message::{ContentBlock, Role};
    let mut session = crate::session::Session::create_with_id("offset-test".into(), None, None);
    session.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "first".into(),
            cache_control: None,
        }],
    );
    session.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "ask-1".into(),
            name: "ask".into(),
            input: serde_json::json!({"questions": []}),
            thought_signature: None,
        }],
    );
    session.add_message(
        Role::User,
        vec![ContentBlock::ToolResult {
            tool_use_id: "ask-1".into(),
            content: "User answers:\n1. Which? -> B\n".into(),
            is_error: None,
        }],
    );
    session.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "last".into(),
            cache_control: None,
        }],
    );
    let records = super::bounded::records(&session, HistoryPresentation::Raw).unwrap();
    let last: serde_json::Value = serde_json::from_str(records.last().unwrap()).unwrap();
    assert_eq!(last["message"]["content"], "last");
    assert_eq!(last["prompt_offset"], 2);
}

#[test]
fn bounded_history_keeps_tool_and_client_ask_records() {
    use crate::message::{ContentBlock, Role};
    use jcode_session_types::{AskOpener, AskRecord};

    let mut session = crate::session::Session::create_with_id("ask-page-test".into(), None, None);
    let answered = AskRecord::from_legacy("User answers:\n1. Which? -> B\n").unwrap();
    let tool = AskRecord::withdrawn(answered.questions.clone(), "Batch changed".into());
    let client = AskRecord::opened_by_client(
        answered.questions,
        answered.response,
        AskOpener {
            client: "Review hub".into(),
            key: "merge:1".into(),
        },
        "Desktop".into(),
    );
    session.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "ask-1".into(),
            name: "ask".into(),
            input: serde_json::json!({}),
            thought_signature: None,
        }],
    );
    session.add_tool_result(
        vec![ContentBlock::ToolResult {
            tool_use_id: "ask-1".into(),
            content: tool.model_text(),
            is_error: None,
        }],
        1,
        None,
        Some(Box::new(tool.clone())),
        None,
    );
    session.add_client_ask_record(client.clone());

    let records = super::bounded::records(&session, HistoryPresentation::Raw).unwrap();
    let page = page_records(&records, None, 8).unwrap();
    let [client_row, tool_row] = &page.fragments[..] else {
        panic!("expected two decision rows")
    };
    let tool_row: serde_json::Value = serde_json::from_str(&tool_row.text).unwrap();
    let client_row: serde_json::Value = serde_json::from_str(&client_row.text).unwrap();
    assert_eq!(
        tool_row["message"]["tool"]["ask"],
        serde_json::to_value(tool).unwrap()
    );
    assert_eq!(
        client_row["message"]["ask"],
        serde_json::to_value(client).unwrap()
    );
    assert!(tool_row["message"].get("ask").is_none());
    assert!(client_row["message"]["tool"].is_null());
}

#[test]
fn bounded_history_keeps_a_failed_call_and_memory_entries() {
    use crate::message::{ContentBlock, Role};

    let mut session =
        crate::session::Session::create_with_id("failed-page-test".into(), None, None);
    let recalled = jcode_session_types::MemoryDisplay {
        action: jcode_session_types::MemoryDisplayAction::Recalled,
        query: None,
        items: Vec::new(),
    };
    for (id, failed, memory) in [
        ("bad", Some(true), None),
        ("ok", None, Some(Box::new(recalled.clone()))),
    ] {
        session.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: id.into(),
                name: "memory".into(),
                input: serde_json::json!({}),
                thought_signature: None,
            }],
        );
        session.add_tool_result(
            vec![ContentBlock::ToolResult {
                tool_use_id: id.into(),
                content: "result".into(),
                is_error: failed,
            }],
            1,
            None,
            None,
            memory,
        );
    }
    let records = super::bounded::records(&session, HistoryPresentation::Raw).unwrap();
    let page = page_records(&records, None, 8).unwrap();
    let rows: Vec<serde_json::Value> = page
        .fragments
        .iter()
        .map(|fragment| serde_json::from_str(&fragment.text).unwrap())
        .collect();
    let row = |id: &str| {
        rows.iter()
            .find(|row| row["message"]["tool"]["id"] == id)
            .unwrap()
    };
    assert_eq!(row("bad")["message"]["tool"]["is_error"], true);
    assert!(row("ok")["message"]["tool"].get("is_error").is_none());
    assert_eq!(
        row("ok")["message"]["memory"],
        serde_json::to_value(recalled).unwrap()
    );
}

#[test]
fn complete_rows_are_returned_before_a_large_older_row() {
    let rows = vec!["large".repeat(200_000), "recent".into()];
    let page = page_records(&rows, None, 128).unwrap();
    assert_eq!(page.fragments.len(), 1);
    assert_eq!(page.fragments[0].text, "recent");
    let older = page_records(&rows, page.before.as_deref(), 128).unwrap();
    assert_eq!(older.fragments.len(), 1);
    assert!(older.fragments[0].start > 0);
}

#[test]
#[ignore = "creates a synthetic >64 MiB session in JCODE_HOME for isolated runtime testing"]
fn generate_large_runtime_fixture() {
    use crate::message::{ContentBlock, Role};
    use crate::session::{Session, StoredCompactionState};
    let home = jcode_env::var("JCODE_HOME").expect("isolated JCODE_HOME required");
    assert!(home.contains("hmb2"), "refuse non-scratch JCODE_HOME");
    let mut session = Session::create_with_id(
        "session_bounded_fixture".into(),
        None,
        Some("Synthetic bounded history".into()),
    );
    for i in 0..100 {
        let text = if i == 0 {
            format!("large synthetic {}", "x".repeat(70 * 1024 * 1024))
        } else {
            format!("synthetic user prompt {i}")
        };
        let mut blocks = vec![ContentBlock::Text {
            text,
            cache_control: None,
        }];
        if i == 95 || i == 30 {
            blocks.push(ContentBlock::Image { media_type: "image/png".into(), data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jxFoAAAAASUVORK5CYII=".into() });
        }
        session.add_message(Role::User, blocks);
        session.add_message(
            Role::Assistant,
            vec![ContentBlock::Text {
                text: format!("synthetic answer {i}"),
                cache_control: None,
            }],
        );
        if i == 97 {
            session.add_message(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: "synthetic-swarm".into(),
                    name: "functions.swarm".into(),
                    input: serde_json::json!({"action":"spawn","label":"test"}),
                    thought_signature: None,
                }],
            );
            session.add_message(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: "synthetic-swarm".into(),
                    content: "spawned".into(),
                    is_error: None,
                }],
            );
        }
    }
    session.adopt_compaction(Some(StoredCompactionState {
        summary_text: "synthetic summary".into(),
        plan_context: None,
        openai_encrypted_content: None,
        snapcompact: None,
        covers_up_to_turn: 80,
        original_turn_count: 100,
        compacted_count: 160,
    }));
    let dir = std::path::Path::new(&home).join("sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("session_bounded_fixture.json");
    let file = std::fs::File::create(&path).unwrap();
    serde_json::to_writer(std::io::BufWriter::new(file), &session).unwrap();
    assert!(std::fs::metadata(path).unwrap().len() > 64 * 1024 * 1024);
}

/// Desktop restores a session from these pages, so a failed call must keep
/// its failure here as well as in the full history reply.
#[test]
fn a_failed_tool_record_keeps_its_failure() {
    use crate::message::{ContentBlock, Role};
    let mut session = crate::session::Session::create_with_id("paged-failure".into(), None, None);
    for (id, failed) in [("ok", None), ("bad", Some(true))] {
        session.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: id.into(),
                name: "memory".into(),
                input: serde_json::json!({}),
                thought_signature: None,
            }],
        );
        session.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: id.into(),
                content: format!("Error: {id}"),
                is_error: failed,
            }],
        );
    }
    let failed: Vec<_> = super::bounded::records(&session, HistoryPresentation::Raw)
        .unwrap()
        .iter()
        .map(|record| serde_json::from_str::<serde_json::Value>(record).unwrap())
        .filter(|record| record["message"]["role"] == "tool")
        .map(|record| record["message"]["tool"]["is_error"].clone())
        .collect();
    assert_eq!(
        failed,
        [serde_json::Value::Null, serde_json::Value::Bool(true)]
    );
}

#[test]
fn history_page_records_carry_the_same_row_ids_as_history() {
    use crate::message::{ContentBlock, Role};
    let session_id = "session_paged_row_ids";
    let mut session = crate::session::Session::create_with_id(session_id.into(), None, None);
    let prompt = session.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "hello".into(),
            cache_control: None,
        }],
    );
    session.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "call_paged".into(),
            name: "bash".into(),
            input: serde_json::json!({}),
            thought_signature: None,
        }],
    );
    let tool_results = session.add_message(
        Role::User,
        vec![
            ContentBlock::ToolResult {
                tool_use_id: "call_paged".into(),
                content: "first".into(),
                is_error: None,
            },
            ContentBlock::ToolResult {
                tool_use_id: "call_paged".into(),
                content: "second".into(),
                is_error: None,
            },
        ],
    );
    session.record_replay_display_message("error", None, "boom");

    let records: Vec<serde_json::Value> =
        super::bounded::records(&session, HistoryPresentation::Raw)
            .unwrap()
            .iter()
            .map(|record| serde_json::from_str(record).unwrap())
            .collect();
    assert_eq!(prompt, session.message_at(0).unwrap().id);
    assert_eq!(tool_results, session.message_at(2).unwrap().id);
    let stored_row_id = |index: usize, ordinal: usize| {
        let message = session.message_at(index).unwrap();
        let timestamp_key = message
            .timestamp
            .map(|at| at.timestamp_millis().to_string())
            .unwrap_or_else(|| "none".into());
        format!(
            "{}:{}:{}:0:{}",
            session.id(),
            message.id,
            timestamp_key,
            ordinal
        )
    };
    let rendered = crate::session::render_messages(&session);
    assert_eq!(records.len(), rendered.len());
    for (record, row) in records.iter().zip(&rendered) {
        assert_eq!(
            record["message"].get("id").and_then(|value| value.as_str()),
            row.id.as_deref()
        );
    }
    let prompt_record = records
        .iter()
        .find(|record| record["message"]["content"] == "hello")
        .unwrap();
    assert_eq!(prompt_record["message"]["id"], stored_row_id(0, 0));
    let tool_ids: Vec<_> = records
        .iter()
        .filter(|record| record["message"]["role"] == "tool")
        .map(|record| record["message"]["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(tool_ids, [stored_row_id(2, 0), stored_row_id(2, 1)]);
    let error = records
        .iter()
        .find(|record| record["message"]["role"] == "error")
        .expect("error display row");
    assert!(error["message"].get("id").is_none());
}

#[test]
fn clean_pages_preserve_turns_and_user_images_across_hidden_tool_runs() {
    use super::bounded::{projected_page, records};
    use crate::message::{ContentBlock, Role};
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut session = crate::session::Session::create_with_id("clean-pages".into(), None, None);
    let text = |s: &str| ContentBlock::Text {
        text: s.into(),
        cache_control: None,
    };
    let image = |s: &str| ContentBlock::Image {
        media_type: "image/png".into(),
        data: s.into(),
    };
    session.add_message(Role::User, vec![text("first"), image("original")]);
    for i in 0..260 {
        let (name, input) = if i == 0 {
            ("ask", serde_json::json!({"action":"withdraw"}))
        } else {
            ("read", serde_json::json!({"path":"hidden"}))
        };
        session.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: i.to_string(),
                name: name.into(),
                input,
                thought_signature: None,
            }],
        );
        session.add_message(
            Role::User,
            vec![
                ContentBlock::ToolResult {
                    tool_use_id: i.to_string(),
                    content: "private receipt".into(),
                    is_error: None,
                },
                image("tool-image"),
            ],
        );
    }
    session.add_message(
        Role::Assistant,
        vec![
            ContentBlock::ReasoningTrace {
                text: "internal".into(),
            },
            text("done"),
        ],
    );
    session.add_message(Role::User, vec![text("second")]);
    let clean = records(&session, HistoryPresentation::Clean).unwrap();
    let full = records(&session, HistoryPresentation::Raw).unwrap();
    assert!(full.len() > 260);
    assert_eq!(clean.len(), 3);
    for hidden in [
        "original",
        "tool-image",
        "private receipt",
        "internal",
        "hidden",
    ] {
        assert!(!clean.iter().any(|row| row.contains(hidden)));
    }
    let row = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
    assert_eq!(
        row(&clean[0])["message"]["content"],
        row(&full[0])["message"]["content"]
    );
    assert!(
        row(&clean[0])["images"][0]["data"]
            .as_str()
            .unwrap()
            .starts_with("jcode-lazy:img_")
    );
    assert_eq!(row(&clean[1])["message"]["content"], "done");
    assert_eq!(row(&clean[2])["prompt_offset"], 1);
    let page = projected_page(&clean, None, 2, HistoryPresentation::Clean).unwrap();
    let cursor = page.before.unwrap();
    for presentation in [HistoryPresentation::Raw, HistoryPresentation::Compact] {
        assert!(projected_page(&full, Some(&cursor), 1, presentation).is_err());
    }
    let first = projected_page(&clean, Some(&cursor), 2, HistoryPresentation::Clean).unwrap();
    assert!(first.before.is_none());
    assert_eq!(first.fragments[0].text, clean[0]);
}

#[test]
#[ignore]
fn compare_history_presentations_on_copied_session() {
    use super::bounded::{compact_error_runs, projected_page, records};
    let path = jcode_env::var_os("JCODE_TEST_HISTORY_COPY").unwrap();
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let started = std::time::Instant::now();
    let session = crate::session::Session::load_from_path(std::path::Path::new(&path)).unwrap();
    eprintln!("load {:?}", started.elapsed());
    for (name, view) in [
        ("compact", HistoryPresentation::Compact),
        ("clean", HistoryPresentation::Clean),
    ] {
        for _ in 0..3 {
            let start = std::time::Instant::now();
            let rows = records(&session, view).unwrap();
            let rows = if view == HistoryPresentation::Compact {
                compact_error_runs(&rows)
            } else {
                rows
            };
            let page = projected_page(&rows, None, 128, view).unwrap();
            let time = start.elapsed();
            let mut pages = 1;
            let mut cursor = page.before;
            while cursor.is_some() {
                cursor = projected_page(&rows, cursor.as_deref(), 128, view)
                    .unwrap()
                    .before;
                pages += 1;
            }
            eprintln!(
                "{} build={:?} rows={} total_bytes={} pages={} tail_bytes={} tail_rows={}",
                name,
                time,
                rows.len(),
                rows.iter().map(String::len).sum::<usize>(),
                pages,
                page.fragments.iter().map(|f| f.text.len()).sum::<usize>(),
                page.fragments.len()
            );
        }
    }
}
