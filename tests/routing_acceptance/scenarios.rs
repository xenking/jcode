//! What each routing mode does with a spent, limited or throttled key.

use crate::boot;
use crate::daemon::Setup;
use serde_json::json;
use std::time::{Duration, Instant};

fn done(event: &serde_json::Value) -> bool {
    event["type"] == "done"
}

fn routed_to(client: &crate::daemon::Client, account: &str) -> bool {
    client
        .events
        .iter()
        .any(|event| event["type"] == "routing_decision" && event["account"] == account)
}

#[test]
fn off_leaves_a_spent_account_alone() {
    let rig = boot(Setup::mode("off"), |fx| fx.used("key-main", 99));
    let mut client = rig.daemon.session();

    assert!(done(&client.turn(2, "hello")));

    assert_eq!(rig.fx.seen(), ["key-main"]);
    assert!(
        !client
            .types()
            .iter()
            .any(|kind| kind.starts_with("routing")),
        "{:?}",
        client.types()
    );
    assert!(
        rig.daemon.decisions().is_empty(),
        "off writes no decision log"
    );
    assert!(!rig.daemon.jcode_home().join("routing-health.json").exists());
}

#[test]
fn shadow_logs_the_decision_and_changes_nothing() {
    let rig = boot(Setup::mode("shadow"), |fx| fx.used("key-main", 99));
    let mut client = rig.daemon.session();

    assert!(done(&client.turn(2, "hello")));

    assert_eq!(
        rig.fx.seen(),
        ["key-main"],
        "shadow never moves the session"
    );
    assert!(
        !client
            .types()
            .iter()
            .any(|kind| kind.starts_with("routing"))
    );
    let lines = rig.daemon.decisions();
    assert_eq!(lines.len(), 1, "{lines:?}");
    let line = &lines[0];
    assert_eq!(
        (line["mode"].as_str(), line["applied"].as_bool()),
        (Some("shadow"), Some(false))
    );
    assert_eq!(line["decision"], "move");
    assert_eq!(line["account"], "opencode-go:second");
    assert_eq!(line["current"], "opencode-go");
    assert!(
        !rig.daemon
            .jcode_home()
            .join("api-key-accounts.json")
            .exists()
    );
}

#[test]
fn auto_moves_a_fresh_session_off_a_spent_account() {
    let rig = boot(Setup::mode("auto"), |fx| fx.used("key-main", 99));
    let mut client = rig.daemon.session();

    assert!(done(&client.turn(2, "hello")));

    assert_eq!(rig.fx.seen(), ["key-second"]);
    assert!(routed_to(&client, "opencode-go:second"));
    let last = rig.daemon.decisions().pop().unwrap();
    assert_eq!(
        (last["applied"].as_bool(), last["decision"].as_str()),
        (Some(true), Some("move"))
    );
    let mut other = rig.daemon.session();
    let text = other.intent(9, json!({"action": "status"}))["text"].to_string();
    assert!(
        text.contains("routing: auto") && text.contains("opencode-go:second"),
        "{text}"
    );
}

#[test]
fn a_gate_is_held_answered_over_the_socket_and_redecided() {
    let rig = boot(Setup::mode("auto").ask(), |fx| fx.used("key-main", 99));
    let mut client = rig.daemon.session();
    client.send(json!({"type": "message", "id": 2, "content": "hello"}));
    let gate = client.until(|event| event["type"] == "routing_gate");
    let offered = gate["options"].as_array().unwrap();
    assert!(
        offered
            .iter()
            .any(|option| option["kind"] == "switch" && option["account"] == "opencode-go:second"),
        "{gate}"
    );
    assert!(
        rig.fx.seen().is_empty(),
        "the turn is held until the human answers"
    );

    let mut stranger = rig.daemon.session();
    stranger.send(json!({
        "type": "routing_gate_answer", "id": 3, "gate_id": gate["gate_id"], "choice": {"kind": "cancel"},
    }));
    let refused = stranger.until(|event| event["type"] == "error");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("No routing gate"),
        "{refused}"
    );

    client.send(json!({
        "type": "routing_gate_answer", "id": 4, "gate_id": gate["gate_id"],
        "choice": {"kind": "switch", "account": "opencode-go:second"},
    }));
    client.until(|event| done(event) && event["id"] == 2);
    assert_eq!(rig.fx.seen(), ["key-second"]);
    assert!(
        client
            .events
            .iter()
            .any(|event| event["type"] == "routing_gate_closed"
                && event["gate_id"] == gate["gate_id"])
    );
}

#[test]
fn gate_confirms_wait_with_the_same_id_and_the_next_check() {
    let rig = boot(Setup::mode("auto").ask(), |fx| fx.used("key-main", 99));
    let mut client = rig.daemon.session();
    client.send(json!({"type": "message", "id": 2, "content": "held while waiting"}));
    let gate = client.until(|event| event["type"] == "routing_gate");
    let reset = gate["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["kind"] == "wait_until")
        .unwrap()["resets_at"]
        .clone();
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    client.send(json!({"type": "routing_gate_answer", "id": 3, "gate_id": gate["gate_id"], "choice": {"kind": "wait"}}));
    assert_eq!(
        gate["limit"],
        json!({"account": "opencode-go", "model": "kimi-k2.5", "provider": "opencode-go", "window": "5h", "used_percent": 99.0, "threshold_percent": 95.0})
    );
    let switch = gate["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["kind"] == "switch")
        .unwrap();
    let target = &switch["target"];
    assert_eq!(target["model"], "kimi-k2.5");
    assert_eq!(target["provider"], "OpenCode Go");
    assert_eq!(target["paid"], false);
    let choices = target["model_choices"].as_array().unwrap();
    assert!(choices.iter().any(|choice| {
        choice["model"] == target["model"]
            && choice["provider"] == target["provider"]
            && choice["paid"] == false
            && choice["route_id"].is_u64()
    }));
    assert!(gate.get("wait").is_none());
    let waiting = client
        .until(|event| event["type"] == "routing_gate" && event["gate_id"] == gate["gate_id"]);
    let after = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert_eq!(waiting["wait"]["resets_at"], reset);
    assert_eq!(waiting["options"], gate["options"]);
    let recheck = waiting["wait"]["recheck_at"].as_u64().unwrap();
    assert!((before + 12 * 3600..=after + 12 * 3600).contains(&recheck));
    assert!(rig.fx.seen().is_empty());
    client.send(json!({"type": "routing_gate_answer", "id": 4, "gate_id": waiting["gate_id"], "choice": {"kind": "cancel"}}));
    client.until(|event| {
        event["type"] == "routing_gate_closed" && event["gate_id"] == gate["gate_id"]
    });
    let error = client.until(|event| event["type"] == "error" && event["id"] == 2);
    assert!(error["message"].as_str().unwrap().contains("cancelled"));
    assert!(rig.fx.seen().is_empty());
}

#[test]
fn sdk_confirms_wait_and_cancels_the_same_gate() {
    use jcode_sdk::{ApiEvent, RoutingGateChoice, RoutingGateOption};
    use std::time::{Duration, Instant};

    let rig = boot(Setup::mode("auto").ask(), |fx| fx.used("key-main", 99));
    let (_bridge, sdk) = rig.daemon.connect_sdk();
    let session = sdk
        .create_session(Some(rig.daemon.root().display().to_string()))
        .unwrap();
    let events = sdk.events(Some(&session.session_id));
    let next = |matches: &dyn Fn(&ApiEvent) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let event = events
                .next_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("expected SDK event before deadline");
            if matches(&event) {
                break event;
            }
        }
    };
    sdk.send_message(&session.session_id, "held while waiting", Vec::new(), None)
        .unwrap();
    let ApiEvent::RoutingGate {
        gate_id,
        limit,
        options,
        wait: None,
        ..
    } = next(&|e| matches!(e, ApiEvent::RoutingGate { .. }))
    else {
        panic!("expected the initial routing gate");
    };
    assert_eq!(limit.unwrap().used_percent, Some(99.0));
    let resets_at = options
        .iter()
        .find_map(|option| match option {
            RoutingGateOption::WaitUntil { resets_at } => Some(*resets_at),
            _ => None,
        })
        .unwrap();
    sdk.answer_routing_gate(&session.session_id, &gate_id, RoutingGateChoice::Wait)
        .unwrap();
    let ApiEvent::RoutingGate {
        gate_id: waiting_id,
        wait: Some(wait),
        ..
    } = next(&|e| matches!(e, ApiEvent::RoutingGate { .. }))
    else {
        panic!("expected confirmation of Wait");
    };
    assert_eq!(gate_id, waiting_id);
    assert_eq!(resets_at, wait.resets_at);
    assert!(wait.recheck_at < wait.resets_at);
    sdk.answer_routing_gate(&session.session_id, &gate_id, RoutingGateChoice::Cancel)
        .unwrap();
    next(
        &|e| matches!(e, ApiEvent::RoutingGateClosed { gate_id: closed, .. } if closed == &gate_id),
    );
    assert!(rig.fx.seen().is_empty());
}

#[test]
fn gate_runs_the_same_turn_on_a_different_catalog_model_only_after_consent() {
    let alternate = "deepseek-v4-flash";
    let rig = boot(Setup::mode("auto").second_only(alternate), |fx| {
        fx.used("key-main", 99)
    });
    let mut client = rig.daemon.session();
    client.send(json!({"type": "message", "id": 2, "content": "held prompt"}));
    let gate = client.until(|event| event["type"] == "routing_gate");
    let target = gate["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["kind"] == "switch" && option["account"] == "opencode-go:second")
        .unwrap_or_else(|| panic!("an exact usable catalog route must be offered: {gate}"));
    assert!(
        target["detail"].as_str().unwrap().contains(alternate),
        "{target}"
    );
    assert!(
        rig.fx.seen().is_empty(),
        "changing model requires a gate answer"
    );

    client.send(json!({
        "type": "routing_gate_answer", "id": 3, "gate_id": gate["gate_id"],
        "choice": {"kind": "switch", "account": target["account"]},
    }));
    let result = client.until(|event| {
        event["id"] == 2 && matches!(event["type"].as_str(), Some("done" | "error"))
    });
    assert!(done(&result), "{result}");
    assert_eq!(rig.fx.seen(), ["key-second"]);
    let bodies = rig.fx.bodies();
    assert_eq!(bodies.len(), 1);
    let request: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    assert_eq!(request["model"], alternate);
    assert!(bodies[0].contains("held prompt"));
}

#[test]
fn gate_rechecks_selected_model_quota_before_switching() {
    let model = "deepseek-v4-flash";
    let rig = boot(Setup::mode("auto").second_only(model), |fx| {
        fx.used("key-main", 99);
        fx.used("key-second", 10);
    });
    let mut client = rig.daemon.session();
    client.send(json!({"type":"message", "id":2, "content":"held prompt"}));
    let gate = client.until(|event| event["type"] == "routing_gate");
    let target = gate["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["account"] == "opencode-go:second" && option["kind"] == "switch")
        .unwrap();
    let choice = target["target"]["model_choices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|choice| choice["model"] == model)
        .unwrap();
    rig.fx.used("key-second", 100);
    client.send(
        json!({"type":"routing_gate_answer", "id":3, "gate_id":gate["gate_id"],
        "choice":{"kind":"switch_model", "route_id":choice["route_id"]}}),
    );
    let next = client.until(|event| {
        event["type"] == "routing_gate"
            || (event["id"] == 2 && matches!(event["type"].as_str(), Some("done" | "error")))
    });
    assert!(
        rig.fx.seen().is_empty(),
        "unexpected model POST: {:?}",
        rig.fx.seen()
    );
    assert_eq!(next["type"], "routing_gate", "{next}");
    assert!(
        !next["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|option| option["account"] == "opencode-go:second")
    );
    client.send(json!({"type":"routing_gate_answer", "id":4, "gate_id":next["gate_id"], "choice":{"kind":"cancel"}}));
    client.until(|event| {
        event["id"] == 2 && matches!(event["type"].as_str(), Some("done" | "error"))
    });
    assert!(rig.fx.seen().is_empty());
}

#[test]
fn a_headless_run_is_blocked_with_the_reason_not_gated() {
    let rig = boot(Setup::mode("auto").ask(), |fx| fx.used("key-main", 99));

    let output = rig.daemon.cli(&["run", "hello"]);

    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("Routing blocked this turn"), "{text}");
    assert!(
        rig.fx.bodies().is_empty(),
        "a blocked turn never reaches the provider"
    );
    assert_eq!(rig.daemon.decisions().pop().unwrap()["decision"], "block");
}

#[test]
fn a_spawned_worker_is_blocked_never_gated() {
    let rig = boot(Setup::mode("auto").ask(), |fx| fx.used("key-main", 99));
    let mut client = rig.daemon.session();
    let session = client.session_id();
    client.send(json!({
        "type": "comm_spawn", "id": 5, "session_id": session,
        "initial_message": "WORKER-PROMPT", "spawn_mode": "headless",
    }));
    client.until(|event| event["type"] == "comm_spawn_response" && event["id"] == 5);
    let deadline = Instant::now() + Duration::from_secs(30);
    while rig.daemon.decisions().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
    }

    let line = rig
        .daemon
        .decisions()
        .pop()
        .expect("a decision for the worker");
    assert_eq!(
        (line["role"].as_str(), line["decision"].as_str()),
        (Some("subagent"), Some("block"))
    );
    assert!(
        !rig.fx
            .bodies()
            .iter()
            .any(|body| body.contains("WORKER-PROMPT"))
    );
    assert!(
        !client
            .events
            .iter()
            .any(|event| event["type"] == "routing_gate")
    );
}

#[test]
fn a_usage_limit_evicts_the_key_and_the_turn_finishes_on_the_other() {
    let rig = boot(Setup::mode("auto"), |fx| fx.limit("key-main"));
    let mut client = rig.daemon.session();

    assert!(done(&client.turn(2, "hello")));

    // The provider retries a 429 on its own first, then routing takes over.
    let seen = rig.fx.seen();
    assert_eq!(
        seen.last().map(String::as_str),
        Some("key-second"),
        "{seen:?}"
    );
    assert!(
        seen[..seen.len() - 1].iter().all(|key| key == "key-main"),
        "{seen:?}"
    );
    assert!(routed_to(&client, "opencode-go:second"));
    let health =
        std::fs::read_to_string(rig.daemon.jcode_home().join("routing-health.json")).unwrap();
    assert!(health.contains("opencode-go"), "{health}");
}

#[test]
fn a_short_rate_limit_is_retried_on_the_same_key() {
    let rig = boot(Setup::mode("auto"), |fx| fx.throttle("key-main", 1));
    let mut client = rig.daemon.session();

    assert!(done(&client.turn(2, "hello")));

    // Nothing goes to the other account and the prompt cache survives.
    assert_eq!(rig.fx.seen(), ["key-main", "key-main"]);
    assert!(!routed_to(&client, "opencode-go:second"));
}

#[test]
fn a_spent_window_reaches_routing_on_the_first_request() {
    let rig = boot(Setup::mode("auto"), |fx| fx.spend("key-main"));
    let mut client = rig.daemon.session();

    assert!(done(&client.turn(2, "hello")));

    // It used to be retried on the same key about eight times with backoff.
    assert_eq!(rig.fx.seen(), ["key-main", "key-second"]);
    assert!(routed_to(&client, "opencode-go:second"));
}

#[test]
fn concurrent_sessions_keep_their_own_keys() {
    let rig = boot(Setup::mode("auto"), |_| {});
    let (mut one, mut two) = (rig.daemon.session(), rig.daemon.session());
    let ids = [one.session_id(), two.session_id()];
    one.intent(
        8,
        json!({"action": "switch", "account": "opencode-go:second"}),
    );

    for round in [2, 3] {
        std::thread::scope(|scope| {
            for client in [&mut one, &mut two] {
                scope.spawn(move || assert!(done(&client.turn(round, "hello"))));
            }
        });
    }

    assert!(
        !one.replies().is_empty() && one.replies().iter().all(|text| text.contains("key-second"))
    );
    assert!(
        !two.replies().is_empty() && two.replies().iter().all(|text| text.contains("key-main"))
    );
    let mut seen = rig.fx.seen();
    seen.sort();
    assert_eq!(seen, ["key-main", "key-main", "key-second", "key-second"]);
    let last_of = |id: &String| {
        rig.daemon
            .decisions()
            .into_iter()
            .rfind(|line| line["session"] == id.as_str())
            .unwrap()
    };
    let (first, second) = (last_of(&ids[0]), last_of(&ids[1]));
    assert_eq!(
        (first["current"].as_str(), first["decision"].as_str()),
        (Some("opencode-go:second"), Some("stay"))
    );
    assert_eq!(
        (second["current"].as_str(), second["decision"].as_str()),
        (Some("opencode-go"), Some("stay"))
    );
    assert!(
        !rig.daemon
            .jcode_home()
            .join("api-key-accounts.json")
            .exists(),
        "routing never rewrites the global active key"
    );
}

#[test]
fn a_warm_session_stays_after_a_human_switch() {
    let rig = boot(Setup::mode("auto"), |_| {});
    let mut client = rig.daemon.session();
    client.intent(
        8,
        json!({"action": "switch", "account": "opencode-go:second"}),
    );
    assert!(done(&client.turn(2, "hello")));
    // Clearing the switch makes key-main the preferred account again, but
    // moving would throw the warm cache away for a preference.
    client.intent(9, json!({"action": "unstick"}));

    assert!(done(&client.turn(3, "hello")));

    assert_eq!(rig.fx.seen(), ["key-second", "key-second"]);
    let line = rig.daemon.decisions().pop().unwrap();
    assert_eq!(
        (line["seam"].as_str(), line["decision"].as_str()),
        (Some("warm"), Some("pending"))
    );
    assert_eq!(line["account"], "opencode-go:second");
    assert_eq!(line["pending"], "opencode-go");
}

#[test]
fn multiplier_override_roundtrips_over_the_socket_and_the_paired_bridge() {
    use std::time::{Duration, Instant};

    let rig = boot(Setup::mode("auto"), |_| {});
    let mut client = rig.daemon.session();
    let capacity = |event: &serde_json::Value, id: &str| -> serde_json::Value {
        event["view"]["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|account| account["id"] == id)
            .unwrap_or_else(|| panic!("account {id} in {event}"))["capacity"]
            .clone()
    };
    client.send(json!({"type": "routing_view", "id": 30}));
    let initial = client.until(|event| event["type"] == "routing_view" && event["id"] == 30);
    let first = capacity(&initial, "opencode-go");
    assert_eq!(first["multiplier"], 1.0);
    assert_eq!(first["scale_source"], "plan default");
    assert_eq!(first["use_or_lose"], false);

    // Unix socket: the daemon persists the override where the config lives.
    client.send(json!({
        "type": "set_routing_multiplier", "id": 31,
        "account": "opencode-go", "multiplier": 20.0,
    }));
    let set = client.until(|event| event["type"] == "routing_view" && event["id"] == 31);
    let cap = capacity(&set, "opencode-go");
    assert_eq!(cap["multiplier"], 20.0);
    assert_eq!(cap["effective_scale"], 20.0);
    let config = std::fs::read_to_string(rig.daemon.jcode_home().join("config.toml")).unwrap();
    assert!(config.contains("multiplier = 20.0"), "{config}");

    // The CLI subcommand reads and writes the same persisted override.
    let status = rig.daemon.cli(&["routing", "status", "--json"]);
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    let account = status["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|account| account["id"] == "opencode-go")
        .unwrap();
    assert_eq!(account["multiplier"], 20.0);
    let cleared = rig
        .daemon
        .cli(&["routing", "multiplier", "opencode-go", "auto"]);
    assert!(
        cleared.status.success(),
        "{}",
        String::from_utf8_lossy(&cleared.stderr)
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut id = 40;
    loop {
        client.send(json!({"type": "routing_view", "id": id}));
        let view = client.until(|event| event["type"] == "routing_view" && event["id"] == id);
        if capacity(&view, "opencode-go")["multiplier"] == 1.0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not pick up the cleared override"
        );
        id += 1;
        std::thread::sleep(Duration::from_millis(100));
    }
    let set_again = rig
        .daemon
        .cli(&["routing", "multiplier", "opencode-go", "20x"]);
    assert!(
        set_again.status.success(),
        "{}",
        String::from_utf8_lossy(&set_again.stderr)
    );

    // Paired transport: the harness API bridge round-trips set and clear.
    let (_bridge, sdk) = rig.daemon.connect_sdk();
    let view = sdk
        .set_routing_multiplier("opencode-go:second", Some(5.0))
        .unwrap();
    let second = view
        .accounts
        .iter()
        .find(|account| account.id == "opencode-go:second")
        .unwrap();
    assert_eq!(second.capacity.as_ref().unwrap().multiplier, 5.0);
    let view = sdk
        .set_routing_multiplier("opencode-go:second", None)
        .unwrap();
    let second = view
        .accounts
        .iter()
        .find(|account| account.id == "opencode-go:second")
        .unwrap();
    assert_eq!(second.capacity.as_ref().unwrap().multiplier, 1.0);
}
