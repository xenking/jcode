use super::*;

#[test]
fn bounded_catalog_fields_preserve_first_last_and_partial_utf8() {
    let window = b"\xa9\",\"title\":\"first\",\"absent\":false,\"title\":\"last\",\"text\":\"\xf0";
    let value = |last| BridgeState::metadata_string(window, "title", last);
    assert_eq!(value(false).as_deref(), Some("first"));
    assert_eq!(value(true).as_deref(), Some("last"));
    assert_eq!(BridgeState::metadata_value(window, "hidden", true), None);
    assert_eq!(
        BridgeState::metadata_value(b"\"title\":", "title", false),
        Some(&[][..])
    );
    assert_eq!(BridgeState::metadata_value(b"\"tit", "title", true), None);
}

#[test]
fn resolve_sessions_wire_shape() {
    let request = jcode_harness_api::ApiRequest::ResolveSessions {
        session_ids: vec!["old".into(), "current".into()],
    };
    let frame = serde_json::to_value(&request).unwrap();
    assert_eq!(
        frame,
        json!({"req":"resolve_sessions", "session_ids":["old","current"]})
    );
    assert_eq!(
        serde_json::from_value::<jcode_harness_api::ApiRequest>(frame).unwrap(),
        request
    );
}

#[test]
fn resolve_sessions_only_returns_requested_visible_records_outside_the_recent_page() {
    let home = ScopedJcodeHome::new("resolve-sessions");
    let dir = home.path.join("sessions");
    std::fs::create_dir_all(&dir).unwrap();
    for id in ["old", "archived", "hidden", "side", "other", "attached"] {
        let record =
            json!({"id":id,"title":format!("{id} name"),"hidden":id=="hidden","messages":[]});
        std::fs::write(dir.join(format!("{id}.json")), record.to_string()).unwrap();
    }
    let visibility = home
        .path
        .join("state")
        .join(jcode_session_types::SIDE_QUESTION_VISIBILITY_DIR);
    std::fs::create_dir_all(&visibility).unwrap();
    std::fs::write(visibility.join("side.json"), b"true").unwrap();
    let mut bridge = BridgeState::default();
    assert!(matches!(
        only_reply_event(bridge.api_request_to_legacy(&json!({
            "req": "archive_session", "id": 1, "session_id": "archived"
        }))),
        ApiEvent::Ok
    ));
    bridge.session_id = Some("attached".into());
    bridge.user_connected_sessions.insert("other".into());
    let req = json!({"id":2, "req":"resolve_sessions", "include_archived":true, "limit":0,
        "session_ids":["old","old","archived","missing","hidden","side"]});
    let ApiEvent::Sessions { sessions, .. } = only_reply_event(bridge.api_request_to_legacy(&req))
    else {
        panic!("expected catalog");
    };
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, "old");
    assert_eq!(sessions[0].title.as_deref(), Some("old name"));
    assert_eq!(bridge.session_id.as_deref(), Some("attached"));
}

#[test]
fn resolve_sessions_rejects_invalid_ids_before_touching_the_catalog() {
    for session_ids in [
        json!(null),
        json!(["valid", "../bad"]),
        json!(["paired://x"]),
        json!([1]),
        json!(vec!["one"; 257]),
    ] {
        let event = only_reply_event(BridgeState::default().api_request_to_legacy(
            &json!({"req":"resolve_sessions","id":1,"session_ids":session_ids}),
        ));
        assert!(matches!(
            event,
            ApiEvent::Error {
                code: ErrorCode::InvalidRequest,
                ..
            }
        ));
    }
}

#[test]
fn session_list_reports_agent_origin_and_latest_reply_from_legacy_records() {
    let home = ScopedJcodeHome::new("session-catalog-activity");
    let sessions = home.path.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    for (id, record) in [
        (
            "session_mine",
            json!({"parent_id": "session_parent", "title": "Manual split", "messages": [
                {"role": "assistant", "timestamp": "2024-01-01T00:00:01Z", "content": [{"type": "text", "text": "reply"}]},
                {"role": "user", "timestamp": "2024-01-01T00:00:04Z", "content": [{"type": "text", "text": "follow-up"}]}
            ]}),
        ),
        (
            "session_worker",
            json!({"title": "Swarm worker", "is_swarm_worker": true}),
        ),
        (
            "session_child",
            json!({"parent_id": "session_mine", "title": "Find context (@explore swarm)"}),
        ),
        (
            "session_side",
            json!({"parent_id": "session_mine", "side_question_message_start": 2}),
        ),
        ("session_ambient", json!({"agent_started": true})),
    ] {
        std::fs::write(sessions.join(format!("{id}.json")), record.to_string()).unwrap();
    }
    std::fs::write(sessions.join("session_worker.journal.jsonl"), concat!(
        r#"{"append_messages":[{"role":"assistant","timestamp":"2024-01-01T00:00:03Z","content":[{"type":"text","text":"reply"}]}]}"#, "\n",
        r#"{"append_messages":[{"role":"user","timestamp":"2024-01-01T00:00:05Z","content":[{"type":"text","text":"follow-up"}]}]}"#, "\n",
        r#"{"append_messages":[{"role":"user","timestamp":"2024-01-01T00:00:06Z","content":[{"type":"tool_result"}]}]}"#, "\n",
        r#"{"append_messages":[{"role":"user","timestamp":"2024-01-01T00:00:07Z","display_role":"system","content":[{"type":"text","text":"internal"}]}]}"#, "\n",
        r#"{"meta":{"updated_at":"2024-01-01T00:00:08Z"}}"#, "\n",
    )).unwrap();

    let mut bridge = BridgeState::default();
    for request in [
        json!({"req": "list_sessions", "id": 1}),
        json!({"req": "list_sessions", "id": 2, "limit": 9}),
    ] {
        let event = only_reply_event(bridge.api_request_to_legacy(&request));
        let ApiEvent::Sessions { sessions, .. } = event else {
            panic!("expected sessions reply, got {event:?}");
        };
        for (id, origin, reply, message) in [
            (
                "session_mine",
                "user",
                Some(1_704_067_201_000_i64),
                Some(1_704_067_204_000_i64),
            ),
            (
                "session_worker",
                "agent",
                Some(1_704_067_203_000),
                Some(1_704_067_205_000),
            ),
            ("session_child", "agent", None, None),
            ("session_side", "agent", None, None),
            ("session_ambient", "agent", None, None),
        ] {
            let row = sessions
                .iter()
                .find(|session| session.session_id == id)
                .unwrap();
            let wire = serde_json::to_value(row).unwrap();
            assert_eq!(wire["context"]["activity"]["origin"], origin, "{id}");
            assert_eq!(
                wire["context"]["activity"]["last_agent_activity_at_ms"].as_i64(),
                reply,
                "{id}"
            );
            assert_eq!(row.last_message_at_ms(), message, "{id}");
            assert!(row.has_message_activity(), "{id}");
        }
    }
}

#[test]
fn listed_session_context_comes_from_persisted_session_without_history() {
    let _home = ScopedJcodeHome::new("catalog-context");
    let mut session =
        jcode_base::session::Session::create_with_id("catalog_context".to_owned(), None, None);
    session.apply_route(jcode_base::session::Route {
        model: Some("example-model".into()),
        ..session.route()
    });
    session.apply_limits(jcode_base::session::Limits {
        reasoning_effort: Some("high".into()),
        ..session.limits()
    });
    session.pinned_skills = vec!["swarm".into(), "selfdev".into()];
    session.apply_route(jcode_base::session::Route {
        route_api_method: Some("openrouter".into()),
        ..session.route()
    });
    session.set_last_provider_request_at_for_tests(Some(session.updated_at()));
    session.replace_messages(serde_json::from_value(json!([
        {"id":"reply", "role":"assistant", "content":[{"type":"text", "text":"response"}], "timestamp":"2024-01-01T00:00:01Z"},
        {"id":"prompt", "role":"user", "content":[{"type":"text", "text":"next prompt"}], "timestamp":"2024-01-01T00:00:03Z"}
    ]))
    .unwrap());
    jcode_base::recent_session_index::upsert_session(&session).unwrap();

    let event = only_reply_event(
        BridgeState::default()
            .api_request_to_legacy(&json!({"req": "list_sessions", "id": 1, "limit": 1})),
    );
    let wire = serde_json::to_value(event).unwrap();
    assert_eq!(wire["sessions"][0]["session_id"], session.id());
    assert_eq!(
        wire["sessions"][0]["context"],
        json!({
            "model": "example-model", "reasoning_effort": "high", "modes": ["swarm", "selfdev"],
            "cache_expires_at_ms": session.updated_at().timestamp_millis() + 300_000,
            "activity": {"origin": "user", "last_agent_activity_at_ms": 1_704_067_201_000_i64,
                         "last_message_at_ms": 1_704_067_203_000_i64},
        })
    );
}

#[test]
fn limited_session_catalog_carries_worker_lineage_without_a_live_roster() {
    let home = ScopedJcodeHome::new("catalog-worker-lineage");
    let dir = home.path.join("sessions");
    std::fs::create_dir_all(&dir).unwrap();
    for (id, record) in [
        ("old_root", r#"{"title":"Coordinator"}"#),
        (
            "worker_parent",
            r#"{"parent_id":"old_root","is_swarm_worker":true}"#,
        ),
        (
            "recent_worker",
            r#"{"parent_id":"worker_parent","is_swarm_worker":true,"is_debug":false}"#,
        ),
    ] {
        std::fs::write(dir.join(format!("{id}.json")), record).unwrap();
    }
    let recent = jcode_base::session::Session::create_with_id("recent_worker".into(), None, None);
    jcode_base::recent_session_index::upsert_session(&recent).unwrap();
    let ApiEvent::Sessions { sessions, .. } = only_reply_event(
        BridgeState::default()
            .api_request_to_legacy(&json!({"req":"list_sessions","id":1,"limit":1})),
    ) else {
        panic!("expected session catalog")
    };
    let rows: Vec<_> = sessions
        .iter()
        .map(|row| (row.session_id.as_str(), row.parent_session_id.as_deref()))
        .collect();
    assert_eq!(
        rows,
        [
            ("recent_worker", Some("worker_parent")),
            ("worker_parent", Some("old_root")),
            ("old_root", None)
        ]
    );
    assert!(sessions[0].is_agent_started());
}

#[test]
fn catalog_republishes_prompt_and_reply_after_each_save() {
    use jcode_base::message::{ContentBlock, Message, Role};

    let home = ScopedJcodeHome::new("catalog-live-messages");
    let mut session = jcode_base::session::Session::create_with_id(
        "catalog_live".into(),
        None,
        Some("Live catalog test".into()),
    );
    session.save().unwrap();
    let mut bridge = BridgeState::default();
    let listed_activity = |bridge: &mut BridgeState| {
        let ApiEvent::Sessions { sessions, .. } = only_reply_event(
            bridge.api_request_to_legacy(&json!({"req": "list_sessions", "id": 1, "limit": 1})),
        ) else {
            panic!("expected sessions reply");
        };
        let row = &sessions[0];
        assert_eq!(row.session_id, "catalog_live");
        (row.last_message_at_ms(), row.last_agent_activity_at_ms())
    };
    assert_eq!(listed_activity(&mut bridge), (None, None));

    session.add_message(Role::User, Message::user("new prompt").content);
    session
        .messages_mut_for_tests()
        .last_mut()
        .unwrap()
        .timestamp = Some("2024-01-01T00:00:01Z".parse().unwrap());
    let prompt = 1_704_067_201_000;
    session.save().unwrap();
    assert_eq!(listed_activity(&mut bridge), (Some(prompt), None));
    assert!(
        home.path
            .join("sessions/catalog_live.journal.jsonl")
            .is_file()
    );

    session.add_message(Role::Assistant, Message::assistant_text("reply").content);
    session
        .messages_mut_for_tests()
        .last_mut()
        .unwrap()
        .timestamp = Some("2024-01-01T00:00:02Z".parse().unwrap());
    let reply = 1_704_067_202_000;
    session.save().unwrap();
    assert_eq!(listed_activity(&mut bridge), (Some(reply), Some(reply)));

    session.add_tool_result(
        vec![ContentBlock::ToolResult {
            tool_use_id: "tool".into(),
            content: "only a tool result".into(),
            is_error: None,
        }],
        1,
        None,
        None,
        None,
    );
    session.save().unwrap();
    assert_eq!(listed_activity(&mut bridge), (Some(reply), Some(reply)));
}

#[test]
fn backfill_adds_missing_message_time_without_replacing_old_activity() {
    let home = ScopedJcodeHome::new("catalog-upgrade");
    let id = "catalog_upgrade";
    let mut session = jcode_base::session::Session::create_with_id(
        id.into(),
        None,
        Some("Old catalog test".into()),
    );
    session.apply_route(jcode_base::session::Route {
        model: Some("example-model".into()),
        ..session.route()
    });
    session.save().unwrap();
    let journal = home.path.join(format!("sessions/{id}.journal.jsonl"));
    std::fs::write(&journal, concat!(
        r#"{"append_messages":[{"role":"user","timestamp":"2024-01-01T00:00:05Z","content":[{"type":"text","text":"new prompt"}]}]}"#, "\n",
        "{\"append_messages\":"
    )).unwrap();
    let connection = Connection::open(BridgeState::recent_session_index_path().unwrap()).unwrap();
    connection
        .execute(
            "UPDATE recent_sessions SET catalog_context = ?2 WHERE session_id = ?1",
            params![
                id,
                json!({"model":"example-model","activity":{
                    "origin":"agent","last_agent_activity_at_ms":123,
                }})
                .to_string()
            ],
        )
        .unwrap();
    let mut bridge = BridgeState::default();
    for pass in 0..2 {
        let ApiEvent::Sessions { sessions, .. } = only_reply_event(
            bridge.api_request_to_legacy(&json!({"req": "list_sessions", "id": 1, "limit": 1})),
        ) else {
            panic!("expected sessions reply");
        };
        let row = &sessions[0];
        assert_eq!(row.session_id, id);
        assert!(row.is_agent_started());
        assert_eq!(row.last_agent_activity_at_ms(), Some(123));
        assert_eq!(row.last_message_at_ms(), Some(1_704_067_205_000));
        assert_eq!(
            row.context.as_ref().unwrap().model.as_deref(),
            Some("example-model")
        );
        if pass == 0 {
            std::fs::remove_file(&journal).unwrap();
        }
    }
}

/// Write session records whose modification times follow `records`, newest first.
fn write_records_newest_first(home: &ScopedJcodeHome, records: &[(&str, Value)]) {
    let dir = home.path.join("sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let now = SystemTime::now();
    for (age, (id, record)) in records.iter().enumerate() {
        let path = dir.join(format!("{id}.json"));
        std::fs::write(&path, record.to_string()).unwrap();
        let modified = now - std::time::Duration::from_secs(60 * age as u64);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
    }
}

fn listed_rows(request: Value) -> Vec<SessionInfo> {
    let ApiEvent::Sessions { sessions, .. } =
        only_reply_event(BridgeState::default().api_request_to_legacy(&request))
    else {
        panic!("expected session catalog")
    };
    sessions
}

#[test]
fn rebuilding_session_index_preserves_old_pins_and_labels_on_refresh() {
    let home = ScopedJcodeHome::new("bootstrap-pins");
    write_records_newest_first(
        &home,
        &[
            ("newest", json!({"title":"newest"})),
            ("recent", json!({"title":"recent"})),
            (
                "old_pin",
                json!({"title":"old_pin", "saved":true, "save_label":"Planning"}),
            ),
        ],
    );

    for limit in [3, 2] {
        let sessions = listed_rows(json!({"req":"list_sessions", "id":1, "limit":limit}));
        assert_eq!(sessions.len(), limit);
        let pin = sessions.iter().find(|s| s.session_id == "old_pin").unwrap();
        assert!(pin.saved);
        assert_eq!(pin.save_label.as_deref(), Some("Planning"));
        assert_eq!(pin.title.as_deref(), Some("Planning"));
        assert!(
            sessions
                .iter()
                .any(|s| s.session_id == "newest" && !s.saved)
        );
    }

    let mut archive = ArchiveState::default();
    archive.sessions.insert("old_pin".into(), 42);
    BridgeState::save_archive_state(&archive).unwrap();
    for (limit, include_archived, expected) in [
        (1, false, Some("newest")),
        (1, true, Some("old_pin")),
        (0, true, None),
    ] {
        let sessions = listed_rows(json!({"req":"list_sessions", "id":2, "limit":limit,
            "include_archived":include_archived}));
        assert_eq!(sessions.len(), limit);
        assert_eq!(sessions.first().map(|s| s.session_id.as_str()), expected);
    }
}

#[test]
fn session_catalog_rows_do_not_depend_on_the_page_limit() {
    let home = ScopedJcodeHome::new("catalog-page-invariance");
    let mut root = jcode_base::session::Session::create_with_id("indexed_root".into(), None, None);
    root.apply_route(jcode_base::session::Route {
        model: Some("coordinator-model".into()),
        ..root.route()
    });
    jcode_base::recent_session_index::upsert_session(&root).unwrap();
    let context = json!({
        "model": "coordinator-model", "reasoning_effort": "high", "modes": ["swarm"],
        "cache_expires_at_ms": 1_704_067_501_000_i64,
        "activity": {"origin": "agent", "last_agent_activity_at_ms": 1_704_067_201_000_i64,
                     "last_message_at_ms": 1_704_067_201_000_i64},
    });
    let worker = |parent| json!({"is_swarm_worker": true, "parent_id": parent});
    write_records_newest_first(
        &home,
        &[
            ("new_worker", worker("expired_parent")),
            ("other_worker", worker("archived_parent")),
            ("unrelated", json!({})),
            ("archived_parent", worker("indexed_root")),
            ("expired_parent", worker("indexed_root")),
            ("indexed_root", json!({"agent_started": true})),
            ("connected", json!({})),
            ("attached", json!({})),
        ],
    );
    for id in ["expired_parent", "connected", "attached"] {
        std::fs::File::options()
            .write(true)
            .open(home.path.join(format!("sessions/{id}.json")))
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(SystemTime::now() - std::time::Duration::from_secs(3 * 86_400)),
            )
            .unwrap();
    }
    assert_eq!(BridgeState::stored_session_ids(None).len(), 8);
    Connection::open(BridgeState::recent_session_index_path().unwrap())
        .unwrap()
        .execute(
            "UPDATE recent_sessions SET catalog_context = ?2, updated_at_ms = ?3,
             last_active_at_ms = ?3 WHERE session_id = ?1",
            params![
                root.id(),
                context.to_string(),
                BridgeState::session_modified_ms(root.id())
            ],
        )
        .unwrap();
    let archive_path = home.path.join("sdk-archive.json");
    let mut mismatches = Vec::new();
    for retention in [Some(1), None] {
        for include_archived in [false, true] {
            let list = |limit: Option<usize>| {
                // Each page starts with the same archive state so a wider
                // request cannot archive the expired parent for a smaller one.
                std::fs::write(
                    &archive_path,
                    json!({"archive_after_days": retention, "sessions": {"archived_parent": 1}})
                        .to_string(),
                )
                .unwrap();
                let mut bridge = BridgeState {
                    session_id: Some("attached".into()),
                    ..BridgeState::default()
                };
                bridge.user_connected_sessions.insert("connected".into());
                let ApiEvent::Sessions { sessions, .. } = only_reply_event(
                    bridge.api_request_to_legacy(&json!({"req": "list_sessions", "id": 1,
                        "limit": limit, "include_archived": include_archived})),
                ) else {
                    panic!("expected sessions reply");
                };
                let mut rows = BTreeMap::new();
                for row in sessions {
                    let mut wire = serde_json::to_value(&row).unwrap();
                    if row.session_id == "expired_parent" && row.archived {
                        let archive: Value =
                            serde_json::from_slice(&std::fs::read(&archive_path).unwrap()).unwrap();
                        assert_eq!(
                            wire["archived_at_ms"],
                            archive["sessions"]["expired_parent"]
                        );
                        assert!(wire["archived_at_ms"].is_u64());
                        wire["archived_at_ms"] = json!(0);
                    }
                    assert!(rows.insert(row.session_id, wire).is_none());
                }
                rows
            };
            let unbounded = list(None);
            assert_eq!(unbounded["indexed_root"]["context"], context);
            for id in ["attached", "connected"] {
                assert!(unbounded.contains_key(id));
                assert!(unbounded[id].get("archived").is_none(), "{id}");
            }
            assert_eq!(unbounded.contains_key("archived_parent"), include_archived);
            assert_eq!(
                unbounded.contains_key("expired_parent"),
                retention.is_none() || include_archived
            );
            for limit in [1, 2, 5] {
                let rows = list(Some(limit));
                assert_eq!(rows["new_worker"]["parent_session_id"], "expired_parent");
                assert_eq!(rows["connected"]["user_connected"], true);
                if retention.is_none() || include_archived {
                    assert!(rows.contains_key("expired_parent"));
                    assert!(rows.contains_key("indexed_root"));
                }
                for (id, row) in rows {
                    if unbounded.get(&id) != Some(&row) {
                        mismatches.push((
                            retention,
                            include_archived,
                            limit,
                            id.clone(),
                            row,
                            unbounded.get(&id).cloned(),
                        ));
                    }
                }
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "page-dependent rows: {mismatches:#?}"
    );
}

#[test]
fn session_catalog_keeps_archived_ancestors_out_unless_asked() {
    let home = ScopedJcodeHome::new("catalog-archived-ancestor");
    write_records_newest_first(
        &home,
        &[
            (
                "worker",
                json!({"parent_id": "archived_lead", "is_swarm_worker": true}),
            ),
            (
                "archived_lead",
                json!({"parent_id": "root", "is_swarm_worker": true}),
            ),
            ("root", json!({"title": "Root"})),
        ],
    );
    std::fs::write(
        home.path.join("sdk-archive.json"),
        json!({"sessions": {"archived_lead": 1}}).to_string(),
    )
    .unwrap();
    for (request, expected) in [
        (
            json!({"req": "list_sessions", "id": 1, "limit": 1}),
            vec![("worker", Some("archived_lead"), false)],
        ),
        (
            json!({"req": "list_sessions", "id": 2}),
            vec![
                ("root", None, false),
                ("worker", Some("archived_lead"), false),
            ],
        ),
        (
            json!({"req": "list_sessions", "id": 3, "limit": 1, "include_archived": true}),
            vec![
                ("worker", Some("archived_lead"), false),
                ("archived_lead", Some("root"), true),
                ("root", None, false),
            ],
        ),
    ] {
        let sessions = listed_rows(request.clone());
        let rows: Vec<_> = sessions
            .iter()
            .map(|row| {
                (
                    row.session_id.as_str(),
                    row.parent_session_id.as_deref(),
                    row.archived,
                )
            })
            .collect();
        assert_eq!(rows, expected, "{request}");
    }
}

#[test]
fn appended_worker_ancestors_take_ownership_from_the_swarm_snapshot() {
    let home = ScopedJcodeHome::new("catalog-ancestor-snapshot");
    write_records_newest_first(
        &home,
        &[
            ("leaf", json!({"parent_id": "mid", "is_swarm_worker": true})),
            (
                "mid",
                json!({"parent_id": "lead_old", "is_swarm_worker": true}),
            ),
            ("lead_new", json!({"title": "New lead"})),
            ("lead_old", json!({"title": "Old lead"})),
        ],
    );
    let swarm = home.path.join("state/swarm");
    std::fs::create_dir_all(&swarm).unwrap();
    std::fs::write(
        swarm.join("s.json"),
        json!({
            "updated_at_unix_ms": 2,
            "members": [{"session_id": "mid", "report_back_to_session_id": "lead_new"}],
        })
        .to_string(),
    )
    .unwrap();
    let lineage = |request: Value| {
        let sessions = listed_rows(request);
        let mut chain = Vec::new();
        let mut next = Some("leaf".to_owned());
        while let Some(id) = next {
            let row = sessions
                .iter()
                .find(|row| row.session_id == id)
                .unwrap_or_else(|| panic!("{id} is listed"));
            next = row.parent_session_id.clone();
            chain.push((id, next.clone(), row.is_agent_started()));
        }
        chain
    };
    let expected = vec![
        ("leaf".to_owned(), Some("mid".to_owned()), true),
        ("mid".to_owned(), Some("lead_new".to_owned()), true),
        ("lead_new".to_owned(), None, false),
    ];
    for request in [
        json!({"req": "list_sessions", "id": 1, "limit": 1}),
        json!({"req": "list_sessions", "id": 2, "limit": 2}),
        json!({"req": "list_sessions", "id": 3}),
    ] {
        assert_eq!(lineage(request.clone()), expected, "{request}");
    }
}

#[test]
fn session_list_recovers_save_label_missing_from_older_index_rows() {
    let home = ScopedJcodeHome::new("save-label-fallback");
    let sessions_dir = home.path.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    std::fs::write(
        sessions_dir.join("session_labelled.json"),
        json!({
            "title": "Fundraising catch-up",
            "messages": [{"role": "user", "content": "hello"}],
            "saved": true,
            "save_label": "investor catch up work",
        })
        .to_string(),
    )
    .unwrap();
    assert!(BridgeState::recent_session_index_entries().is_empty());
    let connection = Connection::open(home.path.join("session-metadata-v1.sqlite3")).unwrap();
    connection
        .execute(
            "INSERT INTO recent_sessions (session_id, generated_title, saved, updated_at_ms)
             VALUES ('session_labelled', 'Fundraising catch-up', 1, 5)",
            [],
        )
        .unwrap();

    let event = only_reply_event(
        BridgeState::default().api_request_to_legacy(&json!({"req": "list_sessions", "id": 1})),
    );
    let ApiEvent::Sessions { sessions, .. } = event else {
        panic!("expected sessions reply, got {event:?}");
    };
    let labelled = sessions
        .iter()
        .find(|session| session.session_id == "session_labelled")
        .expect("labelled session listed");
    assert!(labelled.saved);
    assert_eq!(
        labelled.save_label.as_deref(),
        Some("investor catch up work")
    );
}

#[test]
fn limited_session_list_always_includes_saved_sessions() {
    let home = ScopedJcodeHome::new("saved-beyond-limit");
    assert!(BridgeState::recent_session_index_entries().is_empty());
    let connection = Connection::open(home.path.join("session-metadata-v1.sqlite3")).unwrap();
    for index in 0..5 {
        connection
            .execute(
                "INSERT INTO recent_sessions (session_id, saved, save_label, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    format!("indexed_{index}"),
                    index == 0,
                    (index == 0).then_some("old bookmark"),
                    index,
                ],
            )
            .unwrap();
    }

    let event = only_reply_event(
        BridgeState::default()
            .api_request_to_legacy(&json!({"req": "list_sessions", "id": 1, "limit": 2})),
    );
    let ApiEvent::Sessions { sessions, .. } = event else {
        panic!("expected sessions reply, got {event:?}");
    };
    let saved = sessions
        .iter()
        .find(|session| session.session_id == "indexed_0")
        .expect("saved session beyond the limit is listed");
    assert_eq!(saved.save_label.as_deref(), Some("old bookmark"));
}
