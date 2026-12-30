use super::*;

#[tokio::test]
async fn the_pending_snapshot_lists_what_each_attachment_may_answer() {
    let session = "snapshot-session";
    let (owner, mut owner_rx) = client(session, true);
    let (peer, mut peer_rx) = client(session, false);
    let (unrelated, _unrelated_rx) = client("snapshot-other-session", false);
    let normal = spawn_ask(request(session, "snapshot-normal"));
    let premium = spawn_ask(AskRequest {
        kind: AskKind::PremiumSpawn,
        ..request(session, "snapshot-premium")
    });
    next(&mut owner_rx).await;
    next(&mut owner_rx).await;
    next(&mut peer_rx).await;
    assert_eq!(
        owner.pending_ask_ids(),
        ["ask-snapshot-normal", "ask-snapshot-premium"]
    );
    assert_eq!(peer.pending_ask_ids(), ["ask-snapshot-normal"]);
    assert!(unrelated.pending_ask_ids().is_empty());
    withdraw(session);
    let _ = (normal.await, premium.await);
}

#[tokio::test]
async fn a_client_ask_is_shown_to_every_client_and_only_its_opener_path_changes_it() {
    let session = "client-ask-session";
    let opener = AskOpener {
        client: "Review hub".into(),
        key: "merge:batch-1".into(),
    };
    let (legacy_tx, _legacy_rx) = mpsc::unbounded_channel();
    let (event_tx, mut desktop) = mpsc::unbounded_channel();
    let first = attach_connection(session, legacy_tx, false, "Desktop".into(), Some(event_tx));
    let (legacy_tx, _paired_legacy_rx) = mpsc::unbounded_channel();
    let (event_tx, mut paired) = mpsc::unbounded_channel();
    let _second = attach_connection(session, legacy_tx, false, "Paired".into(), Some(event_tx));

    let opened = open_client(session, opener.clone(), vec![question("Merge?")], None)
        .await
        .unwrap();
    let answer = opened.answer.expect("a new ask has a waiter");
    for queue in [&mut desktop, &mut paired] {
        let Ok(ServerEvent::AskUserRequest {
            request_id,
            requester_label,
            opened_by,
            ..
        }) = queue.try_recv()
        else {
            panic!("client ask card")
        };
        assert_eq!(request_id, opened.request_id);
        assert_eq!(requester_label.as_deref(), Some("Review hub"));
        assert_eq!(opened_by.as_ref(), Some(&opener));
    }

    let again = open_client(session, opener.clone(), vec![question("Other?")], None)
        .await
        .unwrap();
    assert_eq!(again.request_id, opened.request_id);
    assert!(again.answer.is_none());
    assert!(desktop.try_recv().is_err());

    assert!(!answer_with_text(session, "Go", Vec::new()));
    assert!(pending_for(session).is_empty());
    assert!(withdraw_ask(session, &opened.request_id, "agent".into()).is_err());
    assert!(
        update(
            session,
            &opened.request_id,
            Some(vec![question("x?")]),
            None
        )
        .is_err()
    );
    assert_eq!(list_client(session).len(), 1);

    assert_eq!(
        update_client(
            session,
            &opened.request_id,
            Some(vec![question("Merge now?")]),
            None
        )
        .unwrap(),
        1
    );
    assert!(matches!(
        paired.try_recv(),
        Ok(ServerEvent::AskUserRequest {
            revision: Some(1),
            ..
        })
    ));
    let _ = desktop.try_recv();
    first
        .answer(
            &opened.request_id,
            AskResponse {
                revision: Some(1),
                answers: Some(vec![AskAnswer {
                    selected: vec!["B".into()],
                    ..AskAnswer::default()
                }]),
                fields: None,
            },
        )
        .unwrap();
    let answered = answer.await.unwrap().unwrap();
    assert_eq!(answered.by, "Desktop");
    assert_eq!(answered.questions[0].question, "Merge now?");
    assert!(matches!(
        paired.try_recv(),
        Ok(ServerEvent::AskClosed { closure: AskClosure::Answered { by }, .. }) if by == "Desktop"
    ));
    assert!(list_client(session).is_empty());

    let withdrawn = open_client(session, opener.clone(), vec![question("Again?")], None)
        .await
        .unwrap();
    assert_ne!(withdrawn.request_id, opened.request_id);
    assert!(withdraw_client(session, &opened.request_id, "Late".into()).is_err());
    withdraw_client(session, &withdrawn.request_id, "Batch changed".into()).unwrap();
    assert!(matches!(
        withdrawn.answer.unwrap().await,
        Ok(Err(AskFailure::WithdrawnWithReason(reason))) if reason == "Batch changed"
    ));
    let fresh = open_client(session, opener, vec![question("Again?")], None)
        .await
        .unwrap();
    assert_ne!(fresh.request_id, withdrawn.request_id);
    assert_eq!(
        first.answer(
            &withdrawn.request_id,
            serde_json::from_str(&pick("B")).unwrap()
        ),
        Err(AskAnswerRejection::NotPending)
    );
    withdraw_client(session, &fresh.request_id, "Done".into()).unwrap();
}

#[tokio::test]
async fn client_ask_reconnect_reuses_only_the_open_instance_in_this_session() {
    let session = "client-ask-reconnect";
    let other = "client-ask-parallel";
    let open = |session: &'static str| {
        open_client(
            session,
            AskOpener {
                client: "Desktop".into(),
                key: "review".into(),
            },
            vec![question("Merge?")],
            None,
        )
    };
    let (first, _rx) = client(session, false);
    let (_second, _other_rx) = client(other, false);
    let (left, right, separate) = tokio::join!(open(session), open(session), open(other));
    let (left, right, separate) = (left.unwrap(), right.unwrap(), separate.unwrap());
    assert_eq!(left.request_id, right.request_id);
    assert_ne!(left.answer.is_some(), right.answer.is_some());
    assert_ne!(left.request_id, separate.request_id);
    let id = left.request_id;
    let answer = left.answer.or(right.answer).unwrap();
    update_client(session, &id, Some(vec![question("Updated?")]), None).unwrap();
    drop(first);
    let (legacy_tx, _legacy) = mpsc::unbounded_channel();
    let (tx, mut cards) = mpsc::unbounded_channel();
    let _restored = attach_connection(session, legacy_tx, false, "Desktop".into(), Some(tx));
    let retry = open(session).await.unwrap();
    assert_eq!(retry.request_id, id);
    assert_eq!(retry.revision, 1);
    assert!(retry.answer.is_none());
    assert!(matches!(cards.try_recv(), Ok(ServerEvent::AskUserRequest {
        request_id, revision: Some(1), questions, ..
    }) if request_id == id && questions[0].question == "Updated?"));
    assert!(cards.try_recv().is_err());
    withdraw_client(session, &id, "Done".into()).unwrap();
    assert!(matches!(
        answer.await,
        Ok(Err(AskFailure::WithdrawnWithReason(_)))
    ));
    assert_eq!(list_client(other).len(), 1);
    withdraw_client(other, &separate.request_id, "Done".into()).unwrap();
}

#[tokio::test]
async fn a_stopped_session_drops_its_client_asks_so_the_opener_hears_session_gone() {
    let session = "client-ask-stopped-session";
    let (legacy_tx, _legacy_rx) = mpsc::unbounded_channel();
    let (event_tx, mut desktop) = mpsc::unbounded_channel();
    let _client = attach_connection(session, legacy_tx, false, "Desktop".into(), Some(event_tx));
    let opened = open_client(
        session,
        AskOpener {
            client: "Review hub".into(),
            key: "merge:gone".into(),
        },
        vec![question("Merge?")],
        None,
    )
    .await
    .unwrap();
    assert!(matches!(
        desktop.try_recv(),
        Ok(ServerEvent::AskUserRequest { .. })
    ));
    withdraw(session);
    assert!(matches!(
        desktop.try_recv(),
        Ok(ServerEvent::AskClosed {
            closure: AskClosure::Withdrawn { .. },
            ..
        })
    ));
    assert!(opened.answer.unwrap().await.is_err());
    assert!(list_client(session).is_empty());
}

fn reply_png() -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(1, 1)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    bytes.into_inner()
}

fn reply_part(
    target: crate::protocol::ReplyTarget,
    name: &str,
    bytes: &[u8],
) -> crate::protocol::ReplyAttachment {
    use base64::Engine as _;
    crate::protocol::ReplyAttachment {
        target,
        file: jcode_session_types::Attachment::File {
            name: name.into(),
            mime: if name.ends_with(".png") {
                "image/png"
            } else {
                "text/plain"
            }
            .into(),
            size: bytes.len() as u64,
            data: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
            path: None,
        },
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn reply_attachments_follow_the_selected_comment_and_other_once() {
    use crate::protocol::ReplyTarget::*;
    use crate::tool::{Tool, ToolContext, ToolExecutionMode, read::ReadTool};
    use serde_json::json;
    let _guard = crate::storage::lock_test_env();
    let home = StopHome::new();
    let session = "reply-scope";
    let (owner, mut cards) = client(session, true);
    let (stranger, _rx) = client("other-scope", true);
    let mut req = request(session, "media");
    req.questions[0].multi_select = true;
    req.questions[0].allow_other = true;
    let questions = req.questions.clone();
    let waiter = spawn_ask(req);
    let card = next(&mut cards).await;
    let id = &card.request_id;
    let reply: AskResponse = serde_json::from_value(json!({"answers":[{"selected":["B"],"comments":{"B":"look [#file 1] here"},"other":"[#file 2] then [#file 1]"}]})).unwrap();
    let target = Other { question: 1 };
    let parts = vec![
        reply_part(target.clone(), "one.txt", b"First note"),
        reply_part(
            Comment {
                question: 1,
                option: "B".into(),
            },
            "pic.png",
            &reply_png(),
        ),
        reply_part(target.clone(), "two.txt", b"Second note"),
    ];
    let send = |a: AskResponse, files| owner.answer_with_attachments(id, a, files);
    assert_eq!(
        stranger
            .answer_with_attachments(id, reply.clone(), parts.clone())
            .await,
        Err(AskAnswerRejection::NotPending)
    );
    assert_eq!(
        send(
            AskResponse {
                revision: Some(3),
                ..reply.clone()
            },
            parts.clone()
        )
        .await,
        Err(AskAnswerRejection::RevisionChanged)
    );
    let mut mismatched = reply_part(target.clone(), "short.txt", b"abc");
    if let jcode_session_types::Attachment::File { size, .. } = &mut mismatched.file {
        *size = 2;
    }
    for bad in [
        mismatched,
        reply_part(
            Comment {
                question: 1,
                option: "A (Recommended)".into(),
            },
            "hidden.txt",
            b"",
        ),
        reply_part(Other { question: 2 }, "other.txt", b""),
        reply_part(target.clone(), "../escape", b""),
        reply_part(target.clone(), "spoof.png", b"bad"),
    ] {
        assert!(
            send(reply.clone(), vec![parts[0].clone(), bad])
                .await
                .is_err()
        );
    }
    let dir = crate::session::tool_result_dir(session).unwrap();
    assert!(dir.read_dir().unwrap().next().is_none());
    assert!(!waiter.is_finished());
    send(reply.clone(), parts.clone()).await.unwrap();
    assert_eq!(
        send(reply, parts).await,
        Err(AskAnswerRejection::NotPending)
    );
    let response = waiter.await.unwrap().unwrap();
    let answer = &response.answers.as_ref().unwrap()[0];
    assert_eq!(answer.comment_images["B"].len(), 1);
    assert!(answer.other_images.is_empty());
    assert!(
        answer.comments["B"].starts_with("look session-file://")
            && answer.comments["B"].ends_with("here")
    );
    let other = answer.other.as_ref().unwrap();
    assert!(other.find("two.txt").unwrap() < other.find("one.txt").unwrap());
    let record = crate::protocol::AskRecord::new(questions, response.clone());
    assert!(
        !serde_json::to_string(&record)
            .unwrap()
            .contains(&answer.comment_images["B"][0].1)
    );
    let uri = other.split_whitespace().next().unwrap();
    let reader = ReadTool::new();
    let read = |scope: &str, uri: &str| {
        reader.execute(
            json!({"file_path":uri}),
            ToolContext {
                session_id: scope.into(),
                message_id: "user".into(),
                tool_call_id: "read".into(),
                working_dir: Some(home._temp.path().into()),
                stdin_request_tx: None,
                graceful_shutdown_signal: None,
                execution_mode: ToolExecutionMode::Direct,
            },
        )
    };
    assert!(read("other-scope", uri).await.is_err());
    assert!(
        read(session, uri)
            .await
            .unwrap()
            .output
            .contains("Second note")
    );
    let image = answer.comments["B"].split_whitespace().nth(1).unwrap();
    assert_eq!(
        read(session, image).await.unwrap().images[0].data,
        answer.comment_images["B"][0].1
    );
    assert!(crate::attachment::reply::resolve(session, "../escape").is_err());
    #[cfg(unix)]
    {
        let token = uri.strip_prefix("session-file://").unwrap();
        let path = crate::attachment::reply::resolve(session, token).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(home._temp.path(), &path).unwrap();
        assert!(read(session, uri).await.is_err());
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn reply_attachments_survive_deferred_and_client_opened_forms_without_inline_data() {
    use crate::protocol::{AskRecord, ReplyTarget};
    let _guard = crate::storage::lock_test_env();
    let _home = StopHome::new();
    let session = "reply-forms";
    let (tx, _legacy) = mpsc::unbounded_channel();
    let (event_tx, mut desktop) = mpsc::unbounded_channel();
    let owner = attach_connection(session, tx, false, "Desktop".into(), Some(event_tx));
    let form = jcode_applet_types::compile_express(
        r#"root = Form([{"type":"input","bind":"note","field":{"label":"Notes"}}])"#,
    )
    .unwrap();
    let opener = AskOpener {
        client: "Desktop".into(),
        key: "report".into(),
    };
    let opened = open_client(
        session,
        opener.clone(),
        vec![],
        Some(Box::new(form.clone())),
    )
    .await
    .unwrap();
    assert!(matches!(
        desktop.try_recv(),
        Ok(ServerEvent::AskUserRequest { .. })
    ));
    let reply: AskResponse =
        serde_json::from_value(serde_json::json!({"fields":{"note":"Review [#file 1]"}})).unwrap();
    let file = |bind: &str| {
        vec![reply_part(
            ReplyTarget::Field { bind: bind.into() },
            "issue.txt",
            b"abc",
        )]
    };
    assert!(
        owner
            .answer_with_attachments(&opened.request_id, reply.clone(), file("hidden"))
            .await
            .is_err()
    );
    owner
        .answer_with_attachments(&opened.request_id, reply.clone(), file("note"))
        .await
        .unwrap();
    let answer = opened.answer.unwrap().await.unwrap().unwrap();
    let record =
        AskRecord::opened_by_client(answer.questions, answer.response, opener.clone(), answer.by);
    assert!(record.model_text().contains("Review session-file://"));
    assert!(!record.model_text().contains("YWJj"));

    let next = open_client(session, opener, vec![], Some(Box::new(form)))
        .await
        .unwrap();
    assert_ne!(next.request_id, opened.request_id);
    assert_eq!(next.revision, opened.revision);
    assert_eq!(
        owner
            .answer_with_attachments(&opened.request_id, reply, file("note"))
            .await,
        Err(AskAnswerRejection::NotPending)
    );
    assert_eq!(list_client(session)[0].request_id, next.request_id);
    withdraw_client(session, &next.request_id, "Done".into()).unwrap();

    let id = open(request(session, "deferred-files"), None)
        .await
        .unwrap();
    let part = reply_part(
        ReplyTarget::Comment {
            question: 1,
            option: "B".into(),
        },
        "note.png",
        &reply_png(),
    );
    owner
        .answer_with_attachments(&id, serde_json::from_str(&pick("B")).unwrap(), vec![part])
        .await
        .unwrap();
    let answer = wait(session, "wait-reply", id).await.unwrap();
    let selected = &answer.response.answers.as_ref().unwrap()[0];
    assert!(selected.comment_images.is_empty());
    assert!(selected.comments["B"].starts_with("session-file://"));
    assert!(
        AskRecord::new(answer.questions, answer.response)
            .model_text()
            .contains("note.png")
    );
}
