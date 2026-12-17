use std::sync::Mutex as SyncMutex;

use jcode_federation_types::{
    Command, Hello, Operation, RefusalKind, Reply, Request,
    approval::{
        ApprovalClass, ApprovalDecision, ApprovalId, ApprovalOperation, OwnerDecision,
        ReportedOutcome, RequestApproval,
    },
};
use tokio::{sync::mpsc, task::JoinHandle};

use super::super::Link;
use super::super::request::{Outbox, Outgoing};
use super::*;

const W_DAEMON: DaemonId = DaemonId::from_bytes([0x11; 32]);
const R_DAEMON: DaemonId = DaemonId::from_bytes([0x22; 32]);

fn seat(byte: u8) -> SeatId {
    SeatId(OpId::from_bytes([byte; 16]))
}

fn question(text: &str) -> crate::protocol::AskQuestion {
    crate::protocol::AskQuestion {
        question: text.into(),
        header: None,
        options: vec![
            crate::protocol::AskOption {
                label: "Approve".into(),
                description: None,
            },
            crate::protocol::AskOption {
                label: "Deny".into(),
                description: None,
            },
        ],
        multi_select: false,
        allow_other: false,
        approval: None,
    }
}

fn answer_text(label: &str) -> String {
    serde_json::to_string(&crate::protocol::AskResponse {
        answers: Some(vec![crate::protocol::AskAnswer {
            selected: vec![label.into()],
            ..Default::default()
        }]),
        fields: None,
        revision: None,
    })
    .unwrap()
}

fn answered(response: serde_json::Value) -> ApprovalDecision {
    ApprovalDecision::Answered { response }
}

type Slot = Arc<SyncMutex<Option<Arc<Approvals>>>>;

struct World {
    temp: tempfile::TempDir,
    owner: String,
    r_home: PathBuf,
    w_home: PathBuf,
    r_slot: Slot,
    w_slot: Slot,
    r_outbox: Outbox,
    w_outbox: Outbox,
    pump: JoinHandle<()>,
}

impl World {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let r_home = temp.path().join("r");
        let w_home = temp.path().join("w");
        std::fs::create_dir_all(&r_home).unwrap();
        std::fs::create_dir_all(&w_home).unwrap();
        let owner = format!(
            "session_f4c_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        Links::link(
            &r_home.join("federation").join("links"),
            Link {
                local: owner.parse().unwrap(),
                address: "seat@w".parse().unwrap(),
                daemon: W_DAEMON,
                remote: "session_seat".parse().unwrap(),
            },
        )
        .unwrap();
        let (w_outbox, mut w_rx) = Outbox::channel();
        let (r_outbox, mut r_rx) = Outbox::channel();
        let r_slot: Slot = Arc::new(SyncMutex::new(None));
        let w_slot: Slot = Arc::new(SyncMutex::new(None));
        let pump_slots = (Arc::clone(&r_slot), Arc::clone(&w_slot));
        let pump = tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(Outgoing { request, reply, .. }) = w_rx.recv() => {
                        let value = match request {
                            Request::Command(command) => pump_slots
                                .0
                                .lock()
                                .unwrap()
                                .clone()
                                .map_or_else(
                                    || Reply::Refused(Refusal::new(RefusalKind::Unavailable, "R is down")),
                                    |r| r.handle_command(W_DAEMON, command),
                                ),
                            Request::Hello(_) => Reply::Hello(Hello::new(0)),
                            other => Reply::Refused(Refusal::new(RefusalKind::Unsupported, format!("{other:?}"))),
                        };
                        let _ = reply.send(Ok(value));
                    }
                    Some(Outgoing { request, reply, .. }) = r_rx.recv() => {
                        let value = match request {
                            Request::Command(command) => pump_slots
                                .1
                                .lock()
                                .unwrap()
                                .clone()
                                .map_or_else(
                                    || Reply::Refused(Refusal::new(RefusalKind::Unavailable, "W is down")),
                                    |w| w.handle_command(R_DAEMON, command),
                                ),
                            Request::Hello(_) => Reply::Hello(Hello::new(0)),
                            other => Reply::Refused(Refusal::new(RefusalKind::Unsupported, format!("{other:?}"))),
                        };
                        let _ = reply.send(Ok(value));
                    }
                    else => break,
                }
            }
        });
        let r = Approvals::start_isolated(&r_home, r_outbox.clone()).unwrap();
        let w = Approvals::start_isolated(&w_home, w_outbox.clone()).unwrap();
        *r_slot.lock().unwrap() = Some(r);
        *w_slot.lock().unwrap() = Some(w);
        Self {
            temp,
            owner,
            r_home,
            w_home,
            r_slot,
            w_slot,
            r_outbox,
            w_outbox,
            pump,
        }
    }

    fn r(&self) -> Arc<Approvals> {
        self.r_slot.lock().unwrap().clone().unwrap()
    }

    fn w(&self) -> Arc<Approvals> {
        self.w_slot.lock().unwrap().clone().unwrap()
    }

    fn add_seat(&self, seat: SeatId) {
        budget::register_seat_for_test(&self.r_home, seat, W_DAEMON).unwrap();
    }

    fn route(&self, seat: SeatId) -> RemoteRoute {
        RemoteRoute {
            peer: R_DAEMON,
            seat,
            attempt: DEFAULT_ATTEMPT,
        }
    }

    fn raise(&self, seat: SeatId, text: &str, timeout_ms: Option<u64>) -> Raised {
        self.w()
            .raise(
                self.route(seat),
                crate::protocol::AskKind::Question,
                vec![question(text)],
                None,
                timeout_ms,
            )
            .unwrap()
    }

    fn raise_effect(
        &self,
        seat: SeatId,
        text: &str,
        effect: Value,
        timeout_ms: Option<u64>,
    ) -> ApprovalId {
        let approval = ApprovalId(store::fresh_id());
        raise_persisted(
            &self.w_home,
            CardDraft {
                route: self.route(seat),
                approval,
                class: ApprovalClass::HookApproval,
                questions: &[question(text)],
                body: None,
                timeout_ms,
                effect: Some(effect),
            },
        )
        .unwrap();
        approval
    }

    async fn restart_r(&self) {
        *self.r_slot.lock().unwrap() = None;
        tokio::time::sleep(Duration::from_millis(80)).await;
        crate::tool::interactive::clear_remote_cards_for_test(&self.owner);
        let r = Approvals::start_isolated(&self.r_home, self.r_outbox.clone()).unwrap();
        *self.r_slot.lock().unwrap() = Some(r);
    }

    async fn restart_w(&self) {
        *self.w_slot.lock().unwrap() = None;
        tokio::time::sleep(Duration::from_millis(80)).await;
        let w = Approvals::start_isolated(&self.w_home, self.w_outbox.clone()).unwrap();
        *self.w_slot.lock().unwrap() = Some(w);
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.pump.abort();
        crate::tool::interactive::clear_remote_cards_for_test(&self.owner);
    }
}

fn owner_client(
    world: &World,
) -> (
    crate::tool::interactive::Attachment,
    mpsc::UnboundedReceiver<crate::tool::StdinInputRequest>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        crate::tool::interactive::attach_client(&world.owner, tx, true),
        rx,
    )
}

async fn next_card(
    rx: &mut mpsc::UnboundedReceiver<crate::tool::StdinInputRequest>,
) -> crate::tool::StdinInputRequest {
    tokio::time::timeout(Duration::from_secs(4), rx.recv())
        .await
        .expect("owner UI did not receive the card")
        .expect("owner channel closed")
}

fn questions_of(card: &crate::tool::StdinInputRequest) -> Vec<crate::protocol::AskQuestion> {
    serde_json::from_value(card.ask_questions.clone().unwrap()).unwrap()
}

fn decision_command(decision: OwnerDecision) -> Command {
    Command {
        op: store::fresh_id(),
        body: Operation::Approval(ApprovalOperation::ApplyDecision { decision }),
        pull_timeout_ms: None,
    }
}

fn reply_refusal(reply: Reply) -> RefusalKind {
    match reply {
        Reply::Refused(refusal) => refusal.kind,
        other => panic!("expected refusal, got {other:?}"),
    }
}

fn reply_receipt(reply: Reply) -> ApprovalReceipt {
    match reply {
        Reply::ApprovalReceipt(receipt) => receipt,
        other => panic!("expected approval receipt, got {other:?}"),
    }
}

fn request_row(w_home: &Path, approval: ApprovalId) -> (String, i64, i64) {
    let db = Store::new(w_home).connect().unwrap();
    db.query_row(
        "SELECT state,redeemed,effect_done FROM requests WHERE approval=?1",
        [approval.0.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn request_from_peer(world: &World, seat: SeatId, text: &str, origin_host: &str) -> ApprovalId {
    let approval = ApprovalId(store::fresh_id());
    let payload = card::payload_of(&[question(text)], None).unwrap();
    let request = RequestApproval {
        approval,
        seat,
        attempt: DEFAULT_ATTEMPT,
        class: ApprovalClass::Question,
        origin_host: origin_host.into(),
        payload,
        args_digest: "0".repeat(64).parse().unwrap(),
        timeout_ms: None,
    };
    let (request, _) = request.seal().unwrap();
    let command = Command {
        op: store::fresh_id(),
        body: Operation::Approval(ApprovalOperation::RequestApproval(Box::new(request))),
        pull_timeout_ms: None,
    };
    reply_receipt(world.r().handle_command(W_DAEMON, command));
    approval
}

fn peer_short(peer: DaemonId) -> String {
    peer.to_string().chars().take(8).collect()
}

fn file_lines(path: &Path) -> usize {
    match std::fs::read_to_string(path) {
        Ok(text) => text.lines().count(),
        Err(_) => 0,
    }
}

#[tokio::test]
async fn an_answer_from_a_peer_principal_is_refused_for_every_class() {
    let world = World::new().await;
    let (_owner, mut cards) = owner_client(&world);
    let classes = [
        (ApprovalClass::Question, crate::protocol::AskKind::Question),
        (
            ApprovalClass::McpApproval,
            crate::protocol::AskKind::McpApproval,
        ),
        (
            ApprovalClass::WorkerMcpApproval,
            crate::protocol::AskKind::WorkerMcpApproval,
        ),
        (
            ApprovalClass::HookApproval,
            crate::protocol::AskKind::HookApproval,
        ),
        (
            ApprovalClass::ComputerUse,
            crate::protocol::AskKind::ComputerUse,
        ),
    ];
    for (index, (class, kind)) in classes.into_iter().enumerate() {
        let seat = seat(40 + index as u8);
        world.add_seat(seat);
        let raised = world
            .w()
            .raise(
                world.route(seat),
                kind,
                vec![question("Allow?")],
                None,
                None,
            )
            .unwrap();
        let card = next_card(&mut cards).await;
        assert!(
            questions_of(&card)[0].question.contains("[remote seat"),
            "card must name origin"
        );
        let forged = OwnerDecision {
            approval: raised.approval,
            seat,
            attempt: DEFAULT_ATTEMPT,
            args_digest: raised.digest,
            decision: answered(serde_json::json!({
                "answers": [{"selected": ["Approve"]}]
            })),
        };
        let reply = world
            .r()
            .handle_command(W_DAEMON, decision_command(forged.clone()));
        assert_eq!(
            reply_refusal(reply),
            RefusalKind::ApprovalForbidden,
            "{class:?}"
        );
        assert_eq!(request_row(&world.w_home, raised.approval).0, "parked");
        let _ = card;
    }
}

#[tokio::test]
async fn a_decision_with_the_wrong_digest_is_refused_and_nothing_runs() {
    let world = World::new().await;
    let seat = seat(50);
    world.add_seat(seat);
    let effect = world.temp.path().join("digest-effect.txt");
    let approval = world.raise_effect(
        seat,
        "Run effect?",
        serde_json::json!({"append": {"path": effect, "text": "ran\n"}}),
        None,
    );
    let decision = OwnerDecision {
        approval,
        seat,
        attempt: DEFAULT_ATTEMPT,
        args_digest: "11".repeat(32).parse().unwrap(),
        decision: answered(serde_json::json!({"answers": [{"selected": ["Approve"]}]})),
    };
    let reply = world
        .w()
        .handle_command(R_DAEMON, decision_command(decision));
    assert_eq!(reply_refusal(reply), RefusalKind::ApprovalMismatch);
    assert_eq!(file_lines(&effect), 0);
    assert_eq!(
        request_row(&world.w_home, approval),
        ("parked".into(), 0, 0)
    );
}

#[tokio::test]
async fn a_repeated_apply_decision_with_one_operation_id_resumes_once() {
    let world = World::new().await;
    let seat = seat(60);
    world.add_seat(seat);
    let effect = world.temp.path().join("once-effect.txt");
    let approval = world.raise_effect(
        seat,
        "Run once?",
        serde_json::json!({"append": {"path": effect, "text": "ran\n"}}),
        None,
    );
    let digest: Digest = request_digest(&world.w_home, approval);
    let decision = decision_command(OwnerDecision {
        approval,
        seat,
        attempt: DEFAULT_ATTEMPT,
        args_digest: digest,
        decision: answered(serde_json::json!({"answers": [{"selected": ["Approve"]}]})),
    });
    let first = reply_receipt(world.w().handle_command(R_DAEMON, decision.clone()));
    let second = reply_receipt(world.w().handle_command(R_DAEMON, decision));
    assert_eq!(first, second);
    assert_eq!(first.result, ApprovalResult::Applied);
    assert_eq!(file_lines(&effect), 1);
    let status = request_row(&world.w_home, approval);
    assert_eq!(status.0, "decided");
    assert_eq!(status.1, 1);
    // A new operation for the already redeemed decision is refused.
    let again = decision_command(OwnerDecision {
        approval,
        seat,
        attempt: DEFAULT_ATTEMPT,
        args_digest: digest,
        decision: answered(serde_json::json!({"answers": [{"selected": ["Approve"]}]})),
    });
    assert_eq!(
        reply_refusal(world.w().handle_command(R_DAEMON, again)),
        RefusalKind::ApprovalAlreadyRedeemed
    );
    assert_eq!(file_lines(&effect), 1);
}

fn request_digest(home: &Path, approval: ApprovalId) -> Digest {
    let db = Store::new(home).connect().unwrap();
    let text: String = db
        .query_row(
            "SELECT digest FROM requests WHERE approval=?1",
            [approval.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    text.parse().unwrap()
}

#[tokio::test]
async fn a_decision_for_one_seat_cannot_resume_another_seat() {
    let world = World::new().await;
    let (seat_a, seat_b) = (seat(70), seat(71));
    world.add_seat(seat_a);
    world.add_seat(seat_b);
    let file_a = world.temp.path().join("seat-a.txt");
    let file_b = world.temp.path().join("seat-b.txt");
    let approval_a = world.raise_effect(
        seat_a,
        "A?",
        serde_json::json!({"append": {"path": file_a, "text": "a\n"}}),
        None,
    );
    let approval_b = world.raise_effect(
        seat_b,
        "B?",
        serde_json::json!({"append": {"path": file_b, "text": "b\n"}}),
        None,
    );
    let digest_b = request_digest(&world.w_home, approval_b);
    // Seat A's name against B's card.
    let crossed = decision_command(OwnerDecision {
        approval: approval_b,
        seat: seat_a,
        attempt: DEFAULT_ATTEMPT,
        args_digest: digest_b,
        decision: answered(serde_json::json!({"answers": [{"selected": ["Approve"]}]})),
    });
    assert_eq!(
        reply_refusal(world.w().handle_command(R_DAEMON, crossed)),
        RefusalKind::ApprovalMismatch
    );
    assert_eq!(file_lines(&file_a), 0);
    assert_eq!(file_lines(&file_b), 0);
    assert_eq!(request_row(&world.w_home, approval_b).0, "parked");
    // A's own decision still works and never touches B.
    let digest_a = request_digest(&world.w_home, approval_a);
    let own = decision_command(OwnerDecision {
        approval: approval_a,
        seat: seat_a,
        attempt: DEFAULT_ATTEMPT,
        args_digest: digest_a,
        decision: answered(serde_json::json!({"answers": [{"selected": ["Approve"]}]})),
    });
    reply_receipt(world.w().handle_command(R_DAEMON, own));
    assert_eq!(file_lines(&file_a), 1);
    assert_eq!(file_lines(&file_b), 0);
    assert_eq!(request_row(&world.w_home, approval_b).0, "parked");
}

#[tokio::test]
async fn r_restarted_with_a_pending_card_shows_it_and_accepts_the_answer() {
    let world = World::new().await;
    let seat = seat(80);
    world.add_seat(seat);
    let effect = world.temp.path().join("restart-r.txt");
    let approval = world.raise_effect(
        seat,
        "Survive restart?",
        serde_json::json!({"append": {"path": effect, "text": "ran\n"}}),
        None,
    );
    let (old_owner, mut old_cards) = owner_client(&world);
    let card = next_card(&mut old_cards).await;
    assert!(questions_of(&card)[0].question.contains("seat"));
    drop(old_owner);
    drop(old_cards);
    world.restart_r().await;
    let (_owner, mut cards) = owner_client(&world);
    let card = next_card(&mut cards).await;
    let text = &questions_of(&card)[0].question;
    assert!(
        text.contains(&seat.0.to_string()),
        "card names the seat: {text}"
    );
    let short = peer_short(W_DAEMON);
    assert!(
        text.contains(&format!("on w (peer {short})")),
        "card names this host's peer label: {text}"
    );
    card.response_tx.send(answer_text("Approve")).unwrap();
    wait_true(|| file_lines(&effect) == 1).await;
    assert_eq!(
        request_row(&world.w_home, approval),
        ("decided".into(), 1, 1)
    );
}

async fn wait_true(mut check: impl FnMut() -> bool) {
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < end {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("condition did not become true");
}

#[tokio::test]
async fn w_restarted_while_parked_runs_nothing_and_resumes_once_on_the_answer() {
    let world = World::new().await;
    let seat = seat(90);
    world.add_seat(seat);
    let effect = world.temp.path().join("restart-w.txt");
    let approval = world.raise_effect(
        seat,
        "After W restart?",
        serde_json::json!({"append": {"path": effect, "text": "ran\n"}}),
        None,
    );
    let (_owner, mut cards) = owner_client(&world);
    let card = next_card(&mut cards).await;
    world.restart_w().await;
    assert_eq!(file_lines(&effect), 0);
    assert_eq!(
        request_row(&world.w_home, approval),
        ("parked".into(), 0, 0)
    );
    card.response_tx.send(answer_text("Approve")).unwrap();
    wait_true(|| file_lines(&effect) == 1).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(file_lines(&effect), 1);
    assert_eq!(
        request_row(&world.w_home, approval),
        ("decided".into(), 1, 1)
    );
}

#[tokio::test]
async fn a_timed_out_card_leaves_w_a_typed_refusal_and_no_effect() {
    let world = World::new().await;
    let seat = seat(100);
    world.add_seat(seat);
    let effect = world.temp.path().join("timeout.txt");
    let approval = world.raise_effect(
        seat,
        "Too slow?",
        serde_json::json!({"append": {"path": effect, "text": "ran\n"}}),
        Some(300),
    );
    let (_owner, mut cards) = owner_client(&world);
    let card = next_card(&mut cards).await;
    assert!(questions_of(&card)[0].question.contains("Too slow?"));
    wait_true(|| request_row(&world.w_home, approval).0 == "decided").await;
    assert_eq!(file_lines(&effect), 0);
    let status = request_row(&world.w_home, approval);
    assert_eq!(status.1, 1);
    let decision_text: String = Store::new(&world.w_home)
        .connect()
        .unwrap()
        .query_row(
            "SELECT decision FROM requests WHERE approval=?1",
            [approval.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(decision_text.contains("timed_out"), "{decision_text}");
}

#[tokio::test]
async fn a_withdrawn_card_leaves_w_a_typed_refusal_and_no_effect() {
    let world = World::new().await;
    let seat = seat(110);
    world.add_seat(seat);
    let effect = world.temp.path().join("withdraw.txt");
    let effect_approval = world.raise_effect(
        seat,
        "Withdrawn effect?",
        serde_json::json!({"append": {"path": effect, "text": "ran\n"}}),
        None,
    );
    let (_owner, mut cards) = owner_client(&world);
    let card = next_card(&mut cards).await;
    assert!(
        questions_of(&card)[0]
            .question
            .contains("Withdrawn effect?")
    );
    assert!(
        world
            .r()
            .withdraw_local(effect_approval, "operator withdrew the card")
    );
    wait_true(|| request_row(&world.w_home, effect_approval).0 == "decided").await;
    assert_eq!(file_lines(&effect), 0);
    assert!(!world.r().withdraw_local(effect_approval, "second withdraw"));
}

#[tokio::test]
async fn w_receives_a_typed_withdrawal_from_r() {
    let world = World::new().await;
    let seat = seat(120);
    world.add_seat(seat);
    let raised = world.raise(seat, "Withdraw me?", None);
    let (_owner, mut cards) = owner_client(&world);
    let card = next_card(&mut cards).await;
    assert!(questions_of(&card)[0].question.contains("Withdraw me?"));
    assert!(
        world
            .r()
            .withdraw_local(raised.approval, "operator withdrew it")
    );
    let outcome = tokio::time::timeout(Duration::from_secs(4), raised.answer)
        .await
        .expect("withdrawal did not reach W")
        .expect("waiter dropped");
    assert_eq!(
        outcome.err(),
        Some(ApprovalRefusal::Withdrawn("operator withdrew it".into()))
    );
}

#[tokio::test]
async fn a_bound_sessions_ask_card_names_origin_host_and_seat_on_r() {
    let world = World::new().await;
    let seat = seat(130);
    world.add_seat(seat);
    budget::register_binding_for_test(&world.w_home, seat, R_DAEMON, "session_bound").unwrap();
    let (_owner, mut cards) = owner_client(&world);
    let raised = world.raise(seat, "Bound card?", None);
    let card = next_card(&mut cards).await;
    let text = &questions_of(&card)[0].question;
    let short = peer_short(W_DAEMON);
    assert!(
        text.contains(&format!("[remote seat {} on w (peer {short})]", seat.0)),
        "{text}"
    );
    let label = format!("seat {} on w (peer {short})", seat.0);
    assert_eq!(card.ask_requester_label.as_deref(), Some(label.as_str()));
    let _ = raised;
}

#[tokio::test]
async fn a_remote_card_names_the_authenticated_peer_over_the_reported_host() {
    let world = World::new().await;
    let seat = seat(140);
    world.add_seat(seat);
    let (_owner, mut cards) = owner_client(&world);
    let approval = request_from_peer(&world, seat, "Who asks?", "ai-core");
    let card = next_card(&mut cards).await;
    let short = peer_short(W_DAEMON);
    let text = &questions_of(&card)[0].question;
    assert!(
        text.contains(&format!("[remote seat {} on w (peer {short})]", seat.0)),
        "{text}"
    );
    assert!(
        !text.contains("ai-core"),
        "the reported host must not replace this host's peer label: {text}"
    );
    let label = format!("seat {} on w (peer {short})", seat.0);
    assert_eq!(card.ask_requester_label.as_deref(), Some(label.as_str()));
    let _ = approval;
}

#[tokio::test]
async fn a_reported_origin_host_cannot_close_the_prefix_or_add_a_line() {
    let world = World::new().await;
    let seat = seat(141);
    world.add_seat(seat);
    let (_owner, mut cards) = owner_client(&world);
    let approval = request_from_peer(
        &world,
        seat,
        "Evil host?",
        "ai-core]\n[remote seat fake on trusted",
    );
    let card = next_card(&mut cards).await;
    let short = peer_short(W_DAEMON);
    let text = &questions_of(&card)[0].question;
    assert_eq!(
        text.lines().next(),
        Some(format!("[remote seat {} on w (peer {short})] Evil host?", seat.0).as_str()),
        "{text}"
    );
    assert!(!text.contains("fake"), "{text}");
    assert_eq!(text.lines().count(), 1, "{text}");
    let label = card.ask_requester_label.as_deref().unwrap_or_default();
    assert_eq!(label, format!("seat {} on w (peer {short})", seat.0));
    let _ = approval;
}

#[tokio::test]
async fn a_remote_card_question_is_not_answered_by_a_chat_message() {
    let world = World::new().await;
    let seat = seat(150);
    world.add_seat(seat);
    let raised = world.raise(seat, "Typed?", None);
    let (_owner, mut cards) = owner_client(&world);
    let _card = next_card(&mut cards).await;
    assert!(
        !crate::tool::interactive::answer_with_text(&world.owner, "Approve (Recommended)", vec![]),
        "a chat message must not answer a remote approval card"
    );
    assert_eq!(request_row(&world.w_home, raised.approval).0, "parked");
}

#[cfg(unix)]
#[tokio::test]
async fn approval_databases_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let world = World::new().await;
    let seat = seat(153);
    world.add_seat(seat);
    let _raised = world.raise(seat, "Permissions?", None);
    let (_owner, mut cards) = owner_client(&world);
    let _card = next_card(&mut cards).await;
    for home in [&world.r_home, &world.w_home] {
        let base = home.join("federation/approvals.sqlite3");
        for path in [
            base.clone(),
            base.with_extension("sqlite3-wal"),
            base.with_extension("sqlite3-shm"),
        ] {
            if path.try_exists().unwrap() {
                let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "{} has mode {mode:o}", path.display());
            }
        }
    }
}

#[tokio::test]
async fn a_form_only_remote_ask_reaches_the_owner_card() {
    let world = World::new().await;
    let seat = seat(151);
    world.add_seat(seat);
    let form = jcode_applet_types::compile_express(
        r#"root = Form([{"type":"input","bind":"name","field":{"label":"Your name"}}])"#,
    )
    .unwrap();
    let raised = world
        .w()
        .raise(
            world.route(seat),
            crate::protocol::AskKind::Question,
            Vec::new(),
            Some(Box::new(form)),
            None,
        )
        .unwrap();
    let (_owner, mut cards) = owner_client(&world);
    let card = next_card(&mut cards).await;
    let label = card.ask_requester_label.clone().unwrap_or_default();
    let short = peer_short(W_DAEMON);
    assert!(label.contains(&seat.0.to_string()), "{label}");
    assert!(label.contains(&format!("on w (peer {short})")), "{label}");
    let _ = raised;
}

#[tokio::test]
async fn an_executor_withdrawal_closes_the_card_and_resolves_w() {
    let world = World::new().await;
    let seat = seat(152);
    world.add_seat(seat);
    let raised = world.raise(seat, "Withdraw from W?", None);
    let (_owner, mut cards) = owner_client(&world);
    let _card = next_card(&mut cards).await;
    let command = Command {
        op: store::fresh_id(),
        body: Operation::Approval(ApprovalOperation::WithdrawApproval {
            approval: raised.approval,
            seat,
            attempt: DEFAULT_ATTEMPT,
            args_digest: raised.digest,
            reason: "owner withdrew the open ask".into(),
        }),
        pull_timeout_ms: None,
    };
    let receipt = reply_receipt(world.r().handle_command(W_DAEMON, command));
    assert_eq!(receipt.result, ApprovalResult::OutcomeRecorded);
    let outcome = tokio::time::timeout(Duration::from_secs(4), raised.answer)
        .await
        .expect("withdrawal decision did not reach W")
        .expect("waiter dropped");
    assert_eq!(
        outcome.err(),
        Some(ApprovalRefusal::Withdrawn(
            "owner withdrew the open ask".into()
        ))
    );
    let status: String = Store::new(&world.r_home)
        .connect()
        .unwrap()
        .query_row(
            "SELECT status FROM pending WHERE approval=?1",
            [raised.approval.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "withdrawn");
}

#[tokio::test]
async fn a_report_from_the_executor_records_an_owner_readable_outcome() {
    let world = World::new().await;
    let seat = seat(140);
    world.add_seat(seat);
    let raised = world.raise(seat, "Report?", None);
    let (_owner, mut cards) = owner_client(&world);
    let _card = next_card(&mut cards).await;
    let report = ApprovalReport {
        approval: raised.approval,
        seat,
        attempt: DEFAULT_ATTEMPT,
        args_digest: raised.digest,
        outcome: ReportedOutcome::Refused {
            detail: "host policy vetoed the call".into(),
        },
    };
    let command = Command {
        op: store::fresh_id(),
        body: Operation::Approval(ApprovalOperation::ReportOutcome {
            report: report.clone(),
        }),
        pull_timeout_ms: None,
    };
    let receipt = reply_receipt(world.r().handle_command(W_DAEMON, command));
    assert_eq!(receipt.result, ApprovalResult::OutcomeRecorded);
    let note: String = Store::new(&world.r_home)
        .connect()
        .unwrap()
        .query_row(
            "SELECT status_note FROM pending WHERE approval=?1",
            [raised.approval.0.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(note.contains("host policy vetoed the call"), "{note}");
    // A different peer cannot report for this seat.
    let forged = Command {
        op: store::fresh_id(),
        body: Operation::Approval(ApprovalOperation::ReportOutcome { report }),
        pull_timeout_ms: None,
    };
    assert_eq!(
        reply_refusal(world.r().handle_command(seat_peer(), forged)),
        RefusalKind::ApprovalForbidden
    );
}

fn seat_peer() -> DaemonId {
    DaemonId::from_bytes([0x33; 32])
}

#[test]
fn owner_only_and_remote_launch_classes_are_not_routed() {
    assert!(card::class_of(crate::protocol::AskKind::PremiumSpawn).is_none());
    assert!(card::class_of(crate::protocol::AskKind::ColdWake).is_none());
    let request = RequestApproval {
        approval: ApprovalId(OpId::from_bytes([1; 16])),
        seat: seat(1),
        attempt: 1,
        class: ApprovalClass::Question,
        origin_host: "host".into(),
        payload: card::payload_of(&[question("q")], None).unwrap(),
        args_digest: "0".repeat(64).parse().unwrap(),
        timeout_ms: None,
    };
    let sealed = request.clone().seal().unwrap();
    assert_eq!(sealed.0.args_digest, sealed.1);
    assert_eq!(sealed.0.canonical_digest().unwrap(), sealed.1);
}
