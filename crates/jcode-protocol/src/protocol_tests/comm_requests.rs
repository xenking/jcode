#[test]
fn test_comm_propose_plan_roundtrip() -> Result<()> {
    let req = Request::CommProposePlan {
        id: 42,
        session_id: "sess_a".to_string(),
        items: vec![PlanItem {
            content: "Refactor parser".to_string(),
            status: "pending".to_string(),
            priority: "high".to_string(),
            id: "p1".to_string(),
            subsystem: None,
            file_scope: Vec::new(),
            blocked_by: vec!["p0".to_string()],
            assigned_to: Some("sess_b".to_string()),
        }],
    };
    let json = serde_json::to_string(&req)?;
    let decoded = parse_request_json(&json)?;
    assert_eq!(decoded.id(), 42);
    let Request::CommProposePlan { items, .. } = decoded else {
        return Err(anyhow!("wrong request type"));
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, "p1");
    Ok(())
}

#[test]
fn test_stdin_response_roundtrip() -> Result<()> {
    let req = Request::StdinResponse {
        id: 99,
        request_id: "stdin-call_abc-1".to_string(),
        input: "my_password".to_string(),
    };
    let json = serde_json::to_string(&req)?;
    assert!(json.contains("\"type\":\"stdin_response\""));
    assert!(json.contains("\"request_id\":\"stdin-call_abc-1\""));
    assert!(json.contains("\"input\":\"my_password\""));

    let decoded = parse_request_json(&json)?;
    assert_eq!(decoded.id(), 99);
    let Request::StdinResponse {
        request_id, input, ..
    } = decoded
    else {
        return Err(anyhow!("expected StdinResponse"));
    };
    assert_eq!(request_id, "stdin-call_abc-1");
    assert_eq!(input, "my_password");
    Ok(())
}

#[test]
fn test_stdin_response_deserialize_from_json() -> Result<()> {
    let json = r#"{"type":"stdin_response","id":5,"request_id":"req-42","input":"hello world"}"#;
    let decoded = parse_request_json(json)?;
    assert_eq!(decoded.id(), 5);
    let Request::StdinResponse {
        request_id, input, ..
    } = decoded
    else {
        return Err(anyhow!("expected StdinResponse"));
    };
    assert_eq!(request_id, "req-42");
    assert_eq!(input, "hello world");
    Ok(())
}

#[test]
fn test_stdin_request_event_roundtrip() -> Result<()> {
    let event = ServerEvent::StdinRequest {
        request_id: "stdin-xyz-1".to_string(),
        prompt: "Password: ".to_string(),
        is_password: true,
        tool_call_id: "call_abc".to_string(),
    };
    let json = encode_event(&event);
    assert!(json.contains("\"type\":\"stdin_request\""));
    assert!(json.contains("\"is_password\":true"));

    let decoded = parse_event_json(json.trim())?;
    let ServerEvent::StdinRequest {
        request_id,
        prompt,
        is_password,
        tool_call_id,
    } = decoded
    else {
        return Err(anyhow!("expected StdinRequest"));
    };
    assert_eq!(request_id, "stdin-xyz-1");
    assert_eq!(prompt, "Password: ");
    assert!(is_password);
    assert_eq!(tool_call_id, "call_abc");
    Ok(())
}

#[test]
fn test_stdin_request_event_defaults() -> Result<()> {
    // is_password defaults to false when not present
    let json = r#"{"type":"stdin_request","request_id":"r1","prompt":"","tool_call_id":"tc1"}"#;
    let decoded = parse_event_json(json)?;
    let ServerEvent::StdinRequest { is_password, .. } = decoded else {
        return Err(anyhow!("expected StdinRequest"));
    };
    assert!(!is_password, "is_password should default to false");
    Ok(())
}

#[test]
fn test_comm_await_members_roundtrip() -> Result<()> {
    let req = Request::CommAwaitMembers {
        id: 55,
        session_id: "sess_waiter".to_string(),
        target_status: vec!["completed".to_string(), "stopped".to_string()],
        session_ids: vec!["sess_a".to_string(), "sess_b".to_string()],
        mode: Some("any".to_string()),
        timeout_secs: Some(120),
        background: false,
        notify: false,
        wake: false,
    };
    let json = serde_json::to_string(&req)?;
    assert!(json.contains("\"type\":\"comm_await_members\""));
    let decoded = parse_request_json(&json)?;
    assert_eq!(decoded.id(), 55);
    let Request::CommAwaitMembers {
        session_id,
        target_status,
        session_ids,
        mode,
        timeout_secs,
        background,
        notify,
        wake,
        ..
    } = decoded
    else {
        return Err(anyhow!("expected CommAwaitMembers"));
    };
    assert_eq!(session_id, "sess_waiter");
    assert_eq!(target_status, vec!["completed", "stopped"]);
    assert_eq!(session_ids, vec!["sess_a", "sess_b"]);
    assert_eq!(mode.as_deref(), Some("any"));
    assert_eq!(timeout_secs, Some(120));
    assert!(!background);
    assert!(!notify);
    assert!(!wake);
    Ok(())
}

#[test]
fn test_comm_await_members_defaults() -> Result<()> {
    let json =
        r#"{"type":"comm_await_members","id":1,"session_id":"s1","target_status":["completed"]}"#;
    let decoded = parse_request_json(json)?;
    let Request::CommAwaitMembers {
        session_ids,
        mode,
        timeout_secs,
        background,
        notify,
        wake,
        ..
    } = decoded
    else {
        return Err(anyhow!("expected CommAwaitMembers"));
    };
    assert!(
        session_ids.is_empty(),
        "session_ids should default to empty"
    );
    assert_eq!(mode, None, "mode should default to None");
    assert_eq!(timeout_secs, None, "timeout_secs should default to None");
    assert!(background, "background should default to true");
    assert!(notify, "notify should default to true");
    assert!(wake, "wake should default to true");
    Ok(())
}

#[test]
fn test_comm_report_roundtrip() -> Result<()> {
    let req = Request::CommReport {
        id: 57,
        session_id: "sess_worker".to_string(),
        status: Some("ready".to_string()),
        message: "Implemented report action.".to_string(),
        validation: Some("Focused tests passed.".to_string()),
        follow_up: Some("None.".to_string()),
        tldr: None,
    };
    let json = serde_json::to_string(&req)?;
    assert!(json.contains("\"type\":\"comm_report\""));
    let decoded = parse_request_json(&json)?;
    assert_eq!(decoded.id(), 57);
    let Request::CommReport {
        session_id,
        status,
        message,
        validation,
        follow_up,
        ..
    } = decoded
    else {
        return Err(anyhow!("expected CommReport"));
    };
    assert_eq!(session_id, "sess_worker");
    assert_eq!(status.as_deref(), Some("ready"));
    assert_eq!(message, "Implemented report action.");
    assert_eq!(validation.as_deref(), Some("Focused tests passed."));
    assert_eq!(follow_up.as_deref(), Some("None."));
    Ok(())
}

#[test]
fn test_comm_report_response_roundtrip() -> Result<()> {
    let event = ServerEvent::CommReportResponse {
        id: 57,
        status: "ready".to_string(),
        message: "Report recorded.".to_string(),
    };
    let json = encode_event(&event);
    assert!(json.contains("\"type\":\"comm_report_response\""));
    let decoded = parse_event_json(json.trim())?;
    let ServerEvent::CommReportResponse {
        id,
        status,
        message,
    } = decoded
    else {
        return Err(anyhow!("expected CommReportResponse"));
    };
    assert_eq!(id, 57);
    assert_eq!(status, "ready");
    assert_eq!(message, "Report recorded.");
    Ok(())
}

#[test]
fn test_comm_await_members_response_roundtrip() -> Result<()> {
    let event = ServerEvent::CommAwaitMembersResponse {
        id: 55,
        completed: true,
        members: vec![
            AwaitedMemberStatus {
                session_id: "sess_a".to_string(),
                friendly_name: Some("fox".to_string()),
                status: "completed".to_string(),
                done: true,
                completion_report: None,
            },
            AwaitedMemberStatus {
                session_id: "sess_b".to_string(),
                friendly_name: Some("wolf".to_string()),
                status: "stopped".to_string(),
                done: true,
                completion_report: None,
            },
        ],
        summary: "All 2 members are done: fox, wolf".to_string(),
        background_started: false,
    };
    let json = encode_event(&event);
    assert!(json.contains("\"type\":\"comm_await_members_response\""));
    let decoded = parse_event_json(json.trim())?;
    let ServerEvent::CommAwaitMembersResponse {
        id,
        completed,
        members,
        summary,
        ..
    } = decoded
    else {
        return Err(anyhow!("expected CommAwaitMembersResponse"));
    };
    assert_eq!(id, 55);
    assert!(completed);
    assert_eq!(members.len(), 2);
    assert_eq!(members[0].friendly_name.as_deref(), Some("fox"));
    assert!(members[0].done);
    assert_eq!(members[1].status, "stopped");
    assert!(summary.contains("fox"));
    Ok(())
}

#[test]
fn test_comm_task_control_roundtrip() -> Result<()> {
    let req = Request::CommTaskControl {
        id: 58,
        session_id: "sess_coord".to_string(),
        action: "salvage".to_string(),
        task_id: "task_42".to_string(),
        target_session: Some("sess_replacement".to_string()),
        message: Some("Recover partial progress first.".to_string()),
    };
    let json = serde_json::to_string(&req)?;
    assert!(json.contains("\"type\":\"comm_task_control\""));
    let decoded = parse_request_json(&json)?;
    assert_eq!(decoded.id(), 58);
    let Request::CommTaskControl {
        session_id,
        action,
        task_id,
        target_session,
        message,
        ..
    } = decoded
    else {
        return Err(anyhow!("expected CommTaskControl"));
    };
    assert_eq!(session_id, "sess_coord");
    assert_eq!(action, "salvage");
    assert_eq!(task_id, "task_42");
    assert_eq!(target_session.as_deref(), Some("sess_replacement"));
    assert_eq!(message.as_deref(), Some("Recover partial progress first."));
    Ok(())
}

#[test]
fn test_comm_assign_task_roundtrip_without_explicit_task_id() -> Result<()> {
    let req = Request::CommAssignTask {
        id: 57,
        session_id: "sess_coord".to_string(),
        target_session: None,
        task_id: None,
        message: Some("Take the next highest-priority runnable task.".to_string()),
    };
    let json = serde_json::to_string(&req)?;
    assert!(json.contains("\"type\":\"comm_assign_task\""));
    assert!(!json.contains("\"task_id\""));
    let decoded = parse_request_json(&json)?;
    assert_eq!(decoded.id(), 57);
    let Request::CommAssignTask {
        session_id,
        target_session,
        task_id,
        message,
        ..
    } = decoded
    else {
        return Err(anyhow!("expected CommAssignTask"));
    };
    assert_eq!(session_id, "sess_coord");
    assert_eq!(target_session, None);
    assert_eq!(task_id, None);
    assert_eq!(
        message.as_deref(),
        Some("Take the next highest-priority runnable task.")
    );
    Ok(())
}

#[test]
fn test_comm_assign_task_response_roundtrip() -> Result<()> {
    let event = ServerEvent::CommAssignTaskResponse {
        id: 60,
        task_id: "task-7".to_string(),
        target_session: "sess_worker".to_string(),
    };
    let json = encode_event(&event);
    assert!(json.contains("\"type\":\"comm_assign_task_response\""));
    let decoded = parse_event_json(json.trim())?;
    let ServerEvent::CommAssignTaskResponse {
        id,
        task_id,
        target_session,
    } = decoded
    else {
        return Err(anyhow!("expected CommAssignTaskResponse"));
    };
    assert_eq!(id, 60);
    assert_eq!(task_id, "task-7");
    assert_eq!(target_session, "sess_worker");
    Ok(())
}

#[test]
fn test_comm_assign_next_roundtrip() -> Result<()> {
    let req = Request::CommAssignNext {
        id: 60,
        session_id: "sess_coord".to_string(),
        target_session: Some("sess_worker".to_string()),
        working_dir: Some("/tmp/project".to_string()),
        prefer_spawn: Some(true),
        spawn_if_needed: Some(true),
        message: Some("Take the next runnable task.".to_string()),
        model: Some("openai-api:gpt-5.5".to_string()),
        effort: Some("low".to_string()),
    };
    let json = serde_json::to_string(&req)?;
    assert!(json.contains("\"type\":\"comm_assign_next\""));
    assert!(json.contains("\"model\":\"openai-api:gpt-5.5\""));
    let decoded = parse_request_json(&json)?;
    assert_eq!(decoded.id(), 60);
    let Request::CommAssignNext {
        session_id,
        target_session,
        working_dir,
        prefer_spawn,
        spawn_if_needed,
        message,
        model,
        effort,
        ..
    } = decoded
    else {
        return Err(anyhow!("expected CommAssignNext"));
    };
    assert_eq!(session_id, "sess_coord");
    assert_eq!(target_session.as_deref(), Some("sess_worker"));
    assert_eq!(working_dir.as_deref(), Some("/tmp/project"));
    assert_eq!(prefer_spawn, Some(true));
    assert_eq!(spawn_if_needed, Some(true));
    assert_eq!(message.as_deref(), Some("Take the next runnable task."));
    assert_eq!(model.as_deref(), Some("openai-api:gpt-5.5"));
    assert_eq!(effort.as_deref(), Some("low"));
    Ok(())
}

#[test]
fn test_comm_stop_roundtrip_with_force() -> Result<()> {
    let req = Request::CommStop {
        id: 61,
        session_id: "sess_coord".to_string(),
        target_session: "sess_worker".to_string(),
        force: Some(true),
    };
    let json = serde_json::to_string(&req)?;
    assert!(json.contains("\"type\":\"comm_stop\""));
    assert!(json.contains("\"force\":true"));
    let decoded = parse_request_json(&json)?;
    assert_eq!(decoded.id(), 61);
    let Request::CommStop {
        session_id,
        target_session,
        force,
        ..
    } = decoded
    else {
        return Err(anyhow!("expected CommStop"));
    };
    assert_eq!(session_id, "sess_coord");
    assert_eq!(target_session, "sess_worker");
    assert_eq!(force, Some(true));
    Ok(())
}

#[test]
fn test_comm_budget_wire_tag_is_independent_of_spawn() -> anyhow::Result<()> {
    use jcode_session_types::budget::{BudgetAction, BudgetDecision};
    let request = Request::CommBudget {
        id: 9,
        session_id: "coordinator".into(),
        operation: BudgetAction::Decide {
            worker: "worker".into(),
            request_id: "budget-1".into(),
            decision: BudgetDecision::Deny {
                reason: "Already done".into(),
            },
        },
    };
    let wire = serde_json::to_value(&request)?;
    assert_eq!(wire["type"], "comm_budget");
    assert_eq!(wire["operation"]["decision"]["decision"], "deny");
    let decoded: Request = serde_json::from_value(wire)?;
    assert!(matches!(decoded, Request::CommBudget { id: 9, .. }));
    Ok(())
}

#[test]
fn test_comm_spawn_grant_roundtrip_with_optional_nonce() -> Result<()> {
    let wire_grant = serde_json::json!({
        "modes": ["swarm"],
        "profile": "scout",
        "tools": [],
        "exclude_tools": ["bash"],
        "spawn": {"depth": 1, "max_agents": 3, "profiles": ["task"], "models": ["provider:model"]},
        "limits": {"requests": 20, "runtime_secs": 30, "cost_usd_milli": 40, "context_tokens": 50}
    });
    let req = Request::CommSpawn {
        isolation: None,
        grant: Some(serde_json::from_value(wire_grant.clone())?),
        id: 59,
        session_id: "sess_coord".to_string(),
        lane_id: Some("lane:1:parser".to_string()),
        working_dir: Some("/tmp/project".to_string()),
        initial_message: Some("Start here".to_string()),
        request_nonce: Some("planner-fresh-123".to_string()),
        spawn_mode: Some("headless".to_string()),
        model: Some("openai-api:gpt-5.5".to_string()),
        effort: Some("low".to_string()),
        speed: Some(jcode_message_types::SpeedMode::Fast),
        label: Some("review auth flow".to_string()),
        profile: Some("scout".to_string()),
        placement: None,
    };
    let json = serde_json::to_string(&req)?;
    assert!(json.contains("\"type\":\"comm_spawn\""));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&json)?["grant"],
        wire_grant
    );
    assert!(json.contains("\"lane_id\":\"lane:1:parser\""));
    assert!(json.contains("\"request_nonce\":\"planner-fresh-123\""));
    assert!(json.contains("\"spawn_mode\":\"headless\""));
    assert!(json.contains("\"effort\":\"low\""));
    assert!(json.contains("\"speed\":\"fast\""));
    assert!(json.contains("\"label\":\"review auth flow\""));
    assert!(json.contains("\"model\":\"openai-api:gpt-5.5\""));
    let decoded = parse_request_json(&json)?;
    assert_eq!(decoded.id(), 59);
    let Request::CommSpawn {
        session_id,
        lane_id,
        working_dir,
        initial_message,
        request_nonce,
        spawn_mode,
        model,
        effort,
        speed,
        label,
        profile,
        grant,
        ..
    } = decoded
    else {
        return Err(anyhow!("expected CommSpawn"));
    };
    assert_eq!(session_id, "sess_coord");
    assert_eq!(lane_id.as_deref(), Some("lane:1:parser"));
    assert_eq!(working_dir.as_deref(), Some("/tmp/project"));
    assert_eq!(initial_message.as_deref(), Some("Start here"));
    assert_eq!(request_nonce.as_deref(), Some("planner-fresh-123"));
    assert_eq!(spawn_mode.as_deref(), Some("headless"));
    assert_eq!(model.as_deref(), Some("openai-api:gpt-5.5"));
    assert_eq!(effort.as_deref(), Some("low"));
    assert_eq!(speed, Some(jcode_message_types::SpeedMode::Fast));
    assert_eq!(label.as_deref(), Some("review auth flow"));
    assert_eq!(profile.as_deref(), Some("scout"));
    assert_eq!(serde_json::to_value(grant)?, wire_grant);
    Ok(())
}

#[test]
fn test_comm_spawn_and_assign_next_decode_model_without_effort() -> Result<()> {
    for request_type in ["comm_spawn", "comm_assign_next"] {
        let json = serde_json::json!({
            "type": request_type,
            "id": 60,
            "session_id": "sess_coord",
            "model": "gpt-5.5"
        });
        let decoded = parse_request_json(&json.to_string())?;
        match decoded {
            Request::CommSpawn {
                model,
                effort,
                label,
                ..
            } => {
                assert_eq!(model.as_deref(), Some("gpt-5.5"));
                assert_eq!(effort, None);
                assert_eq!(label, None);
            }
            Request::CommAssignNext { model, effort, .. } => {
                assert_eq!(model.as_deref(), Some("gpt-5.5"));
                assert_eq!(effort, None);
            }
            _ => return Err(anyhow!("expected spawn or assign_next")),
        }
    }
    Ok(())
}

#[test]
fn test_comm_spawn_and_assign_next_roundtrip_omitted_or_null_model() -> Result<()> {
    for request_type in ["comm_spawn", "comm_assign_next"] {
        for explicit_null in [false, true] {
            // Older clients omit the optional field. Explicit null must also work.
            let mut json = serde_json::json!({
                "type": request_type,
                "id": 60,
                "session_id": "sess_coord"
            });
            if explicit_null {
                json["model"] = serde_json::Value::Null;
            }
            let decoded = parse_request_json(&json.to_string())?;
            let encoded = serde_json::to_string(&decoded)?;
            let roundtripped = parse_request_json(&encoded)?;
            for request in [decoded, roundtripped] {
                assert_eq!(request.id(), 60);
                match request {
                    Request::CommSpawn {
                        model,
                        effort,
                        label,
                        ..
                    } => {
                        assert_eq!(model, None);
                        assert_eq!(effort, None);
                        assert_eq!(label, None);
                    }
                    Request::CommAssignNext { model, effort, .. } => {
                        assert_eq!(model, None);
                        assert_eq!(effort, None);
                    }
                    _ => return Err(anyhow!("expected spawn or assign_next")),
                }
            }
        }
    }
    Ok(())
}

#[test]
fn test_comm_list_models_roundtrip() -> Result<()> {
    let req = Request::CommListModels {
        id: 61,
        session_id: "sess_coord".to_string(),
    };
    let json = serde_json::to_string(&req)?;
    assert!(json.contains("\"type\":\"comm_list_models\""));
    let decoded = parse_request_json(&json)?;
    assert_eq!(decoded.id(), 61);
    assert!(decoded.is_lightweight_control_request());
    let Request::CommListModels { session_id, .. } = decoded else {
        return Err(anyhow!("expected CommListModels"));
    };
    assert_eq!(session_id, "sess_coord");
    Ok(())
}

#[test]
fn targeted_notification_does_not_require_subscription() -> Result<()> {
    let request = Request::NotifySession {
        id: 92,
        session_id: "existing-session".to_string(),
        message: "scheduled reminder".to_string(),
    };
    let decoded = parse_request_json(&serde_json::to_string(&request)?)?;
    assert_eq!(decoded.id(), 92);
    assert!(decoded.is_lightweight_control_request());
    assert!(
        matches!(decoded, Request::NotifySession { session_id, message, .. }
        if session_id == "existing-session" && message == "scheduled reminder")
    );
    Ok(())
}

#[test]
fn test_reload_force_defaults_true_for_legacy_clients() -> Result<()> {
    // Old clients (and the desktop Swift enum, which has no reload case) send a
    // reload request with no `force` field. It must default to true so their
    // behavior stays unconditional, matching the pre-#291 protocol.
    let json = r#"{"type":"reload","id":7}"#;
    let decoded = parse_request_json(json)?;
    let Request::Reload { id, force } = decoded else {
        return Err(anyhow!("expected Reload"));
    };
    assert_eq!(id, 7);
    assert!(force, "missing force must default to true");
    Ok(())
}

#[test]
fn test_reload_force_roundtrip() -> Result<()> {
    for force in [false, true] {
        let req = Request::Reload { id: 9, force };
        let json = serde_json::to_string(&req)?;
        assert!(json.contains("\"type\":\"reload\""));
        let decoded = parse_request_json(&json)?;
        let Request::Reload {
            id,
            force: decoded_force,
        } = decoded
        else {
            return Err(anyhow!("expected Reload"));
        };
        assert_eq!(id, 9);
        assert_eq!(decoded_force, force);
    }
    Ok(())
}

#[test]
fn ask_closed_wire_shape_is_stable() -> Result<()> {
    let event = ServerEvent::AskClosed {
        request_id: "ask-c1".to_string(),
        closure: crate::AskClosure::Answered {
            by: "Jcode Desktop on a remote machine".to_string(),
        },
    };
    // The harness bridge parses exactly this shape.
    assert_eq!(
        serde_json::to_value(&event)?,
        serde_json::json!({
            "type": "ask_closed", "request_id": "ask-c1",
            "closure": {"outcome": "answered", "by": "Jcode Desktop on a remote machine"}
        })
    );
    let withdrawn: ServerEvent = serde_json::from_str(
        r#"{"type":"ask_closed","request_id":"ask-c2","closure":{"outcome":"withdrawn","reason":"The turn stopped."}}"#,
    )?;
    assert!(matches!(
        withdrawn,
        ServerEvent::AskClosed {
            closure: crate::AskClosure::Withdrawn { .. },
            ..
        }
    ));
    Ok(())
}

#[test]
fn test_ask_user_request_and_response_roundtrip() -> Result<()> {
    let questions = vec![AskQuestion {
        question: "Which DB?".to_string(),
        header: Some("DB".to_string()),
        options: vec![
            AskOption {
                label: "Postgres (Recommended)".to_string(),
                description: Some("default".to_string()),
            },
            AskOption {
                label: "SQLite".to_string(),
                description: None,
            },
        ],
        multi_select: true,
        allow_other: true,
        approval: None,
    }];
    let body = jcode_applet_types::compile_express(r#"root = Markdown("Details")"#).unwrap();
    let event = ServerEvent::AskUserRequest {
        request_id: "ask-1".to_string(),
        questions: questions.clone(),
        tool_call_id: "call_1".to_string(),
        requester_label: Some("root > lead > leaf".into()),
        kind: AskKind::PremiumSpawn,
        revision: Some(4),
        body: Some(Box::new(body.clone())),
        opened_by: None,
    };
    let json = encode_event(&event);
    assert!(json.contains("\"type\":\"ask_user_request\""));
    // A daemon from before ask kinds sends none, which means a plain question.
    let old: ServerEvent = serde_json::from_str(
        r#"{"type":"ask_user_request","request_id":"ask-0","questions":[],"tool_call_id":"c"}"#,
    )?;
    assert!(matches!(
        old,
        ServerEvent::AskUserRequest {
            kind: AskKind::Question,
            requester_label: None,
            ..
        }
    ));
    let decoded: ServerEvent = serde_json::from_str(json.trim())?;
    let ServerEvent::AskUserRequest {
        request_id,
        questions: q,
        kind,
        requester_label,
        revision,
        body: rendered,
        ..
    } = decoded
    else {
        return Err(anyhow!("expected AskUserRequest"));
    };
    assert_eq!(request_id, "ask-1");
    assert_eq!(requester_label.as_deref(), Some("root > lead > leaf"));
    assert_eq!(kind, AskKind::PremiumSpawn);
    assert_eq!(q, questions);
    assert_eq!(revision, Some(4));
    assert_eq!(rendered.as_deref(), Some(&body));

    let response = AskResponse {
        fields: None,
        revision: Some(4),
        answers: Some(vec![AskAnswer {
            selected: vec!["SQLite".to_string()],
            other: Some("libsql".to_string()),
            comments: Default::default(),
            other_images: vec![("image/png".into(), "YWJj".into())],
            comment_images: [("SQLite".into(), vec![("image/jpeg".into(), "ZGVm".into())])]
                .into_iter()
                .collect(),
        }]),
    };
    let req = Request::AskUserResponse {
        id: 7,
        request_id: "ask-1".to_string(),
        response: response.clone(),
    };
    let json = serde_json::to_string(&req)?;
    assert!(json.contains("\"type\":\"ask_user_response\""));
    assert!(json.contains("\"other_images\":[[\"image/png\",\"YWJj\"]]"));
    assert!(json.contains("\"comment_images\":{\"SQLite\":[[\"image/jpeg\",\"ZGVm\"]]}"));
    let decoded = parse_request_json(&json)?;
    assert_eq!(decoded.id(), 7);
    let Request::AskUserResponse { response: r, .. } = decoded else {
        return Err(anyhow!("expected AskUserResponse"));
    };
    assert_eq!(r, response);
    assert_eq!(
        AskRecord::new(questions.clone(), r.clone()).model_text(),
        "User answers:\n{\n  \"question_1\": [\n    \"SQLite\",\n    \"libsql\"\n  ]\n}\n\nQuestions and notes:\n1. Which DB? -> SQLite; Other: libsql\n"
    );
    let legacy: Request = parse_request_json(
        r#"{"type":"ask_user_response","id":9,"request_id":"ask-1","response":{"answers":[{"selected":["SQLite"]}]}}"#,
    )?;
    let Request::AskUserResponse {
        response: legacy_response,
        ..
    } = &legacy
    else {
        return Err(anyhow!("expected legacy AskUserResponse"));
    };
    let answer = &legacy_response.answers.as_ref().unwrap()[0];
    assert!(answer.other_images.is_empty() && answer.comment_images.is_empty());
    let encoded_legacy = serde_json::to_string(&legacy)?;
    assert!(!encoded_legacy.contains("other_images") && !encoded_legacy.contains("comment_images"));
    let declined: Request = parse_request_json(
        r#"{"type":"ask_user_response","id":8,"request_id":"ask-1","response":{}}"#,
    )?;
    let Request::AskUserResponse { response, .. } = declined else {
        return Err(anyhow!("expected AskUserResponse"));
    };
    assert_eq!(
        AskRecord::new(questions.clone(), response).model_text(),
        ASK_DECLINED_MESSAGE
    );
    assert!(validate_ask_questions(&questions).is_ok());
    assert!(validate_ask_questions(&[]).is_err());
    Ok(())
}
