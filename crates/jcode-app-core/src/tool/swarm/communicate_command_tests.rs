//! Per-action requirements of the swarm tool, as seen through `into_command`.
//!
//! These pin the user-facing error text and the alias and default handling that
//! used to live inline in `execute`.

use super::command::{Command, CommunicateInput};
use serde_json::{Value, json};

fn parse(input: Value) -> anyhow::Result<Command> {
    let input: CommunicateInput = serde_json::from_value(input)?;
    input.into_command("me")
}

#[test]
fn explicit_spawn_requires_an_isolation_choice() {
    let error = parse(json!({"action": "spawn", "label": "worker"}))
        .err()
        .expect("cannot spawn without isolation");
    assert!(error.to_string().contains("'isolation' is required"));
}

#[test]
fn spawn_grant_is_parsed_from_the_swarm_tool_arguments() {
    let Command::Spawn(spawn) = parse(json!({
        "action": "spawn", "isolation": "worktree", "label": "lead", "profile": "orchestrator",
        "modes": ["poteto-mode", "swarm"], "tools": [],
        "spawn": {"depth": 1, "max_agents": 2},
        "limits": {"requests": 20}
    }))
    .unwrap() else {
        panic!("expected swarm spawn");
    };
    let grant = spawn.grant.unwrap();
    assert_eq!(
        spawn.isolation,
        jcode_session_types::WorkerIsolation::Worktree
    );
    assert_eq!(spawn.profile.as_deref(), Some("orchestrator"));
    assert_eq!(grant.modes, ["poteto-mode", "swarm"]);
    assert_eq!(grant.tools, Some(vec![]));
    assert_eq!(grant.spawn.unwrap().max_agents, 2);
    assert_eq!(grant.limits.requests, Some(20));
}

#[test]
fn worker_budget_actions_keep_terms_and_target_typed() {
    use jcode_session_types::budget::{BudgetAction, BudgetDecision, BudgetDelta};

    let Command::Budget(BudgetAction::Request {
        extra,
        reason,
        remaining_work,
    }) = parse(json!({
        "action": "request_budget", "tool_calls": 4, "runtime_secs": 30, "requests": 2,
        "reason": "tests remain", "remaining_work": "run integration"
    }))
    .unwrap()
    else {
        panic!("expected a budget request");
    };
    assert_eq!(
        extra,
        BudgetDelta {
            requests: 2,
            tool_calls: 4,
            runtime_secs: 30
        }
    );
    assert_eq!(reason, "tests remain");
    assert_eq!(remaining_work, "run integration");

    let Command::Budget(BudgetAction::Decide {
        worker,
        request_id,
        decision,
    }) = parse(json!({
        "action": "grant_budget", "tool_calls": 3, "requests": 1,
        "to_session": "worker", "request_id": "budget-1"
    }))
    .unwrap()
    else {
        panic!("expected a budget decision");
    };
    assert_eq!(worker, "worker");
    assert_eq!(request_id, "budget-1");
    assert_eq!(
        decision,
        BudgetDecision::Grant {
            extra: BudgetDelta {
                requests: 1,
                tool_calls: 3,
                runtime_secs: 0
            }
        }
    );
}

fn error(input: Value) -> String {
    match parse(input) {
        Ok(_) => panic!("expected an error"),
        Err(error) => error.to_string(),
    }
}

#[test]
fn missing_required_fields_report_the_action_specific_message() {
    let cases = [
        (
            json!({"action": "grant_budget", "to_session": "worker", "tool_calls": 2}),
            "request_id is required",
        ),
        (
            json!({"action": "deny_budget", "to_session": "worker", "reason": "Done"}),
            "request_id is required",
        ),
        (
            json!({"action": "share"}),
            "'key' is required for share action",
        ),
        (
            json!({"action": "share", "key": "k"}),
            "'value' is required for share action",
        ),
        (
            json!({"action": "message"}),
            "'message' is required for message action",
        ),
        (
            json!({"action": "dm"}),
            "'message' is required for message action",
        ),
        (
            json!({"action": "broadcast"}),
            "'message' is required for broadcast action",
        ),
        (
            json!({"action": "channel", "message": "hi"}),
            "'channel' is required for channel action",
        ),
        (
            json!({"action": "focus"}),
            "'to_session' (or 'target_session') is required for focus action",
        ),
        (
            json!({"action": "set_swarm_label"}),
            "'label' is required for set_swarm_label (empty string clears it)",
        ),
        (
            json!({"action": "channel_members"}),
            "'channel' is required for channel_members action",
        ),
        (
            json!({"action": "propose_plan"}),
            "'plan_items' is required for propose_plan action",
        ),
        (
            json!({"action": "propose_plan", "plan_items": []}),
            "'plan_items' must include at least one item",
        ),
        (
            json!({"action": "approve_plan"}),
            "'proposer_session' is required for approve_plan action",
        ),
        (
            json!({"action": "reject_plan"}),
            "'proposer_session' is required for reject_plan action",
        ),
        (
            json!({"action": "spawn"}),
            "'label' is required for spawn action",
        ),
        (
            json!({"action": "set_model"}),
            "'to_session' is required for set_model action",
        ),
        (
            json!({"action": "set_model", "to_session": "w", "model": "  "}),
            "'model' is required for set_model action",
        ),
        (
            json!({"action": "compact", "to_session": " "}),
            "'to_session' is required for compact action",
        ),
        (
            json!({"action": "stop"}),
            "stop requires to_session or a nonempty session_ids list",
        ),
        (
            json!({"action": "assign_role"}),
            "'target_session' is required for assign_role action",
        ),
        (
            json!({"action": "assign_role", "target_session": "w"}),
            "'role' is required for assign_role action",
        ),
        (
            json!({"action": "report"}),
            "'message' is required for report action",
        ),
        (
            json!({"action": "read_context"}),
            "'target_session' is required for read_context action",
        ),
        (
            json!({"action": "subscribe_channel"}),
            "'channel' is required for subscribe_channel action",
        ),
        (
            json!({"action": "unsubscribe_channel"}),
            "'channel' is required for unsubscribe_channel action",
        ),
        (
            json!({"action": "reassign", "task_id": "t"}),
            "'target_session' is required for reassign action",
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(error(input.clone()), expected, "{input}");
    }
}

#[test]
fn guidance_errors_keep_their_wording() {
    assert!(
        error(json!({"action": "summary"})).starts_with("`summary` requires one `to_session` ID")
    );
    assert!(
        error(json!({"action": "summary", "mode": "all", "session_ids": ["a", "b"]}))
            .starts_with("`summary` does not aggregate.")
    );
    assert!(error(json!({"action": "launch"})).starts_with("'launch' was removed."));
    assert!(error(json!({"action": "start"})).starts_with(
        "'task_id' is required for start action unless 'target_session' uniquely identifies"
    ));
    assert!(error(json!({"action": "zzz"})).starts_with("Unknown action 'zzz'. Valid actions:"));
}

#[test]
fn journal_null_spawn_limits_do_not_block_a_worker_message() {
    assert!(matches!(
        parse(
            json!({"action":"message", "message":"Ready", "delivery":"notify",
            "to_session":null, "to_swarm":null, "channel":null, "limits":null, "modes":null})
        ),
        Ok(Command::Message {
            to_session: None,
            to_swarm: None,
            channel: None,
            ..
        })
    ));
}

#[test]
fn journal_null_skill_and_spawn_scope_lists_mean_omitted() {
    let Ok(Command::Spawn(spawn)) = parse(json!({"action":"spawn", "label":"worker",
        "isolation":"worktree", "limits":{"requests":null}, "modes":null,
        "spawn":{"depth":1, "max_agents":2, "models":null, "profiles":null}}))
    else {
        panic!("nullable scopes should parse");
    };
    let grant = spawn.grant.unwrap();
    let rights = grant.spawn.unwrap();
    assert!(rights.models.is_empty() && rights.profiles.is_empty());
    assert!(grant.modes.is_empty() && grant.limits.is_empty());
}

#[test]
fn journal_summary_accepts_one_explicit_target_with_padding() {
    for input in [
        json!({"action":"summary", "to_session":"session_worker", "mode":"all", "session_ids":null}),
        json!({"action":"summary", "limit":10, "session_ids":[" session_worker "]}),
    ] {
        assert!(
            matches!(parse(input), Ok(Command::Summary { target, .. }) if target == "session_worker")
        );
    }
}

#[test]
fn journal_unknown_and_out_of_scope_targets_offer_visible_ids() {
    for message in [
        "Unknown target 'stale' - use an exact session_id or a unique friendly name within the swarm.",
        "Session 'foreign' is not in the same swarm as requester 'worker'",
    ] {
        let error = super::ensure_success(&crate::protocol::ServerEvent::Error {
            id: 1,
            message: message.into(),
            retry_after_secs: None,
        })
        .unwrap_err()
        .to_string();
        assert!(error.starts_with(message));
        assert!(
            error.contains("`action: list`") && error.contains("`to_session`"),
            "{error}"
        );
    }
}

#[test]
#[ignore = "requires an anonymized coordination journal in JCODE_COORD_REPLAY"]
fn replay_coordination_journal_swarm_parser() {
    let path = jcode_env::var_os("JCODE_COORD_REPLAY").unwrap();
    let rows = std::fs::read_to_string(path).unwrap();
    for (index, line) in rows.lines().enumerate() {
        let row: Value = serde_json::from_str(line).unwrap();
        if row["tool"] == "swarm" {
            let accepted = parse(row["args"].clone()).is_ok();
            println!("COORD_REPLAY {index} {accepted}");
        }
    }
}

#[test]
fn session_aliases_work_in_both_directions() {
    assert!(matches!(
        parse(json!({"action": "focus", "target_session": "w"})),
        Ok(Command::Focus { target }) if target == "w"
    ));
    assert!(matches!(
        parse(json!({"action": "read_context", "to_session": "w"})),
        Ok(Command::ReadContext { target }) if target == "w"
    ));
    assert!(matches!(
        parse(json!({"action": "status", "to_session": "w"})),
        Ok(Command::Status { targets }) if targets == ["w"]
    ));
}

#[test]
fn defaults_and_synonyms_resolve_before_dispatch() {
    assert!(matches!(
        parse(json!({"action": "status"})),
        Ok(Command::Status { targets }) if targets == ["me"]
    ));
    assert!(matches!(
        parse(json!({"action": "assign_role", "target_session": "current", "role": "r"})),
        Ok(Command::AssignRole { target, .. }) if target == "me"
    ));
    assert!(matches!(
        parse(json!({"action": "start_task", "task_id": "t"})),
        Ok(Command::TaskControl(control))
            if control.control_action == "start" && control.action == "start_task"
    ));
    assert!(matches!(
        parse(json!({"action": "send", "message": "hi", "to_swarm": "  "})),
        Ok(Command::Message { to_swarm: None, .. })
    ));
    assert!(matches!(
        parse(json!({"action": "stop", "session_ids": ["a", "b"], "force": true})),
        Ok(Command::StopMany { targets, force: true }) if targets == ["a", "b"]
    ));
    assert!(matches!(
        parse(json!({"action": "stop", "to_session": "w"})),
        Ok(Command::StopOne { target, force: None }) if target == "w"
    ));
}

#[test]
fn awaiting_members_is_always_background_with_hour_default() {
    match parse(
        json!({"action": "await_members", "target_session": "w", "session_ids": ["w", "x"], "background": false}),
    ) {
        Ok(Command::AwaitMembers(wait)) => {
            assert_eq!(wait.session_ids, ["w", "x"]);
            assert_eq!(wait.timeout_secs, 3600);
            assert!(wait.blocking_was_requested);
            assert!(wait.notify && wait.wake);
        }
        _ => panic!("await_members must parse"),
    }
}

#[test]
fn broadcast_ignores_direct_targets() {
    assert!(matches!(
        parse(json!({"action": "broadcast", "message": "hi", "to_session": "w", "channel": "c"})),
        Ok(Command::Broadcast { .. })
    ));
}
