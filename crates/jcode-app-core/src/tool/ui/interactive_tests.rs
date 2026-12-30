use super::*;
use crate::protocol::{ApprovalChoice, AskAnswer};
use tokio::sync::mpsc;

type Waiter = tokio::task::JoinHandle<Result<AskResponse, AskFailure>>;

fn question(text: &str) -> AskQuestion {
    AskQuestion {
        question: text.into(),
        header: None,
        options: vec![
            crate::protocol::AskOption {
                label: "A (Recommended)".into(),
                description: None,
            },
            crate::protocol::AskOption {
                label: "B".into(),
                description: None,
            },
        ],
        multi_select: false,
        allow_other: false,
        approval: None,
    }
}

fn request(session: &str, call: &str) -> AskRequest {
    AskRequest {
        requester: session.into(),
        call: call.into(),
        questions: vec![question("Which?")],
        kind: AskKind::Question,
        chain: Some(Vec::new()),
        direct: None,
        attach_wait: None,
        parks_turn: false,
    }
}

fn spawn_ask(request: AskRequest) -> Waiter {
    tokio::spawn(ask(request))
}

fn chained(session: &str, call: &str, chain: &[&str]) -> AskRequest {
    AskRequest {
        chain: Some(chain.iter().map(|s| s.to_string()).collect()),
        ..request(session, call)
    }
}

fn client(
    session: &str,
    owner_ui: bool,
) -> (Attachment, mpsc::UnboundedReceiver<StdinInputRequest>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (attach_client(session, tx, owner_ui), rx)
}

async fn next(rx: &mut mpsc::UnboundedReceiver<StdinInputRequest>) -> StdinInputRequest {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("the client was not shown the ask")
        .expect("client channel closed")
}

async fn quiet(rx: &mut mpsc::UnboundedReceiver<StdinInputRequest>) {
    tokio::task::yield_now().await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        rx.try_recv().is_err(),
        "the client must not be shown the ask"
    );
}

fn pick(label: &str) -> String {
    serde_json::to_string(&AskResponse {
        fields: None,
        revision: None,
        answers: Some(vec![AskAnswer {
            selected: vec![label.into()],
            ..AskAnswer::default()
        }]),
    })
    .unwrap()
}

fn ids_with_prefix(prefix: &str) -> Vec<String> {
    let mut ids: Vec<String> = state()
        .pending
        .keys()
        .filter(|id| id.starts_with(prefix))
        .cloned()
        .collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn a_typed_message_answers_the_oldest_question_once() {
    let (_client, mut rx) = client("typed-answer-session", false);
    let waiter = spawn_ask(request("typed-answer-session", "typed-1"));
    next(&mut rx).await;
    assert!(answer_with_text(
        "typed-answer-session",
        "my decision",
        vec![("image/png".into(), "abc".into())]
    ));
    assert!(!answer_with_text("typed-answer-session", "second", vec![]));
    let answer = waiter.await.unwrap().unwrap().answers.unwrap();
    assert_eq!(answer[0].other.as_deref(), Some("my decision"));
    assert_eq!(answer[0].other_images, [("image/png".into(), "abc".into())]);
}

#[tokio::test]
async fn normal_composer_messages_do_not_answer_any_approval_kind() {
    let session = "approval-with-normal-message";
    let (attachment, mut rx) = client(session, true);
    for (index, kind) in [
        AskKind::McpApproval,
        AskKind::WorkerMcpApproval,
        AskKind::ComputerUse,
        AskKind::ColdWake,
        AskKind::PremiumSpawn,
    ]
    .into_iter()
    .enumerate()
    {
        let call = format!("approval-chat-{index}");
        let waiter = spawn_ask(AskRequest {
            kind,
            ..request(session, &call)
        });
        let pending = next(&mut rx).await;
        assert!(!answer_with_text(session, "Allow once", vec![]));
        assert_eq!(
            attachment.pending_ask_ids(),
            std::slice::from_ref(&pending.request_id)
        );
        pending.response_tx.send(pick("B")).unwrap();
        assert_eq!(
            waiter.await.unwrap().unwrap().answers.unwrap()[0].selected,
            ["B"]
        );
    }
}

#[tokio::test]
async fn every_attached_client_sees_the_ask_and_the_first_answer_wins() {
    let (_first, mut first_rx) = client("fanout-session", false);
    let (_second, mut second_rx) = client("fanout-session", false);
    let waiter = spawn_ask(request("fanout-session", "fanout-1"));
    let first = next(&mut first_rx).await;
    let mut second = next(&mut second_rx).await;
    first.response_tx.send(pick("B")).unwrap();
    let answer = waiter.await.unwrap().unwrap().answers.unwrap();
    assert_eq!(answer[0].selected, ["B"]);
    tokio::time::timeout(Duration::from_secs(1), second.response_tx.closed())
        .await
        .expect("the peer's card must close");
    assert!(second.response_tx.send(pick("A (Recommended)")).is_err());
}

/// A client that names itself and listens for closures, as a connection does.
fn announcing_client(
    session: &str,
    who: &str,
) -> (
    Attachment,
    mpsc::UnboundedReceiver<StdinInputRequest>,
    mpsc::UnboundedReceiver<AskClosedNotice>,
) {
    let (attachment, rx) = client(session, false);
    let (notices, notices_rx) = mpsc::unbounded_channel();
    attachment.announce_closures(who.into(), notices);
    (attachment, rx, notices_rx)
}

async fn closure(rx: &mut mpsc::UnboundedReceiver<AskClosedNotice>) -> AskClosedNotice {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("the client was not told the ask closed")
        .expect("notice channel closed")
}

#[tokio::test]
async fn an_answer_on_one_client_closes_the_card_on_every_other_and_names_who() {
    let session = "closure-answer-session";
    let (_mac, mut mac_rx, mut mac_notices) =
        announcing_client(session, "Jcode Desktop on the host machine");
    let (_laptop, mut laptop_rx, mut laptop_notices) =
        announcing_client(session, "Jcode Desktop on a remote machine");
    let waiter = spawn_ask(request(session, "closure-1"));
    next(&mut mac_rx).await;
    let laptop = next(&mut laptop_rx).await;
    laptop.response_tx.send(pick("B")).unwrap();
    assert!(waiter.await.unwrap().is_ok());

    let notice = closure(&mut mac_notices).await;
    assert_eq!(notice.request_id, "ask-closure-1");
    assert_eq!(
        notice.closure,
        AskClosure::Answered {
            by: "Jcode Desktop on a remote machine".into()
        }
    );
    assert_eq!(
        notice.closure.notice(AskKind::Question),
        "This question was answered from Jcode Desktop on a remote machine."
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        laptop_notices.try_recv().is_err(),
        "the client that answered is not told about its own answer"
    );
}

#[tokio::test]
async fn a_card_replayed_on_a_late_client_is_closed_there_too() {
    let session = "closure-replay-session";
    let (_first, mut first_rx, _first_notices) = announcing_client(session, "the terminal");
    let waiter = spawn_ask(request(session, "closure-late"));
    let first = next(&mut first_rx).await;
    let (_late, mut late_rx, mut late_notices) = announcing_client(session, "late");
    next(&mut late_rx).await;
    first.response_tx.send(pick("B")).unwrap();
    assert!(waiter.await.unwrap().is_ok());
    assert_eq!(
        closure(&mut late_notices).await.closure,
        AskClosure::Answered {
            by: "the terminal".into()
        }
    );
}

#[tokio::test]
async fn a_stopped_turn_tells_every_client_its_question_is_gone() {
    let session = "closure-withdraw-session";
    let (_one, mut one_rx, mut one_notices) = announcing_client(session, "one");
    let (_two, mut two_rx, mut two_notices) = announcing_client(session, "two");
    let waiter = spawn_ask(request(session, "closure-stop"));
    next(&mut one_rx).await;
    next(&mut two_rx).await;
    waiter.abort();
    for notices in [&mut one_notices, &mut two_notices] {
        let notice = closure(notices).await;
        assert_eq!(notice.request_id, "ask-closure-stop");
        assert_eq!(
            notice.closure,
            AskClosure::Withdrawn {
                reason: "The turn that asked this question stopped before anyone answered.".into(),
            }
        );
    }
}

#[tokio::test]
async fn a_stopped_ask_names_the_withdrawn_approval_and_what_stopped() {
    for (session, stop_session, expected) in [
        (
            "withdraw-approval-turn",
            false,
            "This approval was withdrawn because the turn stopped before anyone answered.",
        ),
        (
            "withdraw-approval-session",
            true,
            "This approval was withdrawn because the session stopped before anyone answered.",
        ),
    ] {
        let (_client, mut asks, mut notices) = announcing_client(session, "the terminal");
        let waiter = spawn_ask(AskRequest {
            kind: AskKind::McpApproval,
            ..request(session, session)
        });
        next(&mut asks).await;
        if stop_session {
            withdraw(session);
        } else {
            waiter.abort();
        }
        assert_eq!(
            closure(&mut notices).await.closure,
            AskClosure::Withdrawn {
                reason: expected.into()
            },
        );
        let _ = waiter.await;
    }
}

#[tokio::test]
async fn a_typed_answer_closes_every_card() {
    let session = "closure-typed-session";
    let (_one, mut one_rx, mut one_notices) = announcing_client(session, "one");
    let waiter = spawn_ask(request(session, "closure-typed"));
    next(&mut one_rx).await;
    assert!(answer_with_text(session, "typed", vec![]));
    assert!(waiter.await.unwrap().is_ok());
    assert_eq!(
        closure(&mut one_notices).await.closure,
        AskClosure::Answered {
            by: "a message typed in the chat".into()
        }
    );
}

#[test]
fn clients_are_named_by_where_they_run() {
    assert_eq!(
        client_label(Some("jcode-desktop-paired/1.2.0")),
        "Jcode Desktop on a remote machine"
    );
    assert_eq!(
        client_label(Some("jcode-desktop-remote/1.2.0")),
        "Jcode Desktop on a remote machine"
    );
    assert_eq!(
        client_label(Some("jcode-desktop-panel/1.2.0")),
        "Jcode Desktop on the host machine"
    );
    assert_eq!(client_label(Some("jcode-tui")), "the terminal");
    assert_eq!(client_label(None), "another client");
}

#[tokio::test]
async fn live_ask_approval_keeps_authority_and_withdraws_on_every_connection() {
    let session = "live-approval-owner";
    let (legacy_tx, _legacy_rx) = mpsc::unbounded_channel();
    let (event_tx, mut events) = mpsc::unbounded_channel();
    let first = attach_connection(session, legacy_tx, false, "Desktop".into(), Some(event_tx));
    let mut prompt = question("Run this command?");
    let approval = crate::protocol::ToolApproval {
        server: "fixture".into(),
        tool: "write".into(),
        arguments: serde_json::json!({"path":"test.txt"}),
        worker: None,
        choices: vec![
            crate::protocol::ApprovalChoice::Deny,
            crate::protocol::ApprovalChoice::AllowOnce,
        ],
    };
    prompt.approval = Some(approval.clone());
    let waiter = spawn_ask(AskRequest {
        kind: AskKind::McpApproval,
        questions: vec![prompt],
        ..request(session, "live-approval")
    });
    let ServerEvent::AskUserRequest {
        request_id,
        revision: Some(0),
        ..
    } = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("initial revision")
    };
    assert!(update("other-session", &request_id, None, Some(None)).is_err());
    assert!(withdraw_ask("other-session", &request_id, "Wrong owner".into()).is_err());
    assert!(
        update(
            session,
            &request_id,
            Some(vec![question("Different call?")]),
            None
        )
        .is_err()
    );
    let required = jcode_applet_types::compile_express(
        r#"root = Form([{"type":"input","bind":"reason","field":{"label":"Reason","required":true}}])"#,
    ).unwrap();
    assert!(update(session, &request_id, None, Some(Some(Box::new(required)))).is_err());
    let body = jcode_applet_types::compile_express(
        r#"root = Form([{"type":"markdown","text":"Additional context"},{"type":"toggle","bind":"grant","field":{"label":"Flag"}}])"#,
    ).unwrap();
    assert_eq!(
        update(
            session,
            &request_id,
            None,
            Some(Some(Box::new(body.clone())))
        )
        .unwrap(),
        1
    );
    assert!(
        matches!(events.try_recv(), Ok(ServerEvent::AskUserRequest { revision: Some(1), questions, body: Some(view), .. }) if questions[0].approval.as_ref() == Some(&approval) && *view == body)
    );

    let (legacy_tx, _late_legacy_rx) = mpsc::unbounded_channel();
    let (event_tx, mut late_events) = mpsc::unbounded_channel();
    let late = attach_connection(session, legacy_tx, false, "Paired".into(), Some(event_tx));
    assert!(
        matches!(late_events.try_recv(), Ok(ServerEvent::AskUserRequest { revision: Some(1), body: Some(view), .. }) if *view == body)
    );
    assert_eq!(
        first.answer(&request_id, AskResponse::default()),
        Err(AskAnswerRejection::RevisionChanged)
    );
    assert!(matches!(
        late.answer(
            &request_id,
            AskResponse {
                revision: Some(1),
                fields: Some([("grant".into(), serde_json::json!(true))].into()),
                ..Default::default()
            }
        ),
        Err(AskAnswerRejection::FieldInvalid { .. })
    ));
    let reason = "The write is no longer needed.";
    withdraw_ask(session, &request_id, reason.into()).unwrap();
    for queue in [&mut events, &mut late_events] {
        assert!(
            matches!(queue.try_recv(), Ok(ServerEvent::AskClosed { closure: AskClosure::Withdrawn { reason: text }, .. }) if text == reason)
        );
    }
    assert_eq!(
        late.answer(
            &request_id,
            AskResponse {
                revision: Some(1),
                ..AskResponse::default()
            }
        ),
        Err(AskAnswerRejection::NotPending)
    );
    assert!(
        matches!(waiter.await.unwrap(), Err(AskFailure::WithdrawnWithReason(text)) if text == reason)
    );
}

#[tokio::test]
async fn approval_context_wait_returns_committed_fields_to_its_owner() {
    let session = "approval-context-owner";
    let (legacy_tx, _legacy_rx) = mpsc::unbounded_channel();
    let (event_tx, mut events) = mpsc::unbounded_channel();
    let client = attach_connection(session, legacy_tx, false, "Desktop".into(), Some(event_tx));
    let approval = spawn_ask(AskRequest {
        kind: AskKind::McpApproval,
        ..request(session, "observe-context")
    });
    let ServerEvent::AskUserRequest { request_id, .. } =
        tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap()
    else {
        panic!("initial approval")
    };
    let form = jcode_applet_types::compile_express(
        r#"root = Form([{"type":"input","bind":"note","field":{"label":"Optional note"}}])"#,
    )
    .unwrap();
    assert_eq!(
        update(session, &request_id, None, Some(Some(Box::new(form)))).unwrap(),
        1
    );
    assert!(matches!(
        wait("other-session", "wait", request_id.clone()).await,
        Err(AskFailure::Invalid(_))
    ));
    let response: AskResponse = serde_json::from_value(serde_json::json!({
        "revision":1, "answers":[{"selected":["Deny"]}], "fields":{"note":"Needs a smaller scope"}
    }))
    .unwrap();
    client.answer(&request_id, response.clone()).unwrap();
    assert_eq!(approval.await.unwrap().unwrap(), response);
    let result = wait(session, "wait", request_id).await.unwrap();
    assert_eq!(result.response, response);
}

#[tokio::test]
async fn checkpointed_wait_receives_the_original_answer_once() {
    for answer_before_checkpoint in [true, false] {
        let session = format!("checkpointed-wait-{answer_before_checkpoint}");
        let call = "waiting-tool-call";
        let (owner, mut cards) = client(&session, true);
        let id = open(request(&session, "open-tool-call"), None)
            .await
            .unwrap();
        next(&mut cards).await;
        let mut old_waiter = Box::pin(wait(&session, call, id.clone()));
        assert!(futures::poll!(old_waiter.as_mut()).is_pending());
        let reply: AskResponse = serde_json::from_str(&pick("B")).unwrap();

        if answer_before_checkpoint {
            owner.answer(&id, reply.clone()).unwrap();
        }
        checkpoint_cards(&[(session.clone(), call.into())], true).unwrap();
        drop(old_waiter);
        if !answer_before_checkpoint {
            owner.answer(&id, reply.clone()).unwrap();
        }
        assert_eq!(
            owner.answer(&id, reply.clone()),
            Err(AskAnswerRejection::NotPending)
        );
        assert!(matches!(
            wait(&session, "different-call", id.clone()).await,
            Err(AskFailure::Invalid(_))
        ));
        assert_eq!(
            wait(&session, call, id.clone()).await.unwrap().response,
            reply
        );
        assert!(matches!(
            wait(&session, call, id).await,
            Err(AskFailure::Invalid(_))
        ));
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_saved_grant_does_not_create_a_checkpointed_owner_wait() {
    let _env = crate::storage::lock_test_env();
    let _home = StopHome::new();
    let session = crate::id::new_id("session");
    let call = "granted-mcp-call";
    let approval = jcode_tool_core::McpApprovalRequest {
        server: "saved-grant-fixture".into(),
        tool: "write_receipt".into(),
        arguments: serde_json::json!({}),
        project_dir: None,
        every_time: false,
        server_fingerprint: "fixture".into(),
    };
    let ctx = crate::tool::ToolContext {
        session_id: session.clone(),
        message_id: "assistant".into(),
        tool_call_id: call.into(),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: crate::tool::ToolExecutionMode::AgentTurn,
    };
    let scope = ask::Scope::from(&approval);
    scope
        .save(&session, ApprovalChoice::AllowForSession)
        .unwrap();
    let prepare = || {
        prepare_mcp_ask(
            AskRequest {
                kind: AskKind::McpApproval,
                parks_turn: true,
                ..request(&session, "approval-card")
            },
            approval_note_body(),
            &ctx,
            &approval,
        )
    };
    let waiting = MCP_CHECKPOINTABLE.scope((), prepare()).await.unwrap();
    checkpoint_cards(&[(session.clone(), call.into())], true).unwrap();
    drop(waiting);

    let prepared = MCP_CHECKPOINTABLE.scope((), prepare()).await.unwrap();
    let answer = tokio::time::timeout(Duration::from_secs(3), prepared)
        .await
        .expect("a saved grant must resolve without waiting for a client")
        .unwrap();
    assert_eq!(mcp_decision(&answer.response), ApprovalChoice::AllowOnce);
    assert!(pending_for(&session).is_empty());
    withdraw(&session);
}

#[tokio::test]
async fn a_late_client_gets_an_approval_with_its_typed_payload() {
    let session = "approval-replay-session";
    let (_first, mut first_rx) = client(session, false);
    let approval = crate::protocol::ToolApproval {
        server: "example-mcp".into(),
        tool: "slack_post".into(),
        arguments: serde_json::json!({"text": "## Line one\nline two", "dryRun": true}),
        worker: None,
        choices: vec![
            crate::protocol::ApprovalChoice::Deny,
            crate::protocol::ApprovalChoice::AllowOnce,
        ],
    };
    let mut asked = question("Allow?");
    asked.approval = Some(approval.clone());
    let waiter = spawn_ask(AskRequest {
        questions: vec![asked],
        kind: AskKind::McpApproval,
        ..request(session, "approval-late")
    });
    next(&mut first_rx).await;
    let (_late, mut late_rx) = client(session, false);
    let shown = next(&mut late_rx).await;
    let replayed: Vec<AskQuestion> =
        serde_json::from_value(shown.ask_questions.clone().unwrap()).unwrap();
    assert_eq!(replayed[0].approval.as_ref(), Some(&approval));
    shown.response_tx.send(pick("B")).unwrap();
    assert!(waiter.await.unwrap().is_ok());
}

#[tokio::test]
async fn a_reattached_client_gets_every_pending_ask_in_the_order_they_were_asked() {
    let session = "replay-order-session";
    let (first, mut first_rx) = client(session, false);
    let calls: Vec<String> = (0..12).map(|i| format!("replay-{i}")).collect();
    let mut waiting = Vec::new();
    for call in &calls {
        waiting.push(spawn_ask(request(session, call)));
        next(&mut first_rx).await;
    }
    drop(first_rx);
    drop(first);

    let (_second, mut second_rx) = client(session, false);
    let mut replayed = Vec::new();
    while let Ok(shown) = second_rx.try_recv() {
        replayed.push(shown);
    }
    assert_eq!(
        replayed
            .iter()
            .map(|r| r.prompt.as_str())
            .collect::<Vec<_>>(),
        calls.iter().map(String::as_str).collect::<Vec<_>>(),
        "a client shows one question at a time, so replay keeps the order they were asked"
    );
    replayed.pop().unwrap().response_tx.send(pick("B")).unwrap();
    assert!(waiting.pop().unwrap().await.unwrap().is_ok());
}

#[tokio::test]
async fn one_entry_per_ask_id_and_answering_or_cancelling_removes_it() {
    let session = "single-entry-session";
    let (_client, mut rx) = client(session, false);

    let first = spawn_ask(request(session, "single-1"));
    next(&mut rx).await;
    assert_eq!(ids_with_prefix("ask-single-"), ["ask-single-1"]);
    let again = spawn_ask(request(session, "single-1"));
    let shown = next(&mut rx).await;
    assert!(matches!(first.await.unwrap(), Err(AskFailure::Withdrawn)));
    assert_eq!(ids_with_prefix("ask-single-"), ["ask-single-1"]);
    shown.response_tx.send(pick("B")).unwrap();
    assert!(again.await.unwrap().is_ok());
    assert!(ids_with_prefix("ask-single-").is_empty());

    let cancelled = spawn_ask(request(session, "single-2"));
    next(&mut rx).await;
    assert_eq!(ids_with_prefix("ask-single-"), ["ask-single-2"]);
    cancelled.abort();
    let _ = cancelled.await;
    assert!(ids_with_prefix("ask-single-").is_empty());
}

#[tokio::test]
async fn an_ask_nobody_can_answer_is_withdrawn_with_its_session() {
    let waiter = spawn_ask(request("withdrawn-session", "withdrawn-1"));
    tokio::task::yield_now().await;
    assert_eq!(ids_with_prefix("ask-withdrawn-"), ["ask-withdrawn-1"]);
    withdraw("withdrawn-session");
    assert!(matches!(waiter.await.unwrap(), Err(AskFailure::Withdrawn)));
    assert!(ids_with_prefix("ask-withdrawn-").is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_ask_with_no_client_stays_pending_however_long_and_shows_when_one_attaches() {
    let session = "no-client-session";
    let waiter = spawn_ask(request(session, "no-client-1"));
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(7 * 24 * 3600)).await;
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished(), "nothing may answer for the user");
    assert_eq!(ids_with_prefix("ask-no-client-"), ["ask-no-client-1"]);

    let (_client, mut rx) = client(session, false);
    let shown = next(&mut rx).await;
    assert_eq!(shown.request_id, "ask-no-client-1");
    shown.response_tx.send(pick("B")).unwrap();
    let answer = waiter.await.unwrap().unwrap().answers.unwrap();
    assert_eq!(answer[0].selected, ["B"]);
}

#[tokio::test]
async fn a_workers_open_ask_reaches_its_owner_even_with_a_worker_tab_attached() {
    let worker = "attached-ask-worker";
    let owner = "attached-ask-owner";
    let (worker_tab, mut worker_rx) = client(worker, true);
    let (owner_tab, mut owner_rx) = attach_desktop(owner);
    let id = ask::open(chained(worker, "attached-worker-open", &[owner]), None)
        .await
        .unwrap();

    assert_eq!(next(&mut owner_rx).await.request_id, id);
    assert!(worker_rx.try_recv().is_err());
    assert_eq!(owner_tab.pending_ask_ids(), std::slice::from_ref(&id));
    assert_eq!(
        ask::pending_for(owner),
        [(id.clone(), AskKind::Question, 0, worker.into())]
    );
    assert!(ask::pending_for("unrelated-ask-session").is_empty());
    assert!(matches!(
        worker_tab.answer(&id, serde_json::from_str(&pick("B")).unwrap()),
        Err(AskAnswerRejection::NotPending)
    ));
    let wait = tokio::spawn(ask::wait(worker, "attached-worker-wait", id.clone()));
    owner_tab
        .answer(&id, serde_json::from_str(&pick("B")).unwrap())
        .unwrap();
    assert!(ask::pending_for(owner).is_empty());

    let answer = wait.await.unwrap().unwrap();
    assert_eq!(answer.response.answers.unwrap()[0].selected, ["B"]);
}

fn worker_hook_approval(worker: &str, owner: &str, call: &str) -> AskRequest {
    let mut request = chained(worker, call, &[owner]);
    request.kind = AskKind::HookApproval;
    let choices = vec![ApprovalChoice::Deny, ApprovalChoice::AllowOnce];
    request.questions[0].options = choices
        .iter()
        .map(|choice| crate::protocol::AskOption {
            label: choice.label().into(),
            description: None,
        })
        .collect();
    request.questions[0].approval = Some(crate::protocol::ToolApproval {
        server: "pre_tool hook".into(),
        tool: "bash".into(),
        arguments: serde_json::json!({"command": "printf 'guarded'\n# second line"}),
        worker: Some(worker.into()),
        choices,
    });
    request
}

#[tokio::test]
async fn worker_hook_approval_is_listed_until_the_owner_answers() {
    let worker = "hook-list-worker";
    let owner = "hook-list-owner";
    let (owner_tab, mut cards) = client(owner, true);
    let (non_owner, _cards) = client(owner, false);
    let waiter = spawn_ask(worker_hook_approval(worker, owner, "hook-list"));
    let id = next(&mut cards).await.request_id;
    assert_eq!(
        ask::pending_for(owner),
        [(id.clone(), AskKind::HookApproval, 0, worker.into())]
    );
    assert!(ask::pending_for("hook-list-unrelated").is_empty());
    let status = owner_wait_status(worker, owner).unwrap();
    assert!(
        status
            .detail
            .contains("printf 'guarded' # second line since ")
    );
    assert!(!status.detail.contains('\n'));
    assert!(owner_wait_status(worker, "hook-list-unrelated").is_none());
    assert!(!answer_with_text(owner, "Allow once", vec![]));
    let reply: AskResponse = serde_json::from_str(&pick("Allow once")).unwrap();
    assert!(matches!(
        non_owner.answer(&id, reply.clone()),
        Err(AskAnswerRejection::NotPending)
    ));
    assert!(
        ask::wait(owner, "hook-list-not-authorized", id.clone())
            .await
            .is_err()
    );
    owner_tab.answer(&id, reply).unwrap();
    assert!(waiter.await.unwrap().is_ok());
    assert!(ask::pending_for(owner).is_empty());
    assert!(owner_wait_status(worker, owner).is_none());
}

#[tokio::test(start_paused = true)]
async fn worker_hook_approval_notifies_once_only_after_waiting() {
    use crate::bus::{Bus, BusEvent};
    let worker = "hook-notice-worker";
    let owner = "hook-notice-owner";
    let (_owner_tab, mut cards) = client(owner, true);
    let mut bus = Bus::global().subscribe();
    let quick = spawn_ask(worker_hook_approval(worker, owner, "hook-notice-quick"));
    let card = next(&mut cards).await;
    tokio::time::advance(Duration::from_secs(2)).await;
    card.response_tx.send(pick("Allow once")).unwrap();
    assert!(quick.await.unwrap().is_ok());

    let slow = spawn_ask(worker_hook_approval(worker, owner, "hook-notice-slow"));
    let card = next(&mut cards).await;
    tokio::time::advance(Duration::from_secs(15)).await;
    while let Ok(event) = bus.try_recv() {
        assert!(
            !matches!(event, BusEvent::SwarmOwnerAskOpened { session_id, .. } if session_id == owner)
        );
    }
    tokio::time::advance(Duration::from_secs(16)).await;
    let notice = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let BusEvent::SwarmOwnerAskOpened {
                session_id,
                worker_session_id,
                request_id,
            } = bus.recv().await.unwrap()
                && session_id == owner
            {
                break (worker_session_id, request_id);
            }
        }
    })
    .await
    .expect("the coordinator must be alerted about the long-running approval");
    assert_eq!(notice, (worker.into(), card.request_id.clone()));
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::task::yield_now().await;
    while let Ok(event) = bus.try_recv() {
        assert!(
            !matches!(event, BusEvent::SwarmOwnerAskOpened { session_id, .. } if session_id == owner)
        );
    }
    card.response_tx.send(pick("Deny")).unwrap();
    assert!(slow.await.unwrap().is_ok());
}

#[tokio::test]
async fn worker_questions_and_mcp_calls_share_the_blocking_wait_lifecycle() {
    let worker = "ask-mcp-wait-worker";
    let owner = "ask-mcp-wait-owner";
    let (_owner, mut cards) = client(owner, true);
    let request = chained(worker, "ask-mcp-wait-question", &[owner]);
    let id = ask::open(request, None).await.unwrap();
    let card = next(&mut cards).await;
    assert!(owner_wait_status(worker, owner).is_none());
    let waiter = tokio::spawn(ask::wait(worker, "ask-mcp-wait", id));
    tokio::task::yield_now().await;
    let status = owner_wait_status(worker, owner).unwrap();
    assert!(status.detail.contains("owner answer on Which?"));
    card.response_tx.send(pick("B")).unwrap();
    assert!(waiter.await.unwrap().is_ok());
    assert!(owner_wait_status(worker, owner).is_none());

    let mut request = worker_hook_approval(worker, owner, "ask-mcp-wait-approval");
    request.kind = AskKind::WorkerMcpApproval;
    let tool = request.questions[0].approval.as_mut().unwrap();
    tool.server = "fixture".into();
    tool.tool = "write-item".into();
    let waiter = spawn_ask(request);
    let mut card = next(&mut cards).await;
    let status = owner_wait_status(worker, owner).unwrap();
    assert!(
        status
            .detail
            .contains("owner approval on fixture/write-item")
    );
    withdraw(worker);
    card.response_tx.closed().await;
    assert!(matches!(waiter.await.unwrap(), Err(AskFailure::Withdrawn)));
    assert!(owner_wait_status(worker, owner).is_none());
}

#[tokio::test]
async fn a_deep_workers_ask_is_shown_on_the_root_not_its_spawner() {
    let chain = ["near-spawner", "near-root"];
    let (_spawner, mut spawner_rx) = client("near-spawner", false);
    let (_root, mut root_rx) = client("near-root", false);
    let (_stranger, mut stranger_rx) = client("near-stranger", false);

    let waiter = spawn_ask(chained("near-worker", "near-1", &chain));
    let shown = next(&mut root_rx).await;
    assert!(
        serde_json::to_string(&shown.ask_questions)
            .unwrap()
            .contains("Worker"),
        "a card shown away from its asker says who asked"
    );
    quiet(&mut spawner_rx).await;
    quiet(&mut stranger_rx).await;
    shown.response_tx.send(pick("B")).unwrap();
    assert!(waiter.await.unwrap().is_ok());
}

#[tokio::test]
async fn with_no_nearer_client_the_root_client_is_shown_the_ask() {
    let chain = ["root-spawner", "root-root"];
    let (_root, mut root_rx) = client("root-root", false);
    let waiter = spawn_ask(chained("root-worker", "root-1", &chain));
    let shown = next(&mut root_rx).await;
    assert_eq!(shown.prompt, "root-1");
    shown.response_tx.send(pick("A (Recommended)")).unwrap();
    assert!(waiter.await.unwrap().is_ok());
}

#[tokio::test]
async fn a_client_attaching_up_the_chain_is_shown_what_was_waiting_and_the_rest_is_not() {
    let chain = ["late-spawner", "late-root"];
    let waiter = spawn_ask(chained("late-worker", "late-1", &chain));
    let (_stranger, mut stranger_rx) = client("late-stranger", false);
    quiet(&mut stranger_rx).await;
    let (_root, mut root_rx) = client("late-root", false);
    let shown = next(&mut root_rx).await;
    // A nearer client attaching afterwards does not steal a card already shown.
    let (_spawner, mut spawner_rx) = client("late-spawner", false);
    quiet(&mut spawner_rx).await;
    shown.response_tx.send(pick("B")).unwrap();
    assert!(waiter.await.unwrap().is_ok());
}

#[tokio::test]
async fn when_the_clients_showing_an_ask_go_away_it_moves_to_the_next_reachable_client() {
    let chain = ["move-spawner", "move-root"];
    let (spawner, spawner_rx) = client("move-spawner", false);
    let (_root, mut root_rx) = client("move-root", false);
    let waiter = spawn_ask(chained("move-worker", "move-1", &chain));
    drop(spawner_rx);
    drop(spawner);
    let shown = next(&mut root_rx).await;
    shown.response_tx.send(pick("B")).unwrap();
    assert!(waiter.await.unwrap().is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_bounded_wait_bounds_only_the_wait_for_a_client() {
    let refused = AskRequest {
        attach_wait: Some(Duration::from_secs(30)),
        ..request("bounded-none", "bounded-1")
    };
    assert!(matches!(ask(refused).await, Err(AskFailure::NoClient)));
    assert!(ids_with_prefix("ask-bounded-").is_empty());

    let (first_client, mut rx) = client("bounded-some", false);
    let shown_then_slow = spawn_ask(AskRequest {
        attach_wait: Some(Duration::from_secs(30)),
        ..request("bounded-some", "bounded-2")
    });
    let shown = next(&mut rx).await;
    drop(first_client);
    tokio::time::advance(Duration::from_secs(3600)).await;
    tokio::task::yield_now().await;
    assert!(
        !shown_then_slow.is_finished(),
        "a previously shown card waits through the client's absence"
    );
    let (_successor, mut rx) = client("bounded-some", false);
    let shown_again = next(&mut rx).await;
    assert_eq!(shown_again.request_id, shown.request_id);
    shown_again.response_tx.send(pick("B")).unwrap();
    assert!(shown_then_slow.await.unwrap().is_ok());
}

#[tokio::test]
async fn an_owner_approval_is_shown_only_to_the_owner_terminal() {
    let session = "owner-approval-session";
    let (_other, mut other_rx) = client(session, false);
    let owner_request = |call: &str| AskRequest {
        kind: AskKind::PremiumSpawn,
        ..request(session, call)
    };
    let refused = AskRequest {
        attach_wait: Some(Duration::ZERO),
        ..owner_request("owner-1")
    };
    assert!(matches!(ask(refused).await, Err(AskFailure::NoClient)));
    quiet(&mut other_rx).await;

    let (owner, mut owner_rx) = client(session, true);
    let waiter = spawn_ask(owner_request("owner-2"));
    let shown = next(&mut owner_rx).await;
    quiet(&mut other_rx).await;
    assert_eq!(kind_of("ask-owner-2"), Some(AskKind::PremiumSpawn));
    assert_eq!(owner.pending_ask_ids(), ["ask-owner-2"]);
    assert!(
        !answer_with_text(session, "yes", vec![]),
        "a message never approves"
    );
    shown.response_tx.send(pick("B")).unwrap();
    assert!(waiter.await.unwrap().is_ok());
}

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
async fn the_newest_live_client_is_the_one_stdin_requests_go_to() {
    let (first, _first_rx) = mpsc::unbounded_channel();
    let (second, second_rx) = mpsc::unbounded_channel();
    let first_guard = attach("latest-client-session", first.clone());
    let second_guard = attach("latest-client-session", second.clone());
    assert!(
        sender("latest-client-session")
            .unwrap()
            .same_channel(&second)
    );
    assert!(sender("other-session").is_none());
    drop(second_rx);
    assert!(
        sender("latest-client-session")
            .unwrap()
            .same_channel(&first)
    );
    drop(second_guard);
    assert!(
        sender("latest-client-session")
            .unwrap()
            .same_channel(&first)
    );
    drop(first_guard);
    assert!(sender("latest-client-session").is_none());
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

struct StopHome {
    previous: Option<std::ffi::OsString>,
    _temp: tempfile::TempDir,
}

impl StopHome {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let previous = jcode_env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", temp.path());
        Self {
            previous,
            _temp: temp,
        }
    }
}

impl Drop for StopHome {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => crate::env::set_var("JCODE_HOME", value),
            None => crate::env::remove_var("JCODE_HOME"),
        }
    }
}

fn stop_marker(session: &str) {
    drop(crate::turn_activity::global().stop(session).unwrap());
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

#[cfg(target_os = "macos")]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_bound_computer_use_consent_uses_the_remote_approval_route() {
    let _env = crate::storage::lock_test_env();
    let _home = StopHome::new();
    let session = crate::id::new_id("session");
    crate::server::harness_listener::federation::register_bound_session(
        &crate::storage::jcode_dir().unwrap(),
        &session,
    );
    let error = present_ask(AskRequest {
        kind: AskKind::ComputerUse,
        ..request(&session, "computer-consent")
    })
    .await
    .err()
    .expect("a bound computer-use consent must leave the local path");
    assert!(
        matches!(&error, AskFailure::WithdrawnWithReason(reason) if reason.contains("federation approvals are not running")),
        "{error:?}"
    );
    assert!(
        !state()
            .pending
            .values()
            .any(|pending| pending.requester == session),
        "the bound consent must not leave a local pending card"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn an_unreadable_binding_rejects_bound_consent_routing() {
    let _env = crate::storage::lock_test_env();
    let _home = StopHome::new();
    let session = crate::id::new_id("session");
    let dir = crate::storage::jcode_dir().unwrap().join("federation");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("budgets.sqlite3"), b"not a sqlite database").unwrap();
    let error = present_ask(AskRequest {
        kind: AskKind::ComputerUse,
        ..request(&session, "corrupt-consent")
    })
    .await
    .err()
    .expect("an unreadable binding must reject the ask");
    assert!(
        matches!(&error, AskFailure::WithdrawnWithReason(reason) if reason.contains("approval routing unavailable")),
        "{error:?}"
    );
    assert!(
        !state()
            .pending
            .values()
            .any(|pending| pending.requester == session),
        "the rejected consent must not leave a local pending card"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_workers_approval_is_never_shown_on_a_stopped_parent() {
    let _env = crate::storage::lock_test_env();
    let _home = StopHome::new();
    let (parent, worker) = ("stopped-parent-live", "stopped-parent-worker");
    stop_marker(parent);
    let (_owner, mut shown) = client(parent, true);
    let waiter = spawn_ask(AskRequest {
        attach_wait: Some(Duration::from_millis(100)),
        ..chained(worker, "hook-after-stop", &[parent])
    });
    quiet(&mut shown).await;
    assert!(matches!(waiter.await.unwrap(), Err(AskFailure::NoClient)));
    let (_reattached, mut again) = client(parent, true);
    quiet(&mut again).await;
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_stop_moves_open_cards_off_the_stopped_session_and_a_restart_does_not_bring_them_back() {
    let _env = crate::storage::lock_test_env();
    let _home = StopHome::new();
    let (parent, worker) = ("stop-then-restart-parent", "stop-then-restart-worker");
    let (owner, mut shown) = client(parent, true);
    let waiter = spawn_ask(chained(worker, "approve-before-stop", &[parent]));
    next(&mut shown).await;

    stop_marker(parent);
    withdraw(parent);
    drop(owner);
    let (_reconnected, mut after_restart) = client(parent, true);
    quiet(&mut after_restart).await;
    assert!(
        !waiter.is_finished(),
        "the worker's ask stays open, unanswered"
    );

    crate::turn_activity::global().resume(parent).unwrap();
    let (_resumed, mut resumed) = client(parent, true);
    next(&mut resumed).await;
    withdraw(worker);
    assert!(matches!(waiter.await.unwrap(), Err(AskFailure::Withdrawn)));
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn an_open_card_of_a_session_stopped_before_restart_is_not_restored() {
    let _env = crate::storage::lock_test_env();
    let _home = StopHome::new();
    let (stopped, live) = ("restart-open-stopped", "restart-open-live");
    let mut ids = Vec::new();
    for session in [stopped, live] {
        let request = AskRequest {
            call: format!("open-{session}"),
            ..request(session, "unused")
        };
        let (entry, receiver) = ask::register(request, None, true, None, None, None)
            .await
            .unwrap();
        ids.push(entry.request_id.clone());
        std::mem::forget((entry, receiver));
    }
    let reload_id = "restart-open-cards";
    let staged = crate::storage::jcode_dir()
        .unwrap()
        .join("open-card-handoff")
        .join(format!("{reload_id}.json"));
    let copy = staged.with_extension("copy");
    let error = exec_with_open_cards(reload_id, true, || {
        std::fs::copy(&staged, &copy).unwrap();
        std::io::Error::other("exec replaced by the test")
    })
    .unwrap();
    assert_eq!(error.to_string(), "exec replaced by the test");

    withdraw(stopped);
    withdraw(live);
    stop_marker(stopped);
    std::fs::rename(&copy, &staged).unwrap();
    restore_open_cards(reload_id).unwrap();

    let state = state();
    assert!(
        !state.pending.contains_key(&ids[0]),
        "a stopped session's card is not restored"
    );
    assert!(
        state.pending.contains_key(&ids[1]),
        "a live session's card is restored"
    );
    assert!(!staged.exists(), "the handoff is consumed");
}
