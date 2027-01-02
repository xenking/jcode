use super::*;
use crate::protocol::RoutingGateWait;

async fn gate_scenario(
    answer: RoutingGateChoice,
) -> (Result<Plan, RouteError>, Vec<ServerEvent>, Arc<FakeEnv>) {
    let env = FakeEnv::new(RoutingMode::Auto, &[("claude:a", 1), ("claude:b", 2)]);
    env.on_limit("claude:a", OnLimit::Ask);
    env.set_used("claude:a", 99.0);
    env.set_used("claude:b", 10.0);
    let service = Arc::new(RoutingService::new(env.clone()));
    let (tx, mut events) = mpsc::unbounded_channel();
    let turn = input("claude:a", Seam::Warm, Role::Interactive);

    let routed = tokio::spawn({
        let service = Arc::clone(&service);
        async move { service.route(&turn, &Sink(tx)).await }
    });
    let mut seen = Vec::new();
    let gate_id = loop {
        let event = events.recv().await.expect("the gate opens");
        if let ServerEvent::RoutingGate { gate_id, .. } = &event {
            let gate_id = gate_id.clone();
            seen.push(event);
            break gate_id;
        }
        seen.push(event);
    };
    assert!(
        !service.answer_gate("someone-else", &gate_id, RoutingGateChoice::Cancel),
        "only the gated session may answer"
    );
    assert!(service.answer_gate("session-1", &gate_id, answer));
    let result = routed.await.unwrap();
    while let Ok(event) = events.try_recv() {
        seen.push(event);
    }
    (result, seen, env)
}

#[tokio::test]
async fn gate_switch_answer_writes_the_intent_and_decides_again() {
    let (result, events, env) = gate_scenario(RoutingGateChoice::Switch {
        account: "claude:b".into(),
    })
    .await;

    let Ok(Plan::Move(outcome)) = result else {
        panic!("expected a move after the switch answer, got {result:?}");
    };
    assert_eq!(outcome.account, account("claude:b"));
    let ServerEvent::RoutingGate { options, .. } = &events[0] else {
        panic!("first event is the gate, got {events:?}");
    };
    assert!(options.iter().any(|option| matches!(
        option,
        crate::protocol::RoutingGateOption::Switch { account, .. } if account == "claude:b"
    )));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ServerEvent::RoutingGateClosed { .. })),
        "clients are told the gate is over"
    );
    assert_eq!(
        env.state().sessions["session-1"].switch.as_deref(),
        Some("claude:b")
    );
}

#[tokio::test]
async fn gate_ack_answer_keeps_spending_on_the_current_account() {
    let (result, _, env) = gate_scenario(RoutingGateChoice::Ack { minutes: 30 }).await;

    let Ok(Plan::Stay(outcome)) = result else {
        panic!("expected to stay after an ack, got {result:?}");
    };
    assert_eq!(outcome.account, account("claude:a"));
    assert_eq!(env.state().acks.len(), 1);
    assert_eq!(env.state().acks[0].until, NOW + 30 * 60);
}

#[tokio::test]
async fn gate_cancel_fails_the_turn() {
    let (result, _, _) = gate_scenario(RoutingGateChoice::Cancel).await;

    assert_eq!(result.unwrap_err(), RouteError::Cancelled);
}

#[tokio::test]
async fn gate_ignores_an_account_it_did_not_offer() {
    let env = FakeEnv::new(RoutingMode::Auto, &[("claude:a", 1), ("claude:b", 2)]);
    env.on_limit("claude:a", OnLimit::Ask);
    env.set_used("claude:a", 99.0);
    let service = Arc::new(RoutingService::new(env.clone()));
    let (tx, mut events) = mpsc::unbounded_channel();
    let turn = input("claude:a", Seam::Warm, Role::Interactive);
    let routed = tokio::spawn({
        let service = Arc::clone(&service);
        async move { service.route(&turn, &Sink(tx)).await }
    });
    let ServerEvent::RoutingGate { gate_id, .. } = events.recv().await.unwrap() else {
        panic!("gate first");
    };

    service.answer_gate(
        "session-1",
        &gate_id,
        RoutingGateChoice::Switch {
            account: "claude:zzz".into(),
        },
    );
    service.answer_gate("session-1", &gate_id, RoutingGateChoice::Cancel);

    assert!(routed.await.unwrap().is_err());
    assert!(
        env.state().sessions.is_empty(),
        "the bogus switch wrote nothing"
    );
}

#[tokio::test]
async fn a_subagent_is_blocked_instead_of_gated() {
    let env = FakeEnv::new(RoutingMode::Auto, &[("claude:a", 1), ("claude:b", 2)]);
    env.on_limit("claude:a", OnLimit::Ask);
    env.set_used("claude:a", 99.0);
    let service = RoutingService::new(env.clone());
    let (tx, mut events) = mpsc::unbounded_channel();

    let result = service
        .route(&input("claude:a", Seam::Warm, Role::Subagent), &Sink(tx))
        .await;

    assert!(
        matches!(result.unwrap_err(), RouteError::Blocked(reason) if reason.contains("claude:a"))
    );
    assert!(events.try_recv().is_err(), "no gate event for a subagent");
}

/// A provider refusal names no window. The card shows what the meters last
/// measured for this exact account and model, and no ceiling the policy never set.
#[tokio::test]
async fn a_refusal_gate_shows_the_last_measured_window_of_that_model() {
    let env = FakeEnv::new(RoutingMode::Auto, &[("claude:a", 1)]);
    env.on_limit("claude:a", OnLimit::Ask);
    let a = account("claude:a");
    let window = |class: Option<&str>, used: f64| Reading {
        window: Window::days(7),
        unit: Unit::Percent,
        used,
        limit: None,
        resets_at: Some(NOW + 3_600),
        model_class: class.map(str::to_owned),
    };
    lock(&env.readings).insert(
        a.clone(),
        vec![window(None, 6.0), window(Some("fable"), 61.0)],
    );
    let service = RoutingService::new(env.clone());
    service.record_failure(&a, "usage limit reached");
    let gate_limit = |model: &str| {
        let service = &service;
        let turn = TurnInput {
            model: model.into(),
            ..input("claude:a", Seam::Warm, Role::Interactive)
        };
        async move {
            match service.plan(&turn).await {
                Plan::Gate(request) => request.limit,
                other => panic!("the refused only account should gate: {other:?}"),
            }
        }
    };

    let fable = gate_limit("claude-fable-5-2").await.unwrap();
    assert_eq!(fable.window.as_deref(), Some("1w"));
    assert_eq!(fable.used_percent, Some(61.0));
    assert_eq!(fable.threshold_percent, None, "no ceiling is invented");

    let opus = gate_limit("claude-opus-5-5").await.unwrap();
    assert_eq!(
        (opus.window, opus.used_percent),
        (None, None),
        "another model's refusal is not given Fable's window"
    );
}

/// Signs `claude:b` in while the gate's routes are read, between the routing
/// decision and the gate opening.
struct LoginWhileGating {
    events: Sink,
    env: Arc<FakeEnv>,
    service: Arc<RoutingService>,
    signed_in: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl GateSink for LoginWhileGating {
    fn send(&self, event: ServerEvent) {
        self.events.send(event);
    }

    fn routes(&self) -> Option<Vec<GateRoute>> {
        if !self.signed_in.swap(true, Ordering::SeqCst) {
            self.env.login("claude:b", NOW);
            self.service.logins_changed();
        }
        None
    }

    async fn closed(&self) {
        std::future::pending::<()>().await;
    }
}

#[tokio::test]
async fn a_login_between_the_decision_and_the_gate_decides_again() {
    let env = FakeEnv::new(RoutingMode::Auto, &[("claude:a", 1), ("claude:b", 2)]);
    env.set_used("claude:a", 99.0);
    let service = Arc::new(RoutingService::new(env.clone()));
    service.record_failure(&account("claude:a"), "usage limit reached");
    service.record_failure(&account("claude:b"), "usage limit reached");
    let (tx, _events) = mpsc::unbounded_channel();
    let sink = LoginWhileGating {
        events: Sink(tx),
        env,
        service: Arc::clone(&service),
        signed_in: std::sync::atomic::AtomicBool::new(false),
    };
    let turn = input("claude:a", Seam::Cold, Role::Interactive);

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        service.route(&turn, &sink),
    )
    .await
    .expect("the gate decides again without an answer");

    let Ok(Plan::Move(outcome)) = result else {
        panic!("expected a move to the renewed account, got {result:?}");
    };
    assert_eq!(outcome.account, account("claude:b"));
}

struct GatedTurn {
    env: Arc<FakeEnv>,
    service: Arc<RoutingService>,
    events: mpsc::UnboundedReceiver<ServerEvent>,
    routed: tokio::task::JoinHandle<Result<Plan, RouteError>>,
    gate_id: String,
}

impl GatedTurn {
    /// A turn on `claude:a` with every account unusable: `a` and `b`
    /// evicted, `c` at its hard limit.
    async fn open() -> Self {
        let env = FakeEnv::new(
            RoutingMode::Auto,
            &[("claude:a", 1), ("claude:b", 2), ("claude:c", 3)],
        );
        env.set_used("claude:a", 99.0);
        env.set_used("claude:c", 99.0);
        let service = Arc::new(RoutingService::new(env.clone()));
        service.record_failure(&account("claude:a"), "usage limit reached");
        service.record_failure(&account("claude:b"), "usage limit reached");
        let (tx, events) = mpsc::unbounded_channel();
        let turn = input("claude:a", Seam::Cold, Role::Interactive);
        let routed = tokio::spawn({
            let service = Arc::clone(&service);
            async move { service.route(&turn, &Sink(tx)).await }
        });
        let mut gated = Self {
            env,
            service,
            events,
            routed,
            gate_id: String::new(),
        };
        let (gate_id, wait) = gated.next_gate().await;
        assert_eq!(wait, None);
        gated.gate_id = gate_id;
        gated
    }

    async fn next_gate(&mut self) -> (String, Option<RoutingGateWait>) {
        loop {
            match self.events.recv().await.expect("a gate event") {
                ServerEvent::RoutingGate { gate_id, wait, .. } => return (gate_id, wait),
                _ => continue,
            }
        }
    }

    /// The human answers Wait. Returns the wait the gate now shows.
    async fn wait(&mut self) -> RoutingGateWait {
        assert!(
            self.service
                .answer_gate("session-1", &self.gate_id, RoutingGateChoice::Wait)
        );
        let (gate_id, wait) = self.next_gate().await;
        assert_eq!(gate_id, self.gate_id);
        wait.expect("the gate shows the wait")
    }

    /// Nothing reached the client and the turn still waits.
    async fn assert_untouched(&mut self) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(self.events.try_recv().is_err(), "the gate was left alone");
        assert!(!self.routed.is_finished());
    }

    async fn result(self) -> Result<Plan, RouteError> {
        tokio::time::timeout(std::time::Duration::from_secs(5), self.routed)
            .await
            .expect("the gate decides again without an answer")
            .unwrap()
    }
}

#[tokio::test]
async fn a_notice_without_a_new_login_leaves_open_and_waiting_gates_alone() {
    let mut gated = GatedTurn::open().await;
    gated.service.logins_changed();
    for id in ["claude:a", "claude:b", "claude:c"] {
        gated.env.login(id, NOW - 1);
    }
    gated.service.logins_changed();
    gated.assert_untouched().await;

    gated.wait().await;
    gated.service.logins_changed();
    gated.assert_untouched().await;
    gated.routed.abort();
}

#[tokio::test]
async fn a_login_that_makes_an_account_usable_ends_a_waiting_gate() {
    let mut gated = GatedTurn::open().await;
    gated.wait().await;

    let b = account("claude:b");
    gated.env.login("claude:b", NOW);
    gated.service.logins_changed();

    let result = gated.result().await;
    let Ok(Plan::Move(outcome)) = result else {
        panic!("expected a move to the renewed account, got {result:?}");
    };
    assert_eq!(outcome.account, b);
}

#[tokio::test]
async fn a_login_that_does_not_help_keeps_the_humans_wait() {
    let mut gated = GatedTurn::open().await;
    let wait = gated.wait().await;

    gated.env.login("claude:c", NOW + 5);
    gated.service.logins_changed();

    let (gate_id, shown) = gated.next_gate().await;
    assert_ne!(gate_id, gated.gate_id, "the gate decided again");
    assert_eq!(shown, Some(wait), "without asking the human again");
    gated.gate_id = gate_id;
    gated.assert_untouched().await;
    gated.routed.abort();
}
